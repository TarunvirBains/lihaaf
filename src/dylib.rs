//! Dylib build + copy (notable implementation notes: build, copy, and
//! platform-safe paths).
//!
//! ## Implementer choices recorded here
//!
//! - **Cargo invocation** (the policy — "implementer chooses the specific
//!   cargo subcommand"): `cargo rustc -p <crate> --lib --release
//!   --crate-type=dylib --target <host> --message-format=json` with
//!   `-C prefer-dynamic` added to the compiler flags Cargo already uses,
//!   wherever it reads them from (see [`SuiteRustflags`]). Validated end-to-end by the
//!   inventory-on-dylib spike (verdict `GO_NATIVE`; the policy).
//!   `cargo rustc` is the only subcommand whose `--crate-type=dylib`
//!   flag overrides the consumer's `[lib]` declaration without
//!   modifying its `Cargo.toml`. The `prefer-dynamic` flag is required
//!   for compile-time-link consumers per the spike's findings.
//!
//! - **Explicit host target and private build directory**: every suite
//!   build passes `--target <host triple>` (the host `rustc -vV`
//!   reports) and pins Cargo's build directory to `<suite target>/build`.
//!   With `--target`, Cargo compiles the units the dylib links into
//!   `<triple>/` subdirectories and the build-time units — proc macros,
//!   build scripts, and their dependencies — outside them, so a
//!   dependency built twice (once for the dylib, once for a proc macro)
//!   has one copy on each side and lihaaf can tell them apart by path
//!   alone. Comparing Cargo's `profile` objects cannot do that reliably:
//!   per-package profile overrides give both copies profiles that differ
//!   from the dylib's. Pinning the build directory keeps the layout under
//!   lihaaf's control even when the adopter configures `build.build-dir`;
//!   the explicit `--target` likewise overrides an adopter's
//!   `build.target`. See [`BuildLayout`].
//!
//! - **File copy primitive** (the policy — "implementer chooses the file-copy
//!   primitive"): `std::fs::copy` for the managed dylib. POSIX semantics
//!   on Linux/macOS, `CopyFileW` on Windows. The cost (a few hundred ms
//!   on a warm cache) is acceptable; copy-on-write clones (reflinks) are
//!   not used.
//!
//! - **Fixture dependency directory**: fixtures never see Cargo's own
//!   directories. Each suite gets one lihaaf-owned directory,
//!   `target/lihaaf/deps[-<suite>]`, holding the managed dylib copy and
//!   a hard link (or, where the filesystem cannot link, a copy) of every
//!   other library a fixture may load. It is the only `-L dependency=`
//!   search path, so a library that depends on the dylib crate resolves
//!   to the managed copy too — Cargo's directories, which hold its own
//!   copies of the dylib crate, are never searched. See
//!   [`DependencyArtifacts::fixture_dependencies`].
//!
//! - **Dedicated `CARGO_TARGET_DIR`** (spike note): the added
//!   `-C prefer-dynamic` is part of cargo's fingerprint hash, so
//!   alternating between a normal `cargo build` and the lihaaf dylib
//!   build in the same target dir thrashes the entire dependency graph.
//!   lihaaf unconditionally builds into `target/lihaaf-build/` so the
//!   adopter's normal `cargo test` loop doesn't fight lihaaf's
//!   invocations.
//!
//! - **Dependency graph from Cargo's own messages**: the libraries a
//!   fixture's rustc needs (search paths for transitive dependencies,
//!   files for `--extern`) are recorded from the build's
//!   `compiler-artifact` messages, never from a directory scan. Cargo's
//!   on-disk layout is not a stable interface — Rust 1.100 moved every
//!   compilation unit into its own directory — while the messages name
//!   every unit's files under any layout. See [`DependencyArtifacts`].

use std::collections::BTreeSet;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::process::Command;

use serde::Deserialize;

use crate::config::{CrateSpec, Suite};
use crate::declarations::{
    Declarations, DeclaredDependency, DependencyKind, LinkGroup, LinkedDeclaration,
    PackageDeclarations,
};
use crate::error::{Error, Outcome, VersionSelection};
use crate::toolchain::Toolchain;

/// Result of a successful suite build.
#[derive(Debug, Clone)]
pub struct BuildOutput {
    /// The primary dylib reported by Cargo.
    pub cargo_dylib_path: PathBuf,
    /// The primary dylib's library name in rustc's spelling — the name
    /// fixtures write (`use consumer::...`) and the name its `--extern`
    /// carries. It differs from `dylib_crate` when the package renames its
    /// `[lib]` target or uses `-` in its name.
    pub dylib_lib_name: String,
    /// The `Cargo.toml` Cargo reported for the dylib package, when it
    /// reported one.
    pub dylib_manifest_path: Option<PathBuf>,
    /// The Rust libraries Cargo reported for the same build, including
    /// units that were already fresh.
    pub dependencies: DependencyArtifacts,
}

/// Which side of the build a compilation unit belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Side {
    /// Compiled for the target: the dylib and every library it links.
    Target,
    /// Compiled for the host as a build-time dependency: proc macros,
    /// build scripts, and their dependencies.
    Host,
}

/// Where a suite build puts its compilation units, so a unit's side can be
/// read off its path.
///
/// lihaaf builds every suite with `--target <host triple>` into a target
/// directory it owns and pins Cargo's build directory to
/// `<target dir>/build`. Under that shape Cargo places every unit compiled
/// for the target below `<dir>/<triple>/` (for `<dir>` the target or the
/// build directory) and every unit compiled for the host — proc macros,
/// build scripts, and their dependencies — below `<dir>/` but outside
/// `<triple>/`. This holds for the shared `<profile>/deps/` layout, for
/// Cargo 1.100's per-unit `<profile>/build/<package>/<hash>/out/` layout,
/// and for Cargo releases that ignore the build-directory setting (they
/// keep every unit in the target directory). A file outside both
/// directories is not a unit of this build.
#[derive(Debug, Clone)]
pub struct BuildLayout {
    target_dir: PathBuf,
    build_dir: PathBuf,
    triple: String,
}

impl BuildLayout {
    /// The layout of a build into `target_dir` for the host `triple`.
    pub fn new(target_dir: &Path, triple: &str) -> Self {
        Self {
            target_dir: target_dir.to_path_buf(),
            build_dir: target_dir.join("build"),
            triple: triple.to_string(),
        }
    }

    /// The directory Cargo is told to keep intermediate artifacts in.
    pub fn build_dir(&self) -> &Path {
        &self.build_dir
    }

    /// The host triple passed as `--target`.
    pub fn triple(&self) -> &str {
        &self.triple
    }

    /// The directory roots, each in the form it was configured and,
    /// when it exists, canonicalized: Cargo reports paths under the
    /// configured form, while lihaaf canonicalizes the library files it
    /// records.
    fn roots(&self) -> LayoutRoots {
        let mut roots = LayoutRoots::default();
        for dir in [&self.target_dir, &self.build_dir] {
            let mut forms = vec![dir.clone()];
            if let Ok(canonical) = dir.canonicalize()
                && canonical != *dir
            {
                forms.push(canonical);
            }
            for form in forms {
                roots.target.push(form.join(&self.triple));
                roots.host.push(form);
            }
        }
        roots
    }
}

/// Precomputed [`BuildLayout`] roots for classifying many files.
#[derive(Debug, Default)]
struct LayoutRoots {
    target: Vec<PathBuf>,
    host: Vec<PathBuf>,
}

impl LayoutRoots {
    fn side_of(&self, file: &Path) -> Option<Side> {
        if self.target.iter().any(|root| file.starts_with(root)) {
            Some(Side::Target)
        } else if self.host.iter().any(|root| file.starts_with(root)) {
            Some(Side::Host)
        } else {
            None
        }
    }
}

/// The Rust libraries one suite build produced, as Cargo reported them.
///
/// Cargo's artifact layout is not a stable interface. Toolchains before
/// Rust 1.100 share one `<profile>/deps/` directory across the whole
/// graph; Cargo 1.100's build-dir layout gives every compilation unit
/// its own `<profile>/build/<package>/<hash>/out/` directory. Cargo's
/// `compiler-artifact` messages name the files of every unit in the
/// graph — fresh units included — so this record is built from those
/// messages (see [`parse_build_output`]) and works the same under every
/// layout. Each unit's side (target or host) comes from its path under
/// the [`BuildLayout`].
///
/// Turn the record into per-fixture rustc inputs with
/// [`Self::fixture_dependencies`].
#[derive(Debug, Clone, Default)]
pub struct DependencyArtifacts {
    /// One entry per linkable library unit, in Cargo's message order.
    libraries: Vec<LibraryArtifact>,
    /// Library files Cargo reported that lihaaf refused to use.
    rejected: Vec<RejectedArtifact>,
    /// The primary dylib's package name and library name, for skipping
    /// entries that name the dylib crate itself.
    primary_names: Vec<String>,
    /// Native library search paths build scripts reported
    /// (`cargo:rustc-link-search`), in Cargo's message order.
    native_paths: Vec<NativeSearchPath>,
}

/// One `linked_paths` entry of a `build-script-executed` message: a
/// native library search path a build script asked for.
#[derive(Debug, Clone)]
struct NativeSearchPath {
    /// The package whose build script reported it (ordering only).
    package_id: String,
    /// `[KIND=]PATH`, exactly as Cargo reported it and passes it to
    /// rustc as `-L`.
    spec: String,
    /// The side of the build script's package: target-side paths serve
    /// the crates the dylib links, host-side ones the proc macros and
    /// build scripts.
    side: Side,
    /// The directory, canonicalized, when it lies inside the build's
    /// target or build directory.
    loader_dir: Option<PathBuf>,
}

/// The directory of a `[KIND=]PATH` search-path spec.
fn search_path_dir(spec: &str) -> &Path {
    let path = ["dependency=", "crate=", "native=", "framework=", "all="]
        .iter()
        .find_map(|kind| spec.strip_prefix(kind))
        .unwrap_or(spec);
    Path::new(path)
}

/// One linkable library unit (rlib, Rust dylib, or proc macro).
#[derive(Debug, Clone)]
struct LibraryArtifact {
    /// Library target name in rustc's spelling (`-` replaced by `_`).
    crate_name: String,
    /// Cargo package id, when Cargo reported one.
    package_id: Option<String>,
    /// The `Cargo.toml` of the unit's package, as Cargo reported it. Its
    /// directory is what a path dependency declares.
    manifest_path: Option<PathBuf>,
    /// Whether the unit was compiled for the target or for the host.
    side: Side,
    /// True for a proc-macro crate. Proc macros only exist on the host
    /// side; every other library is usable by fixtures only on the target
    /// side.
    is_proc_macro: bool,
    /// The file `--extern` points at: the unit's `.rlib` when it has
    /// one, otherwise its proc-macro or Rust dylib file.
    path: PathBuf,
    /// True when [`Self::path`] is an `.rlib` (the unit has a `lib` /
    /// `rlib` crate type).
    has_rlib: bool,
    /// The unit's Rust dynamic library (proc macro or `dylib` crate
    /// type), when it has one. A unit with both `rlib` and `dylib` crate
    /// types has both files.
    dynamic: Option<PathBuf>,
}

impl LibraryArtifact {
    /// Whether a fixture may receive this library as an `--extern`: proc
    /// macros (compiled for the host by definition) and libraries
    /// compiled for the target. A host-side rlib is a build-time
    /// dependency the dylib does not link.
    fn usable_by_fixtures(&self) -> bool {
        self.is_proc_macro || self.side == Side::Target
    }

    /// The files of this unit a fixture's rustc may load, through an
    /// `--extern` or as a dependency of another library:
    ///
    /// - every file of a target-side unit;
    /// - the dynamic library of a proc macro, which rustc opens itself;
    /// - the dynamic library of a host-side unit that has no rlib, which
    ///   the dynamic loader opens when rustc loads a proc macro linked
    ///   against it.
    ///
    /// Nothing else of a host-side unit: a proc macro or build script
    /// links a dependency that has an rlib statically (lihaaf's host
    /// units are never built with `-C prefer-dynamic`, because Cargo does
    /// not apply `RUSTFLAGS` to them under `--target`), so a fixture never
    /// loads its files — and its dynamic library, when it also has one,
    /// would take the file name of the target-side build fixtures need.
    fn fixture_files(&self) -> Vec<&Path> {
        match self.side {
            Side::Target => {
                let mut files = vec![self.path.as_path()];
                if let Some(dynamic) = &self.dynamic
                    && dynamic != &self.path
                {
                    files.push(dynamic);
                }
                files
            }
            Side::Host if self.is_proc_macro || !self.has_rlib => {
                self.dynamic.iter().map(PathBuf::as_path).collect()
            }
            Side::Host => Vec::new(),
        }
    }

    /// `(name, version)` from the package id, when it parses.
    fn package(&self) -> Option<(&str, &str)> {
        self.package_id
            .as_deref()
            .and_then(package_name_and_version)
    }

    /// The package's name, when the package id parses.
    fn package_name(&self) -> Option<&str> {
        self.package().map(|(name, _)| name)
    }

    /// The package's version, when the package id parses.
    fn version(&self) -> Option<&str> {
        self.package().map(|(_, version)| version)
    }

    /// The package's source in Cargo's spelling
    /// (`registry+https://github.com/rust-lang/crates.io-index`,
    /// `path+file:///...`), when the package id parses.
    fn source(&self) -> Option<&str> {
        self.package_id
            .as_deref()
            .and_then(parse_package_id)
            .map(|id| id.source)
    }

    /// The directory of the package's `Cargo.toml`.
    fn source_dir(&self) -> Option<&Path> {
        self.manifest_path.as_deref().and_then(Path::parent)
    }
}

/// A library file Cargo reported that lihaaf did not record, kept so
/// the session can say why instead of failing later with a bare rustc
/// resolution error.
#[derive(Debug, Clone)]
struct RejectedArtifact {
    /// Library target name in rustc's spelling.
    crate_name: String,
    /// The file Cargo reported.
    path: PathBuf,
    /// Why the file was not used.
    reason: String,
}

/// What kind of linkable file a reported filename is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LibraryFile {
    /// A `.rlib` from a `lib` / `rlib` crate type.
    Rlib,
    /// A proc-macro library (platform dynamic-library extension).
    ProcMacro,
    /// A Rust `dylib` crate type (platform dynamic-library extension).
    RustDylib,
}

/// One `--extern <name>=<path>` entry for fixture rustc invocations.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedExtern {
    /// The name fixtures use, in rustc's spelling (`-` replaced by `_`):
    /// the library name, or the dependency key of a renamed dependency.
    pub name: String,
    /// The library's own crate name, which differs from [`Self::name`]
    /// for a renamed dependency; rustc uses it when it reports on the
    /// library's dependencies.
    pub crate_name: String,
    /// Library file the flag points at.
    pub path: PathBuf,
    /// When the entry's `@<version>` chose this build among several
    /// builds of the crate, that choice — for the advice when rustc later
    /// sees two builds of the crate meet.
    pub selection: Option<VersionSelection>,
}

/// What [`DependencyArtifacts::fixture_dependencies`] needs besides the
/// build graph.
#[derive(Debug, Clone, Copy)]
pub struct FixtureDependencyRequest<'a> {
    /// `dylib_crate` from the metadata.
    pub dylib_crate: &'a str,
    /// The suite whose `extern_crates` / `dev_deps` are resolved.
    pub suite: &'a Suite,
    /// Dependency declarations of the dylib package and of the package
    /// holding the configuration (and, for a staged suite, of the staged
    /// workspace); `None` when the suite requests no crate beyond the
    /// dylib.
    pub declarations: Option<&'a Declarations>,
    /// The host triple, for messages about platform-specific
    /// dependencies.
    pub host_triple: &'a str,
    /// The suite's fixture dependency directory.
    pub dir: &'a Path,
    /// The managed dylib's file name, reserved in `dir`.
    pub managed_file_name: &'a std::ffi::OsStr,
}

/// Which configuration key an entry comes from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EntryKey {
    ExternCrates,
    DevDeps,
}

impl EntryKey {
    fn name(self) -> &'static str {
        match self {
            Self::ExternCrates => "extern_crates",
            Self::DevDeps => "dev_deps",
        }
    }
}

/// One entry being resolved.
struct Entry<'a> {
    key: EntryKey,
    /// The entry as written.
    text: &'a str,
    spec: &'a CrateSpec,
}

/// How entries may spell a crate; appended to every resolution error.
const SPELLING_HINT: &str = "An entry names a dependency the suite build compiles by its key in \
     Cargo.toml (`md-5`; `alias` for `alias = { package = \"realpkg\" }`) or, when renamed, by \
     its package name (`realpkg`): fixtures receive exactly the build that declaration names, \
     under the key of a renamed dependency and under the library name otherwise (`md5`), and an \
     `@<version>` must agree with the declaration. Any other crate is matched in the graph Cargo \
     built, by library name (`md5`) and then package name (`md-5`), where `@<version>` picks one \
     of several versions. In a build_targets = [\"tests\"] suite, dev_deps entries name \
     [dev-dependencies] entries by key or, when renamed, by package name.";

/// True for a `build_targets = ["tests"]` suite, whose build also
/// compiles the `[dev-dependencies]` its `dev_deps` names.
fn is_staged(suite: &Suite) -> bool {
    !suite.build_targets.is_empty()
}

/// `` `a`, `b` `` (empty for no items).
fn quoted_list(items: &[String]) -> String {
    items
        .iter()
        .map(|item| format!("`{item}`"))
        .collect::<Vec<_>>()
        .join(", ")
}

/// Everything a fixture's rustc invocation needs from the suite build,
/// besides the managed dylib itself.
#[derive(Debug, Clone, Default)]
pub struct FixtureDependencies {
    /// The suite's fixture dependency directory: the only
    /// `-L dependency=<dir>` search path, and the first entry of the
    /// dynamic loader's search path. It holds the managed dylib and a
    /// link to every library a fixture may load (see
    /// [`DependencyArtifacts::fixture_dependencies`]). `None` only for
    /// contexts built without a suite build.
    pub dependency_dir: Option<PathBuf>,
    /// One entry per `extern_crates[1..]` / `dev_deps` crate, in
    /// configuration order, without duplicates or the dylib crate (which
    /// always resolves to the managed dylib). Paths point into
    /// [`Self::dependency_dir`].
    pub externs: Vec<ResolvedExtern>,
    /// Native library search paths (`[KIND=]PATH`) that build scripts of
    /// the crates the dylib links asked for, each passed to a fixture's
    /// rustc as `-L`, as Cargo passes them when it links a crate that
    /// depends on those crates: a fixture that links the dylib or an
    /// `--extern` with a native dependency needs them. Deduplicated, in
    /// package order.
    pub native_search_paths: Vec<String>,
    /// The native search directories (both sides) that lie inside the
    /// suite's target and build directories. They join the dynamic
    /// loader's search path of a fixture's rustc, as Cargo adds them for
    /// its own rustc runs: rustc loads proc macros, and the linker reads
    /// the managed dylib's shared-library dependencies.
    pub native_library_dirs: Vec<PathBuf>,
}

/// [`FixtureDependencies`] plus the non-fatal notes resolution produced.
#[derive(Debug, Clone, Default)]
pub struct ResolvedDependencies {
    /// What each fixture's rustc invocation receives.
    pub fixture: FixtureDependencies,
    /// Human-readable warnings (artifacts lihaaf refused to use,
    /// libraries copied because the filesystem could not hard-link
    /// them). The session prints each one; none of them stops the run.
    pub warnings: Vec<String>,
}

/// Why one requested crate did not resolve to exactly one library.
enum SelectionError<'a> {
    /// No library usable by fixtures carries the name. `host_only` lists
    /// host-side libraries that do: built-time dependencies the dylib
    /// does not link.
    Missing { host_only: Vec<&'a LibraryArtifact> },
    /// Several distinct libraries carry the name and the entry names no
    /// version (or a version several of them match).
    Ambiguous(Vec<&'a LibraryArtifact>),
    /// Libraries carry the name, but none has the version the entry
    /// names.
    NoVersionMatch(Vec<&'a LibraryArtifact>),
}

impl DependencyArtifacts {
    /// Record one non-primary `compiler-artifact` message.
    ///
    /// Only linkable Rust libraries are recorded: `.rlib` files of `lib` /
    /// `rlib` crate types, plus the platform dynamic library of `dylib`
    /// and `proc-macro` crate types. Build scripts, binaries, `.rmeta`
    /// files, and `cdylib` / `staticlib` outputs carry no metadata a
    /// fixture could link against and are skipped.
    fn record_unit(&mut self, artifact: CompilerArtifact, roots: &LayoutRoots) {
        let target = &artifact.target;
        let crate_types = if target.crate_types.is_empty() {
            &target.kind
        } else {
            &target.crate_types
        };
        let has = |ty: &str| crate_types.iter().any(|t| t == ty);
        let (is_rlib, is_proc_macro, is_rust_dylib) =
            (has("lib") || has("rlib"), has("proc-macro"), has("dylib"));
        if !(is_rlib || is_proc_macro || is_rust_dylib) {
            return;
        }

        let crate_name = target.name.replace('-', "_");
        let mut rlib = None;
        let mut dynamic = None;
        let mut side = None;
        for file in &artifact.filenames {
            let Some(ext) = file.extension().and_then(|ext| ext.to_str()) else {
                continue;
            };
            let kind = if ext == "rlib" && is_rlib {
                LibraryFile::Rlib
            } else if dylib_extensions().contains(&ext) && is_proc_macro {
                LibraryFile::ProcMacro
            } else if dylib_extensions().contains(&ext) && is_rust_dylib {
                LibraryFile::RustDylib
            } else {
                continue;
            };
            let classified = validate_library_file(file).and_then(|path| {
                roots
                    .side_of(&path)
                    .map(|file_side| (path, file_side))
                    .ok_or_else(|| {
                        "it is outside the target and build directories lihaaf gave Cargo"
                            .to_string()
                    })
            });
            let (path, file_side) = match classified {
                Ok(classified) => classified,
                Err(reason) => {
                    self.rejected.push(RejectedArtifact {
                        crate_name: crate_name.clone(),
                        path: file.clone(),
                        reason,
                    });
                    continue;
                }
            };
            side = Some(file_side);
            match kind {
                LibraryFile::Rlib => rlib = Some(path),
                LibraryFile::ProcMacro | LibraryFile::RustDylib => dynamic = Some(path),
            }
        }
        let has_rlib = rlib.is_some();
        if let (Some(path), Some(side)) = (rlib.or_else(|| dynamic.clone()), side) {
            self.libraries.push(LibraryArtifact {
                crate_name,
                package_id: artifact.package_id,
                manifest_path: artifact.manifest_path,
                side,
                is_proc_macro,
                path,
                has_rlib,
                dynamic,
            });
        }
    }

    /// Drop every library of the package named `package_name`. The staged
    /// suite build uses it for its synthetic dev-dependency collector,
    /// whose library no fixture uses.
    pub(crate) fn exclude_package(&mut self, package_name: &str) {
        self.libraries
            .retain(|library| library.package_name() != Some(package_name));
    }

    /// Resolve the request's `extern_crates[1..]` and `dev_deps` against
    /// the build graph, then recreate the suite's fixture dependency
    /// directory.
    ///
    /// The directory receives a hard link (or, where the filesystem cannot
    /// link, a copy) of every library a fixture's rustc may load — every
    /// unit compiled for the target, every proc macro, and every Rust
    /// `dylib` without an rlib that a proc macro needs at load time (see
    /// [`LibraryArtifact::fixture_files`]) — and nothing of Cargo's own
    /// builds of the dylib crate. A name in the directory is never
    /// overwritten. The caller adds the managed dylib copy under
    /// [`FixtureDependencyRequest::managed_file_name`], which is reserved
    /// here. The directory is then the only dependency search
    /// path: every library a fixture loads, directly or as a dependency of
    /// another library, is one of lihaaf's copies, and the only build of
    /// the dylib crate rustc can find is the managed one. Hard links also
    /// pin the bytes: a later Cargo build that replaces a file in its own
    /// directories cannot change what the session links.
    ///
    /// # Resolution
    ///
    /// Deterministic, and dependent only on the graph and the
    /// declarations. An entry is a crate name, optionally with
    /// `@<version>`; `-` and `_` are interchangeable. Only libraries
    /// fixtures can use are candidates: proc macros, and libraries
    /// compiled for the target (a library compiled only for the host is a
    /// build-time dependency of a proc macro or build script that the
    /// dylib does not link). The name is tried as:
    ///
    /// 1. a declaration the suite build compiles (see
    ///    [`Declarations::linked`]) — a `[dependencies]` entry of the dylib
    ///    package, or for a `build_targets = ["tests"]` suite a collected
    ///    `[dev-dependencies]` entry — named by its key or, for a renamed
    ///    dependency, by its package name. A staged suite's `dev_deps`
    ///    entry tries the collected entries first; every other entry the
    ///    dylib's. The candidates are the declaration's own build: its
    ///    package, from its path (a path dependency) or its source (with
    ///    the requirement alone deciding when `[patch]` built it from
    ///    another source), at a version its requirement accepts — so a
    ///    declared dependency is never confused with another version of
    ///    the crate elsewhere in the graph. Fixtures receive it under the
    ///    key of a renamed dependency (`alias = { package = "realpkg" }` is
    ///    passed as `--extern alias=<librealpkg>`, whether the entry says
    ///    `alias` or `realpkg`) and under the library name otherwise, as
    ///    Cargo passes it to the declaring crate. `@<version>` must agree
    ///    with that build. A declaration Cargo built nothing for is an
    ///    error naming the reason (an optional dependency the suite's
    ///    features leave off, a dependency declared for another platform);
    /// 2. otherwise — unless it is the key of a renamed dependency the
    ///    build does not compile, which names a different package than
    ///    any library called that — a library name (`md5`);
    /// 3. otherwise a package name (`md-5`), passed under the library's
    ///    name.
    ///
    /// `@<version>` keeps only matching packages, and exactly one library
    /// must remain: several distinct libraries (for example two
    /// semver-incompatible versions of one crate) are `CONFIG_INVALID`,
    /// listing the versions so the entry can name one; lihaaf never
    /// guesses. Entries naming the dylib crate are skipped (the managed
    /// dylib is always passed), and entries resolving to the same library
    /// under the same name collapse to one `--extern`.
    ///
    /// # Errors
    ///
    /// - [`Outcome::ConfigInvalid`] when an entry resolves to no library,
    ///   to several, or names a version the graph does not hold; the
    ///   message says why, from the build graph and the declarations.
    ///   Proceeding would make every fixture that uses the crate fail
    ///   with crate-resolution or type errors that `--bless` could record
    ///   as snapshots.
    /// - [`Outcome::ConfigInvalid`] when two entries pass different
    ///   libraries under one name, or two libraries of the graph (or one
    ///   library and the managed dylib) need one file name, so one
    ///   directory cannot hold both; the message names both packages.
    /// - [`Error::Io`] when the directory cannot be recreated, a library
    ///   cannot be hard-linked for a reason a copy would not fix, or the
    ///   copy itself fails.
    pub fn fixture_dependencies(
        &self,
        request: &FixtureDependencyRequest<'_>,
    ) -> Result<ResolvedDependencies, Error> {
        let suite = request.suite;
        let mut warnings: Vec<String> = self
            .rejected
            .iter()
            .map(|r| {
                format!(
                    "suite \"{}\": ignoring Cargo artifact {} for crate `{}`: {}",
                    suite.name,
                    r.path.display(),
                    r.crate_name,
                    r.reason
                )
            })
            .collect();

        let requests = suite
            .extern_crates
            .iter()
            .skip(1)
            .map(|entry| (EntryKey::ExternCrates, entry))
            .chain(
                suite
                    .dev_deps
                    .iter()
                    .map(|entry| (EntryKey::DevDeps, entry)),
            );
        // (extern name, index into `self.libraries`, version choice)
        let mut externs: Vec<(String, usize, Option<VersionSelection>)> = Vec::new();
        for (key, entry) in requests {
            let spec = CrateSpec::parse(entry).map_err(|reason| {
                config_invalid(format!(
                    "suite \"{}\": {} entry \"{entry}\" is not a crate name with an optional \
                     `@<version>`: {reason}.",
                    suite.name,
                    key.name()
                ))
            })?;
            let entry = Entry {
                key,
                text: entry,
                spec: &spec,
            };
            let Some((name, chosen)) = self.resolve_entry(request, &entry)? else {
                continue;
            };
            match externs.iter().find(|(existing, _, _)| *existing == name) {
                Some((_, existing, _)) if *existing == chosen => {}
                Some((_, existing, _)) => {
                    return Err(config_invalid(format!(
                        "suite \"{suite_name}\": {key} entry \"{text}\" resolves to {chosen}, but \
                         another entry already passes {existing} as `{name}`.\n\
                         Why this matters: a fixture sees one crate per name; passing two \
                         libraries as `--extern {name}` would make rustc pick one \
                         arbitrarily.\n\
                         Fix: keep one entry for `{name}`.",
                        suite_name = suite.name,
                        key = key.name(),
                        text = entry.text,
                        chosen = describe_library(&self.libraries[chosen]),
                        existing = describe_library(&self.libraries[*existing]),
                    )));
                }
                None => {
                    let selection = self.version_selection(&entry, chosen);
                    externs.push((name, chosen, selection));
                }
            }
        }

        let linked = self.materialize(
            request.dir,
            request.managed_file_name,
            request.dylib_crate,
            &mut warnings,
            &suite.name,
        )?;
        let externs = externs
            .into_iter()
            .map(|(name, index, selection)| ResolvedExtern {
                name,
                crate_name: self.libraries[index].crate_name.clone(),
                path: linked[index]
                    .clone()
                    .unwrap_or_else(|| self.libraries[index].path.clone()),
                selection,
            })
            .collect();

        let (native_search_paths, native_library_dirs) = self.native_search();
        Ok(ResolvedDependencies {
            fixture: FixtureDependencies {
                dependency_dir: Some(request.dir.to_path_buf()),
                externs,
                native_search_paths,
                native_library_dirs,
            },
            warnings,
        })
    }

    /// The `-L` values and loader directories of
    /// [`FixtureDependencies::native_search_paths`] /
    /// [`FixtureDependencies::native_library_dirs`]: deterministic (sorted
    /// by package, each build script's own order kept) and free of
    /// duplicates, so the command line stays short.
    fn native_search(&self) -> (Vec<String>, Vec<PathBuf>) {
        let mut ordered: Vec<&NativeSearchPath> = self.native_paths.iter().collect();
        // A stable sort keeps each package's own order.
        ordered.sort_by(|a, b| a.package_id.cmp(&b.package_id));
        let mut search_paths: Vec<String> = Vec::new();
        let mut library_dirs: Vec<PathBuf> = Vec::new();
        for path in ordered {
            if path.side == Side::Target && !search_paths.contains(&path.spec) {
                search_paths.push(path.spec.clone());
            }
            if let Some(dir) = &path.loader_dir
                && !library_dirs.contains(dir)
            {
                library_dirs.push(dir.clone());
            }
        }
        (search_paths, library_dirs)
    }

    /// Record one `build-script-executed` message's search paths, on the
    /// side its output directory lies on. A message whose output
    /// directory is outside the layout counts as target-side: an extra
    /// `-L` costs nothing, a missing one fails the link.
    fn record_build_script(&mut self, script: BuildScriptExecuted, roots: &LayoutRoots) {
        let side = script
            .out_dir
            .as_deref()
            .map(|dir| dir.canonicalize().unwrap_or_else(|_| dir.to_path_buf()))
            .and_then(|dir| roots.side_of(&dir))
            .unwrap_or(Side::Target);
        let package_id = script.package_id.unwrap_or_default();
        for spec in script.linked_paths {
            let dir = search_path_dir(&spec);
            let canonical = dir.canonicalize().unwrap_or_else(|_| dir.to_path_buf());
            let loader_dir = roots.side_of(&canonical).is_some().then_some(canonical);
            self.native_paths.push(NativeSearchPath {
                package_id: package_id.clone(),
                spec,
                side,
                loader_dir,
            });
        }
    }

    /// The choice the entry's `@<version>` made, when it has one and the
    /// graph holds other builds of the chosen library's crate that
    /// fixtures could use.
    fn version_selection(&self, entry: &Entry<'_>, chosen: usize) -> Option<VersionSelection> {
        entry.spec.version.as_ref()?;
        let library = &self.libraries[chosen];
        let version = library.version()?;
        let mut others: Vec<&LibraryArtifact> = self
            .libraries
            .iter()
            .filter(|other| {
                other.usable_by_fixtures()
                    && other.crate_name == library.crate_name
                    && other.path != library.path
                    && other.version().is_some_and(|other| other != version)
            })
            .collect();
        others = in_version_order(others);
        let mut other_versions: Vec<String> = Vec::new();
        for other in others {
            if let Some(other) = other.version()
                && !other_versions.iter().any(|known| known == other)
            {
                other_versions.push(other.to_string());
            }
        }
        (!other_versions.is_empty()).then(|| {
            VersionSelection::new(entry.text.to_string(), version.to_string(), other_versions)
        })
    }

    /// Resolve one entry to `(extern name, library index)`, or `None` for
    /// an entry naming the dylib crate. See [`Self::fixture_dependencies`].
    fn resolve_entry(
        &self,
        request: &FixtureDependencyRequest<'_>,
        entry: &Entry<'_>,
    ) -> Result<Option<(String, usize)>, Error> {
        let crate_name = entry.spec.crate_name();
        if self.primary_names.contains(&crate_name)
            || crate_name == request.dylib_crate.replace('-', "_")
        {
            return Ok(None);
        }

        // 1. A dependency the suite build compiles, named by its key or —
        //    for a renamed dependency — by its package name.
        if let Some(declarations) = request.declarations {
            let linked = declarations.linked();
            // A staged suite's `dev_deps` entry names a collected
            // `[dev-dependencies]` entry (checked before the build); every
            // other entry names a dependency of the dylib first.
            let groups = if entry.key == EntryKey::DevDeps && is_staged(request.suite) {
                [LinkGroup::Collected, LinkGroup::Dylib]
            } else {
                [LinkGroup::Dylib, LinkGroup::Collected]
            };
            for group in groups {
                let in_group = || linked.iter().filter(move |d| d.group == group);
                let by_key: Vec<&LinkedDeclaration<'_>> =
                    in_group().filter(|d| d.dep.has_key(&crate_name)).collect();
                let named = if by_key.is_empty() {
                    in_group()
                        .filter(|d| d.dep.renames_package(&crate_name))
                        .collect()
                } else {
                    by_key
                };
                if !named.is_empty() {
                    return self.resolve_declared(request, entry, &named).map(Some);
                }
            }
            // A renamed key the build does not compile names a package
            // other than the one any library called `crate_name` is.
            if let Some(error) = self.unlinked_renamed_key_error(request, entry, declarations) {
                return Err(error);
            }
        }

        // 2. A library name, then 3. a package name.
        let by_library = self.select(entry.spec, |library| library.crate_name == crate_name);
        let host_only = match by_library {
            Ok(index) => return Ok(Some((crate_name, index))),
            Err(SelectionError::Missing { host_only }) => host_only,
            Err(error) => return Err(self.selection_error(request, entry, error)),
        };
        match self.select(entry.spec, |library| {
            library
                .package()
                .is_some_and(|(package, _)| package.replace('-', "_") == crate_name)
        }) {
            Ok(index) => Ok(Some((self.libraries[index].crate_name.clone(), index))),
            Err(SelectionError::Missing {
                host_only: by_package,
            }) => {
                let mut host_only = host_only;
                for library in by_package {
                    if !host_only.iter().any(|known| known.path == library.path) {
                        host_only.push(library);
                    }
                }
                Err(self.selection_error(request, entry, SelectionError::Missing { host_only }))
            }
            Err(error) => Err(self.selection_error(request, entry, error)),
        }
    }

    /// The libraries fixtures can use that `dep` declares: built from its
    /// package, narrowed to its path (a path dependency is that
    /// directory), else to its source, then to versions its requirement
    /// accepts.
    ///
    /// When no library of the package comes from the declared source, a
    /// `[patch]` or `[replace]` table built it from another one, and the
    /// requirement alone narrows — Cargo only applies a patch whose
    /// version the requirement accepts.
    fn narrow(&self, dep: &DeclaredDependency) -> Vec<usize> {
        let of_package: Vec<usize> = self
            .libraries
            .iter()
            .enumerate()
            .filter(|(_, library)| {
                library.usable_by_fixtures() && library.package_name() == Some(dep.package.as_str())
            })
            .map(|(index, _)| index)
            .collect();
        let placed: Vec<usize> = match (&dep.path, &dep.source) {
            (Some(path), _) => {
                let declared = crate::declarations::canonical(path);
                of_package
                    .into_iter()
                    .filter(|&index| {
                        self.libraries[index]
                            .source_dir()
                            .is_some_and(|dir| crate::declarations::canonical(dir) == declared)
                    })
                    .collect()
            }
            (None, Some(source)) => {
                let same_source: Vec<usize> = of_package
                    .iter()
                    .copied()
                    .filter(|&index| self.libraries[index].source() == Some(source.as_str()))
                    .collect();
                if same_source.is_empty() {
                    of_package
                } else {
                    same_source
                }
            }
            (None, None) => of_package,
        };
        placed
            .into_iter()
            .filter(|&index| {
                self.libraries[index]
                    .version()
                    .is_some_and(|version| dep.req.matches(version))
            })
            .collect()
    }

    /// Resolve an entry that names the declarations `named` (all of one
    /// group, by key or by renamed package): their narrowed libraries,
    /// filtered by the entry's `@<version>`, must be one library passed
    /// under one name — the key of a renamed dependency, the library name
    /// otherwise, as Cargo passes it to the declaring crate.
    fn resolve_declared(
        &self,
        request: &FixtureDependencyRequest<'_>,
        entry: &Entry<'_>,
        named: &[&LinkedDeclaration<'_>],
    ) -> Result<(String, usize), Error> {
        let built: Vec<(&LinkedDeclaration<'_>, Vec<usize>)> = named
            .iter()
            .map(|declaration| (*declaration, self.narrow(declaration.dep)))
            .filter(|(_, libraries)| !libraries.is_empty())
            .collect();
        if built.is_empty() {
            return Err(self.unbuilt_declaration_error(request, entry, named));
        }
        let selected: Vec<(&LinkedDeclaration<'_>, Vec<usize>)> = match &entry.spec.version {
            None => built.clone(),
            Some(selector) => built
                .iter()
                .filter_map(|(declaration, libraries)| {
                    let kept: Vec<usize> = libraries
                        .iter()
                        .copied()
                        .filter(|&index| {
                            self.libraries[index]
                                .version()
                                .is_some_and(|version| selector.matches(version))
                        })
                        .collect();
                    (!kept.is_empty()).then_some((*declaration, kept))
                })
                .collect(),
        };
        if selected.is_empty() {
            return Err(self.contradicted_version_error(request, entry, &built));
        }

        // One unit reported twice (same file) is one library.
        let mut libraries: Vec<usize> = Vec::new();
        for &index in selected.iter().flat_map(|(_, libraries)| libraries) {
            if !libraries
                .iter()
                .any(|&kept| self.libraries[kept].path == self.libraries[index].path)
            {
                libraries.push(index);
            }
        }
        let names: BTreeSet<String> = selected
            .iter()
            .flat_map(|(declaration, libraries)| {
                libraries
                    .iter()
                    .map(|&index| self.extern_name(declaration.dep, index))
            })
            .collect();
        match (libraries.as_slice(), names.len()) {
            ([index], 1) => {
                let name = names.into_iter().next().unwrap_or_default();
                Ok((name, *index))
            }
            _ if selected.len() == 1 => {
                Err(self.declared_ambiguity_error(request, entry, selected[0].0, &libraries))
            }
            _ => Err(self.several_declarations_error(request, entry, &selected)),
        }
    }

    /// The name Cargo passes the library at `index` under to the crate
    /// declaring `dep`: the key of a renamed dependency, the library name
    /// otherwise.
    fn extern_name(&self, dep: &DeclaredDependency, index: usize) -> String {
        match &dep.rename {
            Some(key) => key.replace('-', "_"),
            None => self.libraries[index].crate_name.clone(),
        }
    }

    /// `` `key` in [table] of `declarer` `` for messages.
    fn declaration_label(declaration: &LinkedDeclaration<'_>) -> String {
        format!(
            "`{}` in {} of `{}`",
            declaration.dep.key(),
            declaration.table(),
            declaration.declarer.name
        )
    }

    /// The libraries at `indexes`, described and joined with `; `.
    fn describe_all(&self, indexes: &[usize]) -> String {
        in_version_order(
            indexes
                .iter()
                .map(|&index| &self.libraries[index])
                .collect(),
        )
        .iter()
        .map(|library| describe_library(library))
        .collect::<Vec<_>>()
        .join("; ")
    }

    /// The `CONFIG_INVALID` error for an entry whose `@<version>` no build
    /// of the declarations it names has.
    fn contradicted_version_error(
        &self,
        request: &FixtureDependencyRequest<'_>,
        entry: &Entry<'_>,
        built: &[(&LinkedDeclaration<'_>, Vec<usize>)],
    ) -> Error {
        let version = entry
            .spec
            .version
            .as_ref()
            .map(ToString::to_string)
            .unwrap_or_default();
        let declared = built
            .iter()
            .map(|(declaration, libraries)| {
                format!(
                    "{} is {}",
                    Self::declaration_label(declaration),
                    self.describe_all(libraries)
                )
            })
            .collect::<Vec<_>>()
            .join("; ");
        let cause = format!(
            "it names version {version}, but {declared}. The declaration decides which build of \
             `{crate_name}` fixtures receive under this name — the one Cargo gives the declaring \
             crate — and a version it does not hold would hand fixtures a different crate.",
            crate_name = built
                .first()
                .and_then(|(_, libraries)| libraries.first())
                .map_or_else(
                    || entry.spec.crate_name(),
                    |&index| self.libraries[index].crate_name.clone()
                ),
        );
        let mut fix = format!(
            "Fix: drop the version (\"{}\"); the declaration already picks the build.",
            entry.spec.name
        );
        // Another declaration of the same package that has the version.
        if let (Some(declarations), Some(selector)) = (request.declarations, &entry.spec.version) {
            let packages: BTreeSet<&str> = built
                .iter()
                .map(|(declaration, _)| declaration.dep.package.as_str())
                .collect();
            for other in declarations.linked() {
                if !packages.contains(other.dep.package.as_str())
                    || built
                        .iter()
                        .any(|(declaration, _)| std::ptr::eq(declaration.dep, other.dep))
                {
                    continue;
                }
                let matching: Vec<usize> = self
                    .narrow(other.dep)
                    .into_iter()
                    .filter(|&index| {
                        self.libraries[index]
                            .version()
                            .is_some_and(|version| selector.matches(version))
                    })
                    .collect();
                if !matching.is_empty() {
                    let _ = write!(
                        fix,
                        " For {}, list \"{}\": {} is that build.",
                        self.describe_all(&matching),
                        other.dep.key(),
                        Self::declaration_label(&other),
                    );
                }
            }
        }
        self.entry_error(request, entry, &cause, &fix)
    }

    /// The `CONFIG_INVALID` error for one declaration whose requirement
    /// accepts several builds in the graph (`>=0.6` with 0.6 and 0.10
    /// both built): only a version can say which one Cargo chose for it.
    fn declared_ambiguity_error(
        &self,
        request: &FixtureDependencyRequest<'_>,
        entry: &Entry<'_>,
        declaration: &LinkedDeclaration<'_>,
        libraries: &[usize],
    ) -> Error {
        let candidates: Vec<&LibraryArtifact> = libraries
            .iter()
            .map(|&index| &self.libraries[index])
            .collect();
        let candidates = in_version_order(candidates);
        let cause = format!(
            "{label} requires `{req}`, and the suite build holds {count} builds that satisfy it: \
             {listed}.",
            label = Self::declaration_label(declaration),
            req = declaration.dep.req,
            count = candidates.len(),
            listed = self.describe_all(libraries),
        );
        let fix = format!(
            "Fix: name the version Cargo resolved `{key}` to, for example {examples}.",
            key = declaration.dep.key(),
            examples = version_examples(&entry.spec.name, &candidates),
        );
        self.entry_error(request, entry, &cause, &fix)
    }

    /// The `CONFIG_INVALID` error for an entry that names several
    /// declarations resolving to different libraries (one package name
    /// renamed under two keys, say).
    fn several_declarations_error(
        &self,
        request: &FixtureDependencyRequest<'_>,
        entry: &Entry<'_>,
        selected: &[(&LinkedDeclaration<'_>, Vec<usize>)],
    ) -> Error {
        let listed = selected
            .iter()
            .map(|(declaration, libraries)| {
                format!(
                    "{} ({})",
                    Self::declaration_label(declaration),
                    self.describe_all(libraries)
                )
            })
            .collect::<Vec<_>>()
            .join("; ");
        let keys: Vec<String> = selected
            .iter()
            .map(|(declaration, _)| format!("\"{}\"", declaration.dep.key()))
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();
        let cause = format!(
            "it names {count} dependencies the suite build compiles, each a different build: \
             {listed}.",
            count = selected.len(),
        );
        let fix = format!("Fix: list the key fixtures import: {}.", keys.join(" or "));
        self.entry_error(request, entry, &cause, &fix)
    }

    /// When the entry equals the key of a renamed dependency the suite
    /// build does not compile — a `[dev-dependencies]` or
    /// `[build-dependencies]` entry, or a dependency of a configuration
    /// package other than the dylib's — the `CONFIG_INVALID` error saying
    /// so. A library named like that key elsewhere in the graph is a
    /// different crate than the one the key names, so it must not be
    /// matched instead.
    fn unlinked_renamed_key_error(
        &self,
        request: &FixtureDependencyRequest<'_>,
        entry: &Entry<'_>,
        declarations: &Declarations,
    ) -> Option<Error> {
        let crate_name = entry.spec.crate_name();
        let (package, dep) = declarations
            .packages()
            .flat_map(|package| package.dependencies.iter().map(move |dep| (package, dep)))
            .find(|(_, dep)| dep.rename.is_some() && dep.has_key(&crate_name))?;
        let (cause, fix) = self.unlinked_cause(request, entry, package, dep);
        let cause = format!(
            "`{key}` is the key of a renamed {table} entry of `{declarer}` for the package \
             `{renamed}`; {cause} A library called `{key}` elsewhere in the graph would be a \
             different crate from the one this key names.",
            key = dep.key(),
            table = dep.table(),
            declarer = package.name,
            renamed = dep.package,
        );
        Some(self.entry_error(request, entry, &cause, &fix))
    }

    /// The single library `spec` selects among those `matches` accepts.
    fn select(
        &self,
        spec: &CrateSpec,
        matches: impl Fn(&LibraryArtifact) -> bool,
    ) -> Result<usize, SelectionError<'_>> {
        let named: Vec<(usize, &LibraryArtifact)> = self
            .libraries
            .iter()
            .enumerate()
            .filter(|(_, library)| matches(library))
            .collect();
        let usable: Vec<(usize, &LibraryArtifact)> = named
            .iter()
            .copied()
            .filter(|(_, library)| library.usable_by_fixtures())
            .collect();
        if usable.is_empty() {
            return Err(SelectionError::Missing {
                host_only: named.into_iter().map(|(_, library)| library).collect(),
            });
        }
        let mut matching: Vec<(usize, &LibraryArtifact)> = Vec::new();
        for (index, library) in usable.iter().copied() {
            let version_ok = spec.version.as_ref().is_none_or(|selector| {
                library
                    .package()
                    .is_some_and(|(_, version)| selector.matches(version))
            });
            // One unit reported twice (same file) is one library.
            if version_ok && !matching.iter().any(|(_, kept)| kept.path == library.path) {
                matching.push((index, library));
            }
        }
        match matching.as_slice() {
            [(index, _)] => Ok(*index),
            [] => Err(SelectionError::NoVersionMatch(
                usable.into_iter().map(|(_, library)| library).collect(),
            )),
            _ => Err(SelectionError::Ambiguous(
                matching.into_iter().map(|(_, library)| library).collect(),
            )),
        }
    }

    /// The `CONFIG_INVALID` error for an entry naming declarations the
    /// suite build compiles (see [`Declarations::linked`]) none of which
    /// Cargo built a library for: an optional dependency the suite's
    /// features leave off, a dependency declared for another platform, or
    /// a package without a library target.
    fn unbuilt_declaration_error(
        &self,
        request: &FixtureDependencyRequest<'_>,
        entry: &Entry<'_>,
        named: &[&LinkedDeclaration<'_>],
    ) -> Error {
        let suite = request.suite;
        let optional = named.iter().find(|declaration| declaration.dep.optional);
        let platform = named
            .iter()
            .find(|declaration| declaration.dep.target.is_some());
        let (cause, fix) = if let Some(declaration) = optional {
            let (package, dep) = (declaration.declarer, declaration.dep);
            let features = package.features_enabling(dep.key());
            let features = if features.is_empty() {
                "no feature".to_string()
            } else {
                format!(
                    "feature{} {}",
                    if features.len() == 1 { "" } else { "s" },
                    quoted_list(&features)
                )
            };
            (
                format!(
                    "`{key}` is an optional dependency of `{package}` (declared in {table}) that \
                     this suite's build leaves off: suite \"{suite_name}\" builds with features \
                     [{suite_features}], and `{package}` enables `{key}` through {features}.",
                    key = dep.key(),
                    package = package.name,
                    table = declaration.table(),
                    suite_name = suite.name,
                    suite_features = quoted_list(&suite.features),
                ),
                format!(
                    "Fix: add the feature that enables `{key}` to suite \"{suite_name}\"'s \
                     `features`, or remove the entry.",
                    key = dep.key(),
                    suite_name = suite.name,
                ),
            )
        } else if let Some(declaration) = platform {
            (
                format!(
                    "`{key}` is declared in {table} of `{package}`, and Cargo did not build it \
                     for this host ({host}).",
                    key = declaration.dep.key(),
                    table = declaration.table(),
                    package = declaration.declarer.name,
                    host = request.host_triple,
                ),
                "Fix: remove the entry, or run the suite on a host the dependency is declared \
                 for."
                    .to_string(),
            )
        } else {
            let declaration = named[0];
            (
                format!(
                    "{label} is {described}, but Cargo built no library for it in this suite's \
                     build.",
                    label = Self::declaration_label(declaration),
                    described = declaration.dep.describe(),
                ),
                "Fix: check that the dependency has a library target, or remove the entry."
                    .to_string(),
            )
        };
        self.entry_error(request, entry, &cause, &fix)
    }

    /// Build the `CONFIG_INVALID` error for an entry that did not resolve
    /// to exactly one library by library or package name.
    fn selection_error(
        &self,
        request: &FixtureDependencyRequest<'_>,
        entry: &Entry<'_>,
        error: SelectionError<'_>,
    ) -> Error {
        let dylib_crate = request.dylib_crate;
        let name = &entry.spec.name;
        let (cause, fix) = match error {
            SelectionError::Missing { host_only } if !host_only.is_empty() => (
                format!(
                    "`{name}` is a crate Cargo built only for the host, as a build-time \
                     dependency of a proc macro or build script ({libraries}); `{dylib_crate}` \
                     does not link it, so there is no build of it fixtures could use.",
                    libraries = in_version_order(host_only)
                        .iter()
                        .map(|library| describe_library(library))
                        .collect::<Vec<_>>()
                        .join(", "),
                ),
                format!("Fix: make `{name}` a dependency of `{dylib_crate}`, or remove the entry."),
            ),
            SelectionError::Missing { .. } => self.missing_cause(request, entry),
            SelectionError::Ambiguous(libraries) => {
                let libraries = in_version_order(libraries);
                (
                    format!(
                        "it matches {count} different libraries Cargo built for the suite: \
                         {listed}. {provenance}",
                        count = libraries.len(),
                        listed = self.describe_marked(request, &libraries),
                        provenance = provenance(request),
                    ),
                    self.choose_version_fix(request, entry, &libraries),
                )
            }
            SelectionError::NoVersionMatch(libraries) => {
                let libraries = in_version_order(libraries);
                (
                    format!(
                        "it names version {version}, but the dependency graph Cargo built for \
                         the suite holds only {listed}. {provenance}",
                        version = entry
                            .spec
                            .version
                            .as_ref()
                            .map(ToString::to_string)
                            .unwrap_or_default(),
                        listed = self.describe_marked(request, &libraries),
                        provenance = provenance(request),
                    ),
                    self.choose_version_fix(request, entry, &libraries),
                )
            }
        };
        self.entry_error(request, entry, &cause, &fix)
    }

    /// The declaration of the suite build that names `library`'s build,
    /// if any: `` `key` `` and where it is declared, for marking the
    /// candidates of an undeclared entry.
    fn declaring<'d>(
        &self,
        request: &'d FixtureDependencyRequest<'_>,
        library: &LibraryArtifact,
    ) -> Option<LinkedDeclaration<'d>> {
        request
            .declarations?
            .linked()
            .into_iter()
            .find(|declaration| {
                self.narrow(declaration.dep)
                    .iter()
                    .any(|&index| self.libraries[index].path == library.path)
            })
    }

    /// The candidates described and joined with `; `, each build a
    /// declaration of the suite build names marked with it.
    fn describe_marked(
        &self,
        request: &FixtureDependencyRequest<'_>,
        libraries: &[&LibraryArtifact],
    ) -> String {
        libraries
            .iter()
            .map(|library| match self.declaring(request, library) {
                Some(declaration) => format!(
                    "{} — the build {}",
                    describe_library(library),
                    declared_as(&declaration)
                ),
                None => describe_library(library),
            })
            .collect::<Vec<_>>()
            .join("; ")
    }

    /// The fix for an undeclared entry that names a version no candidate
    /// has, or none while several candidates remain: example selectors,
    /// the build a declaration names first. Candidates sharing a version
    /// cannot be told apart by one, so they get an explanation instead.
    fn choose_version_fix(
        &self,
        request: &FixtureDependencyRequest<'_>,
        entry: &Entry<'_>,
        libraries: &[&LibraryArtifact],
    ) -> String {
        let name = &entry.spec.name;
        let shares_version = |library: &LibraryArtifact| {
            libraries
                .iter()
                .filter(|other| other.version() == library.version())
                .count()
                > 1
        };
        let (tied, distinct): (Vec<&LibraryArtifact>, Vec<&LibraryArtifact>) = libraries
            .iter()
            .copied()
            .partition(|library| shares_version(library));
        // The build a declaration of the suite build names comes first.
        let mut ordered = distinct;
        ordered.sort_by_key(|library| self.declaring(request, library).is_none());
        let mut fix = String::new();
        if let Some(first) = ordered.first() {
            fix = format!(
                "Fix: name the version you mean, for example {}",
                version_examples(name, &ordered)
            );
            if let Some(declaration) = self.declaring(request, first) {
                let _ = write!(
                    fix,
                    " — the first is the build {}",
                    declared_as(&declaration)
                );
            }
            fix.push('.');
        }
        if tied.is_empty() {
            return fix;
        }
        let one_package = tied.iter().all(|library| {
            library.package_id.is_some() && library.package_id == tied[0].package_id
        });
        let tie = if one_package {
            format!(
                "Cargo built {} more than once for the suite, and a version cannot tell the \
                 builds apart: lihaaf cannot know which one fixtures need. Report this with the \
                 `--verbose` output.",
                describe_package(tied[0])
            )
        } else {
            let declared = tied
                .iter()
                .find_map(|library| self.declaring(request, library));
            match declared {
                Some(declaration) => format!(
                    "{listed} share a version, so a version cannot tell them apart; list \
                     \"{key}\" to get the build {as_declared}.",
                    listed = tied
                        .iter()
                        .map(|library| describe_library(library))
                        .collect::<Vec<_>>()
                        .join(" and "),
                    key = declaration.dep.key(),
                    as_declared = declared_as(&declaration),
                ),
                None => format!(
                    "{listed} share a version but come from different sources, so a version \
                     cannot tell them apart. Declare the one fixtures need — as a dependency of \
                     `{dylib_crate}`, or {collect} — and list its key: lihaaf then picks the \
                     build by its source.",
                    listed = tied
                        .iter()
                        .map(|library| describe_library(library))
                        .collect::<Vec<_>>()
                        .join(" and "),
                    dylib_crate = request.dylib_crate,
                    collect = self.collect_hint(request, entry),
                ),
            }
        };
        if fix.is_empty() {
            format!("Fix: {tie}")
        } else {
            format!("{fix} {tie}")
        }
    }

    /// Why an entry matches nothing at all, from the declarations: a
    /// `[dev-dependencies]` or `[build-dependencies]` entry the suite
    /// build does not link, a dependency of the configuration's package
    /// rather than the dylib's, or no declaration. (A declaration of the
    /// dylib's own `[dependencies]` never gets here: it is resolved, or
    /// explained when unbuilt, by [`Self::resolve_declared`].)
    fn missing_cause(
        &self,
        request: &FixtureDependencyRequest<'_>,
        entry: &Entry<'_>,
    ) -> (String, String) {
        let dylib_crate = request.dylib_crate;
        let name = &entry.spec.name;
        let crate_name = entry.spec.crate_name();
        let configuration_package = request
            .declarations
            .and_then(Declarations::configuration_package)
            .map_or(dylib_crate, |package| package.name.as_str());
        let mentions = request
            .declarations
            .map(|declarations| declarations.mentioning(&crate_name))
            .unwrap_or_default();
        if let Some((package, dep)) = mentions.first() {
            let (reason, fix) = self.unlinked_cause(request, entry, package, dep);
            return (
                format!(
                    "`{name}` is declared in {table} of `{package}`. {reason}",
                    table = dep.table(),
                    package = package.name,
                ),
                fix,
            );
        }
        let packages = if configuration_package == dylib_crate {
            format!("`{dylib_crate}`")
        } else {
            format!("`{dylib_crate}` or `{configuration_package}`")
        };
        (
            format!(
                "no dependency of {packages} is named `{name}`, and no library in the dependency \
                 graph Cargo built for the suite is."
            ),
            format!(
                "Fix: make `{name}` a dependency of `{dylib_crate}`; {collect}; or remove the \
                 entry.",
                collect = self.collect_hint(request, entry),
            ),
        )
    }

    /// "for a crate only fixtures use, declare it in [dev-dependencies]
    /// of `<configuration package>`, list it in dev_deps, and set
    /// build_targets" — extended, for a suite without `build_targets`,
    /// with the other entries its `dev_deps` would then have to move (see
    /// [`Self::move_to_extern_crates`]).
    fn collect_hint(&self, request: &FixtureDependencyRequest<'_>, entry: &Entry<'_>) -> String {
        let suite = request.suite;
        let configuration_package = request
            .declarations
            .and_then(Declarations::configuration_package)
            .map_or(request.dylib_crate, |package| package.name.as_str());
        let mut hint = format!(
            "for a crate only fixtures use, declare it in [dev-dependencies] of \
             `{configuration_package}`, list it in dev_deps, and set build_targets = \
             [\"tests\"] on suite \"{suite_name}\"",
            suite_name = suite.name
        );
        if let Some(clause) = self.move_to_extern_crates(request, entry) {
            hint.push_str(&clause);
        }
        hint
    }

    /// For a suite without `build_targets`, the clause telling the reader
    /// to move the suite's other `dev_deps` entries that are dependencies
    /// of the dylib — they name no top-level `[dev-dependencies]` entry of
    /// the configuration's package, and resolve through the dylib's
    /// declarations or graph — to `extern_crates`: once
    /// `build_targets = ["tests"]` is set, `dev_deps` may name
    /// `[dev-dependencies]` entries only. `None` when there is nothing to
    /// move.
    fn move_to_extern_crates(
        &self,
        request: &FixtureDependencyRequest<'_>,
        current: &Entry<'_>,
    ) -> Option<String> {
        let suite = request.suite;
        if is_staged(suite) {
            return None;
        }
        let declarations = request.declarations?;
        let configuration = declarations.configuration_package()?;
        let current = current.spec.crate_name();
        let linked = declarations.linked();
        let movable: Vec<String> = suite
            .dev_deps
            .iter()
            .filter(|entry| {
                let Ok(spec) = CrateSpec::parse(entry) else {
                    return false;
                };
                let name = spec.crate_name();
                let dev_dependency = configuration.dependencies.iter().any(|dep| {
                    dep.kind == DependencyKind::Dev
                        && dep.target.is_none()
                        && (dep.has_key(&name) || dep.renames_package(&name))
                });
                let of_the_dylib = linked
                    .iter()
                    .any(|d| d.dep.has_key(&name) || d.dep.renames_package(&name))
                    || self.libraries.iter().any(|library| {
                        library.usable_by_fixtures()
                            && (library.crate_name == name
                                || library
                                    .package_name()
                                    .is_some_and(|package| package.replace('-', "_") == name))
                    });
                name != current && !dev_dependency && of_the_dylib
            })
            .cloned()
            .collect();
        (!movable.is_empty()).then(|| {
            format!(
                ", and move {} from dev_deps to extern_crates (such a suite's dev_deps name \
                 [dev-dependencies] entries only)",
                quoted_list(&movable)
            )
        })
    }

    /// Why the suite build does not compile `dep`, a declaration of
    /// `package` that is not one of [`Declarations::linked`], and the
    /// fix: `(reason, fix)`, both full sentences.
    fn unlinked_cause(
        &self,
        request: &FixtureDependencyRequest<'_>,
        entry: &Entry<'_>,
        package: &PackageDeclarations,
        dep: &DeclaredDependency,
    ) -> (String, String) {
        let dylib_crate = request.dylib_crate;
        let suite = request.suite;
        let name = &entry.spec.name;
        let configuration_package = request
            .declarations
            .and_then(Declarations::configuration_package)
            .map_or(dylib_crate, |package| package.name.as_str());
        let collect_hint = self.collect_hint(request, entry);
        match dep.kind {
            DependencyKind::Build => (
                format!(
                    "Build-script dependencies are compiled for the host and never linked by \
                     `{dylib_crate}`."
                ),
                format!(
                    "Fix: make `{name}` a [dependencies] entry of `{dylib_crate}` if fixtures use \
                     it, or remove the entry."
                ),
            ),
            // A top-level dev-dependency of the configuration's package:
            // collectable.
            DependencyKind::Dev
                if package.name == configuration_package && dep.target.is_none() =>
            {
                if is_staged(suite) {
                    (
                        "A build_targets = [\"tests\"] suite builds only the [dev-dependencies] \
                         its dev_deps lists, and this one is not listed."
                            .to_string(),
                        format!(
                            "Fix: add \"{key}\" to suite \"{suite_name}\"'s dev_deps, or remove \
                             the entry.",
                            key = dep.key(),
                            suite_name = suite.name,
                        ),
                    )
                } else {
                    let moving = self
                        .move_to_extern_crates(request, entry)
                        .unwrap_or_default();
                    (
                        format!(
                            "The suite build compiles `{dylib_crate}`'s library and its \
                             [dependencies] only."
                        ),
                        if entry.key == EntryKey::ExternCrates {
                            format!(
                                "Fix: extern_crates entries are never collected from \
                                 dev-dependencies: list \"{key}\" in dev_deps and set \
                                 build_targets = [\"tests\"] on suite \"{suite_name}\"{moving}; or \
                                 remove the entry.",
                                key = dep.key(),
                                suite_name = suite.name,
                            )
                        } else {
                            format!(
                                "Fix: set build_targets = [\"tests\"] on suite \"{suite_name}\" so \
                                 lihaaf builds the [dev-dependencies] listed in dev_deps{moving}; \
                                 or remove the entry.",
                                suite_name = suite.name
                            )
                        },
                    )
                }
            }
            DependencyKind::Dev => (
                if dep.target.is_some() {
                    "lihaaf collects only top-level [dev-dependencies], not platform-specific \
                     ones."
                        .to_string()
                } else {
                    format!(
                        "lihaaf collects only the [dev-dependencies] of `{configuration_package}` \
                         (with build_targets = [\"tests\"]), never those of `{package}`.",
                        package = package.name,
                    )
                },
                format!("Fix: {collect_hint}; or remove the entry."),
            ),
            DependencyKind::Normal => (
                format!(
                    "The suite build does not compile it: it builds `{dylib_crate}` and its \
                     dependencies."
                ),
                format!(
                    "Fix: make `{name}` a dependency of `{dylib_crate}`; {collect_hint}; or remove \
                     the entry."
                ),
            ),
        }
    }

    /// Assemble an entry's `CONFIG_INVALID` message: the cause, why it
    /// matters, the fix (extended when the entry was inherited), the
    /// spelling rule, and notes about libraries the graph does hold.
    fn entry_error(
        &self,
        request: &FixtureDependencyRequest<'_>,
        entry: &Entry<'_>,
        cause: &str,
        fix: &str,
    ) -> Error {
        let suite = request.suite;
        let crate_name = entry.spec.crate_name();
        let key = entry.key.name();
        let mut message = format!(
            "suite \"{suite_name}\": {key} entry \"{text}\" does not resolve: {cause}\n\
             Why this matters: lihaaf passes every extern_crates / dev_deps entry to each \
             fixture as an `--extern` flag. Without exactly one library to point at, fixtures \
             that use `{crate_name}` would fail with crate-resolution or type errors instead of \
             exercising `{dylib_crate}`, and `--bless` would record those errors as snapshots.\n\
             {fix}",
            suite_name = suite.name,
            text = entry.text,
            dylib_crate = request.dylib_crate,
        );
        // `write!` into a `String` cannot fail (`fmt::Write for String` is
        // infallible), so the `fmt::Result`s below are discarded.
        let inherited = match entry.key {
            EntryKey::ExternCrates => suite.inherited.extern_crates,
            EntryKey::DevDeps => suite.inherited.dev_deps,
        };
        if inherited {
            // Each suggestion must be a list the configuration accepts:
            // extern_crates starts with the dylib crate, and a staged
            // suite needs at least one dev_deps entry.
            let own_list = match entry.key {
                EntryKey::ExternCrates => format!(
                    "give the suite its own extern_crates (extern_crates = [\"{dylib}\"] when \
                     its fixtures use only `{dylib}`)",
                    dylib = request.dylib_crate,
                ),
                EntryKey::DevDeps if is_staged(suite) => {
                    "give the suite its own dev_deps listing only the [dev-dependencies] its \
                     fixtures use (a build_targets = [\"tests\"] suite needs at least one), or \
                     drop build_targets from the suite"
                        .to_string()
                }
                EntryKey::DevDeps => {
                    "give the suite its own dev_deps (dev_deps = [] when it needs none)".to_string()
                }
            };
            let _ = write!(
                message,
                "\nNote: suite \"{suite_name}\" has no {key} of its own and inherits the \
                 top-level [package.metadata.lihaaf] list, which is where \"{text}\" comes from. \
                 If its fixtures do not use `{crate_name}`, {own_list}. Features are not \
                 inherited, so a crate the top-level features enable may be missing from a suite \
                 that sets none.",
                suite_name = suite.name,
                text = entry.text,
            );
        }
        let mut hinted = BTreeSet::new();
        for library in &self.libraries {
            let Some((package, _)) = library.package() else {
                continue;
            };
            if package.replace('-', "_") == crate_name
                && library.crate_name != crate_name
                && hinted.insert(library.crate_name.clone())
            {
                let _ = write!(
                    message,
                    "\nNote: package `{package}` provides the library `{}`, which fixtures \
                     import as `{}`.",
                    library.crate_name, library.crate_name
                );
            }
        }
        for rejected in self.rejected.iter().filter(|r| r.crate_name == crate_name) {
            let _ = write!(
                message,
                "\nNote: Cargo reported {} for `{crate_name}`, but lihaaf could not use it: {}.",
                rejected.path.display(),
                rejected.reason
            );
        }
        let _ = write!(message, "\n{SPELLING_HINT}");
        config_invalid(message)
    }

    /// Recreate `dir` with every library's [`LibraryArtifact::fixture_files`].
    /// Returns, per library, the path of its `--extern` file inside `dir`
    /// (`None` for a library with no file there, which only a host-side
    /// rlib can be — never a fixture's `--extern`).
    fn materialize(
        &self,
        dir: &Path,
        primary_file_name: &std::ffi::OsStr,
        dylib_crate: &str,
        warnings: &mut Vec<String>,
        suite_name: &str,
    ) -> Result<Vec<Option<PathBuf>>, Error> {
        crate::util::remove_path_race_free(dir, "fixture dependency directory")?;
        std::fs::create_dir_all(dir).map_err(|e| {
            Error::io(
                e,
                "creating the fixture dependency directory",
                Some(dir.to_path_buf()),
            )
        })?;

        // File name in `dir` → the file it came from and the library that
        // placed it, so two different libraries can never silently share
        // a name.
        let mut placed: std::collections::BTreeMap<std::ffi::OsString, (PathBuf, usize)> =
            std::collections::BTreeMap::new();
        let mut copied = 0usize;
        let mut first_link_error: Option<std::io::Error> = None;
        let mut linked = Vec::with_capacity(self.libraries.len());
        for (index, library) in self.libraries.iter().enumerate() {
            let mut extern_path = None;
            for file in library.fixture_files() {
                let Some(name) = file.file_name() else {
                    continue;
                };
                let clash = |holder| {
                    FileNameClash {
                        dir,
                        name,
                        library,
                        holder,
                        dylib_crate,
                    }
                    .into_error()
                };
                let destination = dir.join(name);
                if name == primary_file_name {
                    return Err(clash(Holder::ManagedDylib));
                }
                match placed.get(name) {
                    Some((source, _)) if source == file => {}
                    Some((_, other)) => {
                        return Err(clash(Holder::Library(&self.libraries[*other])));
                    }
                    None => {
                        match link_or_copy(file, &destination, |from, to| {
                            std::fs::hard_link(from, to)
                        }) {
                            Ok(Placement::Linked) => {}
                            Ok(Placement::Copied { link_error }) => {
                                copied += 1;
                                first_link_error.get_or_insert(link_error);
                            }
                            // The directory was just recreated, so the name
                            // is taken by a file placed under a name that the
                            // filesystem considers equal (a case-insensitive
                            // filesystem) — never overwrite it.
                            Err(PlaceError::Taken) => {
                                let holder = placed
                                    .iter()
                                    .find(|(other, _)| {
                                        other.to_string_lossy().to_lowercase()
                                            == name.to_string_lossy().to_lowercase()
                                    })
                                    .map_or(Holder::Unknown, |(_, (_, other))| {
                                        Holder::Library(&self.libraries[*other])
                                    });
                                return Err(clash(holder));
                            }
                            Err(PlaceError::Io(error)) => return Err(error),
                        }
                        placed.insert(name.to_os_string(), (file.to_path_buf(), index));
                    }
                }
                if file == library.path {
                    extern_path = Some(destination);
                }
            }
            linked.push(extern_path);
        }
        if let Some(error) = first_link_error {
            warnings.push(format!(
                "suite \"{suite_name}\": could not hard-link {copied} libraries into {} \
                 (first error: {error}); copied them instead, which costs disk space and time \
                 on every run",
                dir.display()
            ));
        }
        Ok(linked)
    }
}

/// Where the candidates of an undeclared entry come from. In a plain
/// suite every one is part of the dylib's own dependency graph; a staged
/// suite's graph also holds the collected `[dev-dependencies]`, and lihaaf
/// cannot tell which of their libraries the dylib itself links.
fn provenance(request: &FixtureDependencyRequest<'_>) -> String {
    if is_staged(request.suite) {
        format!(
            "The graph holds `{dylib}`'s dependencies and the collected [dev-dependencies]; a \
             crate a fixture uses with `{dylib}` must be the build `{dylib}` links.",
            dylib = request.dylib_crate
        )
    } else {
        format!(
            "Every one of them is in `{dylib}`'s dependency graph.",
            dylib = request.dylib_crate
        )
    }
}

/// "`consumer` declares as `md-5`" / "collected as the [dev-dependencies]
/// entry `alias` of `consumer`", for marking a declared build.
fn declared_as(declaration: &LinkedDeclaration<'_>) -> String {
    match declaration.group {
        LinkGroup::Dylib => format!(
            "`{}` declares as `{}`",
            declaration.declarer.name,
            declaration.dep.key()
        ),
        LinkGroup::Collected => format!(
            "collected as the [dev-dependencies] entry `{}` of `{}`",
            declaration.dep.key(),
            declaration.declarer.name
        ),
    }
}

/// `name@version` of a library's package (its path without a package id).
fn describe_package(library: &LibraryArtifact) -> String {
    match library.package() {
        Some((name, version)) => format!("{name}@{version}"),
        None => library.path.display().to_string(),
    }
}

/// `libraries` sorted by package name, then semantic version (a
/// pre-release before its release), then file path.
fn in_version_order(mut libraries: Vec<&LibraryArtifact>) -> Vec<&LibraryArtifact> {
    libraries.sort_by_cached_key(|library| {
        let (name, version) = library.package().unwrap_or(("", ""));
        (
            name.to_string(),
            version_precedence(version),
            library.path.clone(),
        )
    });
    libraries
}

/// `(major, minor, patch, is_release, pre-release text)` for ordering;
/// a version that does not parse sorts first.
fn version_precedence(version: &str) -> Option<(u64, u64, u64, bool, String)> {
    let version = version.split('+').next()?;
    let (core, pre) = match version.split_once('-') {
        Some((core, pre)) => (core, Some(pre)),
        None => (version, None),
    };
    let mut parts = core.split('.').map(|part| part.parse::<u64>().ok());
    let (Some(Some(major)), Some(Some(minor)), Some(Some(patch)), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return None;
    };
    Some((
        major,
        minor,
        patch,
        pre.is_none(),
        pre.unwrap_or_default().to_string(),
    ))
}

/// `"name@x.y", "name@z.w"` — one example selector per listed library,
/// at the precision that tells them apart.
fn version_examples(name: &str, libraries: &[&LibraryArtifact]) -> String {
    let versions: Vec<&str> = libraries
        .iter()
        .filter_map(|library| library.package().map(|(_, version)| version))
        .collect();
    if versions.is_empty() {
        return format!("\"{name}@<version>\"");
    }
    let mut examples: Vec<String> = Vec::new();
    for version in &versions {
        let core = version.split(['-', '+']).next().unwrap_or(version);
        let parts: Vec<&str> = core.split('.').collect();
        // The shortest prefix (MAJOR, then MAJOR.MINOR, ...) that no other
        // listed version shares.
        let mut chosen = (*version).to_string();
        for len in 1..=parts.len() {
            let prefix = parts[..len].join(".");
            let unique = versions
                .iter()
                .filter(|other| other != &version)
                .all(|other| {
                    let other_core = other.split(['-', '+']).next().unwrap_or(other);
                    let other_parts: Vec<&str> = other_core.split('.').collect();
                    other_parts.len() < len || other_parts[..len].join(".") != prefix
                });
            if unique && !version.contains('-') {
                chosen = prefix;
                break;
            }
        }
        let example = format!("\"{name}@{chosen}\"");
        if !examples.contains(&example) {
            examples.push(example);
        }
    }
    examples.join(" or ")
}

fn config_invalid(message: String) -> Error {
    Error::Session(Outcome::ConfigInvalid { message })
}

/// What already holds a file name a library needs in the fixture
/// dependency directory.
enum Holder<'a> {
    /// The managed copy of the dylib, whose name is reserved.
    ManagedDylib,
    /// Another library of the build graph.
    Library(&'a LibraryArtifact),
    /// A file lihaaf cannot attribute (the filesystem reported the name
    /// as taken).
    Unknown,
}

/// A library that needs a file name something else in the fixture
/// dependency directory already uses.
struct FileNameClash<'a> {
    dir: &'a Path,
    name: &'a std::ffi::OsStr,
    library: &'a LibraryArtifact,
    holder: Holder<'a>,
    dylib_crate: &'a str,
}

impl FileNameClash<'_> {
    /// The `CONFIG_INVALID` error naming both claimants and a fix that
    /// fits them: one package built twice needs an `rlib` crate type,
    /// two packages need distinct library names.
    fn into_error(self) -> Error {
        let Self {
            dir,
            name,
            library,
            holder,
            dylib_crate,
        } = self;
        let name = name.to_string_lossy();
        let needs = format!(
            "{} needs the file name {name} in the fixture dependency directory {}",
            describe_library(library),
            dir.display()
        );
        let (claim, fix) = match holder {
            Holder::ManagedDylib => (
                format!("{needs}, which the managed copy of the `{dylib_crate}` dylib uses."),
                format!(
                    "Fix: give the library a name different from `{dylib_crate}`'s (`[lib] name` \
                     in its Cargo.toml)."
                ),
            ),
            Holder::Library(other)
                if other.package_id.is_some() && other.package_id == library.package_id =>
            {
                (
                    format!(
                        "{needs}, and so does another build of the same package, {}. Cargo \
                         compiled the package once for `{dylib_crate}` and once, as a Rust \
                         dynamic library without an rlib, for a proc macro or build script.",
                        describe_library(other)
                    ),
                    "Fix: add `rlib` to the package's crate types (`crate-type = [\"rlib\", \
                     \"dylib\"]`), so proc macros and build scripts link it statically and only \
                     the build fixtures load needs the name."
                        .to_string(),
                )
            }
            Holder::Library(other) => (
                format!(
                    "{needs}, and so does {}, a different package.",
                    describe_library(other)
                ),
                "Fix: give the two packages' libraries distinct names (`[lib] name`), or keep \
                 only one of them in the suite's build."
                    .to_string(),
            ),
            Holder::Unknown => (
                format!(
                    "{needs}, and the filesystem reports that name as taken (it may treat names \
                     that differ only in case as one name)."
                ),
                "Fix: give the libraries names that differ in more than letter case.".to_string(),
            ),
        };
        config_invalid(format!(
            "{claim}\n\
             Why this matters: fixtures find every library through that one directory; one of \
             the two would be hidden, and rustc would load the wrong crate.\n\
             {fix}"
        ))
    }
}

/// How [`link_or_copy`] placed a file.
#[derive(Debug)]
enum Placement {
    /// A hard link to the source.
    Linked,
    /// A copy, because the filesystem cannot hard-link the source there.
    Copied {
        /// Why linking failed.
        link_error: std::io::Error,
    },
}

/// Why [`link_or_copy`] did not place a file.
#[derive(Debug)]
enum PlaceError {
    /// The destination name is taken. The file there is never replaced.
    Taken,
    /// Linking failed for a reason a copy cannot fix, or the copy failed.
    Io(Error),
}

/// Hard-link `source` at `destination` with `hard_link`, or copy it when
/// the filesystem cannot link there (another device, no hard-link
/// support, the link-count limit — see [`link_unsupported`]).
///
/// A taken destination is [`PlaceError::Taken`], never overwritten: two
/// libraries claiming one name is a clash the caller reports. Any other
/// link failure is an error too, since a copy would fail the same way or
/// hide the problem.
fn link_or_copy(
    source: &Path,
    destination: &Path,
    hard_link: impl FnOnce(&Path, &Path) -> std::io::Result<()>,
) -> Result<Placement, PlaceError> {
    let link_error = match hard_link(source, destination) {
        Ok(()) => return Ok(Placement::Linked),
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
            return Err(PlaceError::Taken);
        }
        Err(error) if link_unsupported(&error) => error,
        Err(error) => {
            return Err(PlaceError::Io(Error::io(
                error,
                format!(
                    "hard-linking {} into the fixture dependency directory",
                    source.display()
                ),
                Some(destination.to_path_buf()),
            )));
        }
    };
    // `create_new` keeps the never-overwrite rule for the copy too; the
    // permissions follow the source, as `std::fs::copy` would.
    let copied = std::fs::File::options()
        .write(true)
        .create_new(true)
        .open(destination)
        .and_then(|mut target| {
            let mut from = std::fs::File::open(source)?;
            std::io::copy(&mut from, &mut target)?;
            target.set_permissions(from.metadata()?.permissions())
        });
    match copied {
        Ok(_) => Ok(Placement::Copied { link_error }),
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => Err(PlaceError::Taken),
        Err(error) => Err(PlaceError::Io(Error::io(
            error,
            format!(
                "copying {} into the fixture dependency directory (hard link failed: \
                 {link_error})",
                source.display()
            ),
            Some(destination.to_path_buf()),
        ))),
    }
}

/// True when a hard-link failure means the filesystem cannot link
/// `source` at the destination at all — the files are on different
/// devices, the filesystem has no hard links, or the source reached the
/// link-count limit — so a copy is the right fallback.
fn link_unsupported(error: &std::io::Error) -> bool {
    #[cfg(unix)]
    if let Some(code) = error.raw_os_error() {
        // `EPERM` is how Linux reports a filesystem without hard-link
        // support; a missing permission is `EACCES`, which a copy would
        // hit too.
        return [
            libc::EXDEV,
            libc::EPERM,
            libc::EMLINK,
            libc::ENOTSUP,
            libc::EOPNOTSUPP,
            libc::ENOSYS,
        ]
        .contains(&code);
    }
    matches!(
        error.kind(),
        std::io::ErrorKind::CrossesDevices
            | std::io::ErrorKind::Unsupported
            | std::io::ErrorKind::TooManyLinks
    )
}

/// Accept a Cargo-reported library file only when it is a regular file
/// (not a symlink, directory, or missing path), and return its canonical
/// form for `--extern`.
fn validate_library_file(file: &Path) -> Result<PathBuf, String> {
    let parent = file
        .parent()
        .ok_or_else(|| "the path has no parent directory".to_string())?;
    match file.symlink_metadata() {
        Ok(meta) if meta.is_file() => {}
        Ok(meta) if meta.file_type().is_symlink() => {
            return Err("it is a symbolic link, not a regular file".to_string());
        }
        Ok(_) => return Err("it is not a regular file".to_string()),
        Err(e) => return Err(format!("it cannot be inspected ({e})")),
    }
    crate::util::canonicalize_within_base(parent, file)
        .map_err(|e| format!("it cannot be canonicalized ({e})"))
}

/// `name@version (path)` when the package id parses, else `path`.
fn describe_library(library: &LibraryArtifact) -> String {
    match library.package() {
        Some((name, version)) => format!("{name}@{version} ({})", library.path.display()),
        None => library.path.display().to_string(),
    }
}

/// The parts of a Cargo package id.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct PackageIdParts<'a> {
    /// The package name.
    name: &'a str,
    /// The package version.
    version: &'a str,
    /// The source, in the spelling `cargo metadata` uses for a
    /// dependency's `source` (`registry+https://...`, `git+https://...`,
    /// `path+file:///...`), without a git revision.
    source: &'a str,
}

/// Split a Cargo package id into its name, version, and source.
///
/// Handles the package-id-spec form Cargo emits since 1.77
/// (`<source>#<name>@<version>`, or `<source>#<version>` when the name
/// equals the source's last path segment) and the earlier
/// `<name> <version> (<source>)` form, whose git sources carry the
/// revision after `#`.
fn parse_package_id(package_id: &str) -> Option<PackageIdParts<'_>> {
    if let Some(rest) = package_id.strip_suffix(')')
        && let Some((head, source)) = rest.split_once(" (")
    {
        let mut parts = head.split(' ');
        let (Some(name), Some(version), None) = (parts.next(), parts.next(), parts.next()) else {
            return None;
        };
        let source = source.split_once('#').map_or(source, |(source, _)| source);
        return Some(PackageIdParts {
            name,
            version,
            source,
        });
    }
    let (source, fragment) = package_id.rsplit_once('#')?;
    let (name, version) = match fragment.rsplit_once('@') {
        Some((name, version)) => (name, version),
        None => {
            let path = source.split('?').next().unwrap_or(source);
            (path.trim_end_matches('/').rsplit('/').next()?, fragment)
        }
    };
    (!name.is_empty() && !version.is_empty()).then_some(PackageIdParts {
        name,
        version,
        source,
    })
}

/// Split a Cargo package id into package name and version (see
/// [`parse_package_id`]).
fn package_name_and_version(package_id: &str) -> Option<(&str, &str)> {
    parse_package_id(package_id).map(|id| (id.name, id.version))
}

/// A suite's fixture dependency directory:
/// `<workspace_target>/lihaaf/deps` for the default suite,
/// `deps-<suite>` for named suites (mirroring the manifest naming). It
/// lives beside the manifest rather than in the per-session temp
/// directory so a `--verbose` rustc command line stays re-runnable after
/// the session ends; the next session recreates it.
pub fn fixture_dependency_dir(workspace_target: &Path, suite_name: &str) -> PathBuf {
    let lihaaf_dir = workspace_target.join("lihaaf");
    if suite_name == crate::config::DEFAULT_SUITE_NAME {
        lihaaf_dir.join("deps")
    } else {
        lihaaf_dir.join(format!("deps-{suite_name}"))
    }
}

/// Parameters needed to build the dylib.
#[derive(Debug, Clone)]
pub struct BuildParams<'a> {
    /// `dylib_crate` from the metadata.
    pub crate_name: &'a str,
    /// `features` from the metadata.
    pub features: &'a [String],
    /// Path to the consumer's `Cargo.toml`.
    pub manifest_path: &'a Path,
    /// Where to put the lihaaf-private target directory. Caller chooses;
    /// session uses `<workspace_target>/lihaaf-build`.
    pub target_dir: &'a Path,
    /// Captured rustc identity: its host triple is the `--target` of the
    /// build.
    pub toolchain: &'a Toolchain,
    /// How the build adds `-C prefer-dynamic` (resolved once per session).
    pub rustflags: &'a SuiteRustflags,
}

/// How a suite build adds `-C prefer-dynamic` to the compiler flags
/// Cargo uses for the crates the dylib links, keeping the caller's own
/// flags wherever Cargo reads them from.
///
/// Cargo reads target flags from exactly one source, the first that is
/// set: `CARGO_ENCODED_RUSTFLAGS`, `RUSTFLAGS`, the `target.<triple>` /
/// `target.<cfg>` `rustflags` of its configuration (joined), and finally
/// `build.rustflags`. Setting either variable would hide every
/// configuration-file flag, so lihaaf joins `-C prefer-dynamic` to the
/// source Cargo already reads: to the variable when the caller set one,
/// and otherwise through `--config <key>=[...]`, which Cargo joins with
/// the same key from its configuration files and environment
/// (`CARGO_BUILD_RUSTFLAGS`, `CARGO_TARGET_<TRIPLE>_RUSTFLAGS`). Which
/// configuration key that is, `build.rustflags` or
/// `target.<host>.rustflags`, is Cargo's answer, not lihaaf's guess: see
/// [`Self::resolve`]. Without the flag the dylib would link the standard
/// library statically and no fixture could use it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum SuiteRustflags {
    /// Append to the environment variable Cargo reads.
    Env {
        /// `RUSTFLAGS`, or `CARGO_ENCODED_RUSTFLAGS` when the caller set it.
        variable: &'static str,
        /// The value, in that variable's encoding.
        value: String,
    },
    /// Join through `--config <key>=["-C", "prefer-dynamic"]`.
    Config {
        /// `build.rustflags` or `target."<host>".rustflags`.
        key: String,
    },
}

/// The `--config` value that appends `-C prefer-dynamic` to `key`.
fn prefer_dynamic_config(key: &str) -> String {
    format!("{key}=[\"-C\", \"prefer-dynamic\"]")
}

/// The cfg the probe adds through `build.rustflags`.
const RUSTFLAGS_PROBE_CFG: &str = "lihaaf_rustflags_probe";

/// The marker the probe's `compile_error!` prints when the cfg is absent.
const RUSTFLAGS_PROBE_MARKER: &str = "lihaaf-rustflags-probe: build.rustflags is not in effect";

impl SuiteRustflags {
    /// Decide how this session's suite builds add `-C prefer-dynamic`.
    ///
    /// When the caller sets `RUSTFLAGS` or `CARGO_ENCODED_RUSTFLAGS`
    /// (see [`Self::from_env_values`]) the flag joins it. Otherwise lihaaf
    /// asks Cargo which configuration key it reads: it builds a one-line
    /// library in `probe_dir` for the host target, from the current
    /// directory (where Cargo looks for its configuration, as it does for
    /// the suite builds), with `--config build.rustflags=["--cfg", ...]`.
    /// The library compiles only if that cfg is set, which happens exactly
    /// when Cargo reads `build.rustflags` — no `target.*` `rustflags`
    /// applies to the host. The probe has no dependencies and is cached in
    /// `probe_dir` like any Cargo build, so it costs one short Cargo run
    /// per session.
    ///
    /// # Errors
    ///
    /// [`Outcome::DylibBuildFailed`] when the probe fails for another
    /// reason (its invocation and Cargo's stderr; the suite build would
    /// fail the same way), [`Error::SubprocessSpawn`] when Cargo cannot be
    /// run, and [`Error::Io`] when the probe cannot be written.
    pub(crate) fn resolve(toolchain: &Toolchain, probe_dir: &Path) -> Result<Self, Error> {
        if let Some(env) = Self::from_env_values(
            std::env::var("RUSTFLAGS").ok().as_deref(),
            std::env::var("CARGO_ENCODED_RUSTFLAGS").ok().as_deref(),
        ) {
            return Ok(env);
        }
        let cwd = std::env::current_dir()
            .map_err(|e| Error::io(e, "reading the current directory", None))?;
        Ok(if build_rustflags_in_effect(toolchain, probe_dir, &cwd)? {
            Self::Config {
                key: "build.rustflags".to_string(),
            }
        } else {
            Self::Config {
                key: format!("target.{:?}.rustflags", toolchain.host),
            }
        })
    }

    /// The flags for a suite build given the caller's `RUSTFLAGS` and
    /// `CARGO_ENCODED_RUSTFLAGS` (each `None` when unset or not valid
    /// Unicode, which Cargo treats as unset), or `None` when Cargo reads
    /// neither.
    ///
    /// Cargo reads `CARGO_ENCODED_RUSTFLAGS` whenever it is set — even to
    /// an empty value — and then ignores `RUSTFLAGS`, so `-C
    /// prefer-dynamic` must join that variable (its flags are separated
    /// by the ASCII unit separator, `\x1f`) or the dylib would be built
    /// without it. Otherwise a set `RUSTFLAGS`, even a blank one, is what
    /// Cargo reads, and the flag joins it (space-separated).
    pub(crate) fn from_env_values(rustflags: Option<&str>, encoded: Option<&str>) -> Option<Self> {
        match (encoded, rustflags) {
            (Some(encoded), _) => Some(Self::Env {
                variable: "CARGO_ENCODED_RUSTFLAGS",
                value: if encoded.is_empty() {
                    "-C\x1fprefer-dynamic".to_string()
                } else {
                    format!("{encoded}\x1f-C\x1fprefer-dynamic")
                },
            }),
            (None, Some(prior)) => Some(Self::Env {
                variable: "RUSTFLAGS",
                value: if prior.trim().is_empty() {
                    "-C prefer-dynamic".to_string()
                } else {
                    format!("{prior} -C prefer-dynamic")
                },
            }),
            (None, None) => None,
        }
    }

    /// Add the flag to `cmd` and return the `(environment, arguments)`
    /// fragments for the copy-pasteable invocation line (each empty when
    /// unused).
    pub(crate) fn apply(&self, cmd: &mut Command) -> (String, String) {
        match self {
            Self::Env { variable, value } => {
                cmd.env(variable, value);
                (format!("{variable}={value:?}"), String::new())
            }
            Self::Config { key } => {
                let config = prefer_dynamic_config(key);
                cmd.arg("--config").arg(&config);
                (String::new(), format!(" --config {config:?}"))
            }
        }
    }
}

/// Whether Cargo, run from `cwd` for `toolchain`'s host, reads target
/// flags from `build.rustflags` (see [`SuiteRustflags::resolve`]).
fn build_rustflags_in_effect(
    toolchain: &Toolchain,
    probe_dir: &Path,
    cwd: &Path,
) -> Result<bool, Error> {
    let manifest = probe_dir.join("Cargo.toml");
    // An empty `[workspace]` keeps Cargo from attaching the probe to a
    // workspace above it; the check-cfg entry keeps the probe free of
    // warnings that a caller's `-D warnings` would turn into errors.
    crate::util::write_file_atomic(
        &manifest,
        format!(
            "[package]\nname = \"lihaaf-rustflags-probe\"\nversion = \"0.0.0\"\n\
             edition = \"2021\"\npublish = false\n\n[lib]\npath = \"lib.rs\"\n\n\
             [lints.rust]\nunexpected_cfgs = {{ level = \"warn\", check-cfg = \
             ['cfg({RUSTFLAGS_PROBE_CFG})'] }}\n\n[workspace]\n"
        )
        .as_bytes(),
    )?;
    crate::util::write_file_atomic(
        &probe_dir.join("lib.rs"),
        format!(
            "#[cfg(not({RUSTFLAGS_PROBE_CFG}))]\ncompile_error!(\"{RUSTFLAGS_PROBE_MARKER}\");\n"
        )
        .as_bytes(),
    )?;
    let target_dir = probe_dir.join("target");
    let layout = BuildLayout::new(&target_dir, &toolchain.host);
    let probe_config = format!("build.rustflags=[\"--cfg\", \"{RUSTFLAGS_PROBE_CFG}\"]");
    let mut cmd = toolchain.cargo_command();
    cmd.current_dir(cwd)
        .arg("build")
        .arg("--quiet")
        .arg("--manifest-path")
        .arg(&manifest)
        .arg("--target-dir")
        .arg(&target_dir)
        .arg("--config")
        .arg(&probe_config);
    let (build_dir_env, target_arg) = apply_layout(&mut cmd, &layout);
    let output = cmd.output().map_err(|e| Error::SubprocessSpawn {
        program: Path::new(&toolchain.cargo).display().to_string(),
        source: e,
    })?;
    if output.status.success() {
        return Ok(true);
    }
    let stderr = String::from_utf8_lossy(&output.stderr);
    if stderr.contains(RUSTFLAGS_PROBE_MARKER) {
        return Ok(false);
    }
    Err(Error::Session(Outcome::DylibBuildFailed {
        invocation: format!(
            "{build_dir_env} {} build --quiet --manifest-path {manifest:?} --target-dir \
             {target_dir:?} --config {probe_config:?} {target_arg} (lihaaf's check of which \
             rustflags setting Cargo reads, run from {})",
            toolchain.cargo_invocation_prefix(),
            cwd.display()
        ),
        stderr: stderr.into_owned(),
    }))
}

/// The warning a session prints once when the caller's environment
/// carries compiler flags for Cargo, or `None`.
///
/// lihaaf builds every suite with an explicit `--target`, and under it
/// Cargo applies `RUSTFLAGS` / `CARGO_ENCODED_RUSTFLAGS` only to the
/// units compiled for the target — the crates the dylib links — and not
/// to proc macros or build scripts. A flag that should reach a proc
/// macro (a `--cfg` it checks, say) silently does not. While either
/// variable is set, Cargo also ignores the `rustflags` of its
/// configuration files, and the warning says so: an adopter who moved
/// flags into `.cargo/config.toml` would otherwise not know why they
/// vanished.
pub(crate) fn rustflags_warning(
    rustflags: Option<&std::ffi::OsStr>,
    encoded: Option<&std::ffi::OsStr>,
) -> Option<String> {
    let non_empty = |value: Option<&std::ffi::OsStr>| value.is_some_and(|v| !v.is_empty());
    let unicode = |value: Option<&std::ffi::OsStr>| value.is_some_and(|v| v.to_str().is_some());
    let scope = "lihaaf builds each suite with an explicit `--target`, so Cargo applies them only \
                 to the crates the dylib links: proc macros and build scripts are built without \
                 them";
    let mut notes = Vec::new();
    // Which variable Cargo reads, by its rules.
    let active = if unicode(encoded) {
        non_empty(encoded).then_some("CARGO_ENCODED_RUSTFLAGS")
    } else if unicode(rustflags) {
        non_empty(rustflags).then_some("RUSTFLAGS")
    } else {
        None
    };
    if let Some(variable) = active {
        notes.push(format!(
            "{variable} is set; {scope}. Cargo also ignores `build.rustflags` and \
             `target.<triple>.rustflags` from its configuration while it is set."
        ));
    }
    if unicode(encoded) && non_empty(rustflags) {
        notes.push(
            "RUSTFLAGS is ignored: Cargo reads CARGO_ENCODED_RUSTFLAGS instead whenever it is \
             set."
                .to_string(),
        );
    }
    for (variable, value) in [
        ("CARGO_ENCODED_RUSTFLAGS", encoded),
        ("RUSTFLAGS", rustflags),
    ] {
        if value.is_some() && !unicode(value) {
            notes.push(format!(
                "{variable} is ignored: it is not valid Unicode, which Cargo requires."
            ));
        }
    }
    (!notes.is_empty()).then(|| notes.join(" "))
}

/// Point `cmd` (a Cargo build command) at `layout`: the host triple as
/// `--target` and the pinned build directory. Returns the matching
/// fragments for the copy-pasteable invocation line.
pub(crate) fn apply_layout(cmd: &mut Command, layout: &BuildLayout) -> (String, String) {
    cmd.arg("--target").arg(layout.triple());
    cmd.env("CARGO_BUILD_BUILD_DIR", layout.build_dir());
    (
        format!("CARGO_BUILD_BUILD_DIR={:?}", layout.build_dir()),
        format!("--target {}", layout.triple()),
    )
}

/// Build the consumer crate as a release-mode dylib.
///
/// Returns the path of the cargo-emitted artifact in the dedicated
/// lihaaf target dir and the dependency graph of the build. The caller
/// copies (or symlinks) the artifact into the suite's fixture dependency
/// directory (see [`managed_dylib_path`]).
///
/// # Errors
///
/// [`Outcome::DylibBuildFailed`] when Cargo fails, [`Error::SubprocessSpawn`]
/// when it cannot be run, and the errors of [`parse_build_output`].
pub fn build(params: &BuildParams<'_>) -> Result<BuildOutput, Error> {
    std::fs::create_dir_all(params.target_dir).map_err(|e| {
        Error::io(
            e,
            "creating lihaaf-build target dir",
            Some(params.target_dir.to_path_buf()),
        )
    })?;
    let layout = BuildLayout::new(params.target_dir, &params.toolchain.host);

    // Compose the cargo invocation. `cargo rustc` is the subcommand
    // because it's the only one whose `--crate-type=dylib` overrides
    // `[lib]` without modifying the consumer's Cargo.toml — confirmed
    // by the inventory-on-dylib spike (the policy).
    let mut cmd = params.toolchain.cargo_command();
    cmd.arg("rustc")
        .arg("-p")
        .arg(params.crate_name)
        .arg("--lib")
        .arg("--release")
        .arg("--crate-type=dylib")
        .arg("--message-format=json-render-diagnostics")
        .arg("--manifest-path")
        .arg(params.manifest_path)
        .arg("--target-dir")
        .arg(params.target_dir);
    let (build_dir_env, target_arg) = apply_layout(&mut cmd, &layout);

    for f in params.features {
        cmd.arg("--features").arg(f);
    }

    // `-C prefer-dynamic` is required for compile-time-link consumers
    // (per the spike's findings). The flags are part of cargo's
    // fingerprint hash; a dedicated target dir avoids thrashing the
    // adopter's normal `cargo build` cache.
    let (rustflags_env, rustflags_args) = params.rustflags.apply(&mut cmd);

    // Format the invocation for diagnostics. The Command's
    // shape (program + args + env) is mirrored so the adopter
    // can paste it into a shell verbatim.
    let invocation = format!(
        "{rustflags_env} {build_dir_env} {} rustc -p {} --lib --release --crate-type=dylib \
         --message-format=json-render-diagnostics --manifest-path {:?} --target-dir {:?} \
         {target_arg}{rustflags_args}{}",
        params.toolchain.cargo_invocation_prefix(),
        params.crate_name,
        params.manifest_path,
        params.target_dir,
        if params.features.is_empty() {
            String::new()
        } else {
            format!(" --features {}", params.features.join(","))
        }
    );

    let output = cmd.output().map_err(|e| Error::SubprocessSpawn {
        program: Path::new(&params.toolchain.cargo).display().to_string(),
        source: e,
    })?;

    if !output.status.success() {
        return Err(Error::Session(Outcome::DylibBuildFailed {
            invocation,
            stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
        }));
    }

    parse_build_output(
        &String::from_utf8_lossy(&output.stdout),
        params.crate_name,
        invocation,
        &layout,
    )
}

/// The `reason` every Cargo JSON message carries.
#[derive(Debug, Deserialize)]
struct MessageReason {
    reason: String,
}

/// One `build-script-executed` JSON message line: what a build script
/// told Cargo to pass on (here, only its native search paths).
#[derive(Debug, Deserialize)]
struct BuildScriptExecuted {
    #[serde(default)]
    package_id: Option<String>,
    /// `cargo:rustc-link-search` values as `[KIND=]PATH`.
    #[serde(default)]
    linked_paths: Vec<String>,
    /// The script's `OUT_DIR`, which says on which side it ran.
    #[serde(default)]
    out_dir: Option<PathBuf>,
}

/// One `compiler-artifact` JSON message line. Cargo emits one per
/// compilation unit in the graph, including units that were already
/// fresh. The primary is the one whose package identity matches the
/// dylib_crate AND whose target crate-types include `"dylib"`.
#[derive(Debug, Deserialize)]
struct CompilerArtifact {
    #[serde(default)]
    package_id: Option<String>,
    #[serde(default)]
    manifest_path: Option<PathBuf>,
    target: ArtifactTarget,
    filenames: Vec<PathBuf>,
}

#[derive(Debug, Deserialize)]
struct ArtifactTarget {
    name: String,
    #[serde(default)]
    kind: Vec<String>,
    #[serde(default)]
    crate_types: Vec<String>,
}

/// Parse a suite build's `--message-format=json*` stdout into the
/// primary dylib path plus the [`DependencyArtifacts`] record of every
/// other library in the graph and of the native search paths its build
/// scripts reported (`build-script-executed` messages).
///
/// Used by both the default dylib build and the staged suite-workspace
/// build. The primary is the one target-side `compiler-artifact` message
/// whose package name equals `crate_name` exactly and whose crate types
/// include `dylib`. Messages for fresh units are recorded like any other:
/// rustc still needs those libraries. The primary's own files are not
/// recorded: fixtures get the managed copy instead, also when a library
/// that depends on the dylib crate is loaded.
///
/// # Errors
///
/// - [`Outcome::DylibNotFound`] when no target-side message names a
///   `dylib` artifact of package `crate_name`.
/// - [`Outcome::DylibAmbiguous`] when several do: lihaaf cannot tell
///   which one fixtures should link.
pub fn parse_build_output(
    stdout: &str,
    crate_name: &str,
    invocation: String,
    layout: &BuildLayout,
) -> Result<BuildOutput, Error> {
    let roots = layout.roots();
    let mut primaries: Vec<(PathBuf, CompilerArtifact)> = Vec::new();
    let mut dependencies = DependencyArtifacts::default();
    for line in stdout.lines() {
        let Ok(message) = serde_json::from_str::<MessageReason>(line) else {
            continue;
        };
        if message.reason == "build-script-executed" {
            if let Ok(script) = serde_json::from_str::<BuildScriptExecuted>(line) {
                dependencies.record_build_script(script, &roots);
            }
            continue;
        }
        if message.reason != "compiler-artifact" {
            continue;
        }
        let Ok(artifact) = serde_json::from_str::<CompilerArtifact>(line) else {
            continue;
        };
        if artifact_is_package(&artifact, crate_name)
            && artifact_is_dylib(&artifact.target)
            && let Some(path) = artifact
                .filenames
                .iter()
                .find(|path| {
                    path.extension()
                        .and_then(|s| s.to_str())
                        .is_some_and(|ext| dylib_extensions().contains(&ext))
                })
                .cloned()
        {
            // A host-side build of the dylib package (a build script or
            // proc macro depending on it) is not what fixtures link; it
            // is recorded like any other unit.
            let canonical = path.canonicalize().unwrap_or_else(|_| path.clone());
            if roots.side_of(&canonical) == Some(Side::Target) {
                primaries.push((canonical, artifact));
                continue;
            }
        }
        dependencies.record_unit(artifact, &roots);
    }
    if primaries.len() > 1 {
        return Err(Error::Session(Outcome::DylibAmbiguous {
            invocation,
            crate_name: crate_name.to_string(),
            artifacts: primaries.into_iter().map(|(path, _)| path).collect(),
        }));
    }
    let Some((cargo_dylib_path, primary)) = primaries.pop() else {
        return Err(Error::Session(Outcome::DylibNotFound {
            invocation,
            crate_name: crate_name.to_string(),
        }));
    };
    let dylib_lib_name = primary.target.name.replace('-', "_");
    dependencies.primary_names = vec![dylib_lib_name.clone(), crate_name.replace('-', "_")];
    // Fixtures load the dylib crate only as the managed copy. Other builds
    // of its package — a host-side build for a proc macro that depends on
    // it, in a `build_targets = ["tests"]` suite — are never placed or
    // passed: they would compete with the managed copy for its name.
    if let Some(primary_id) = primary.package_id.as_deref() {
        dependencies
            .libraries
            .retain(|library| library.package_id.as_deref() != Some(primary_id));
    }
    Ok(BuildOutput {
        cargo_dylib_path,
        dylib_lib_name,
        dylib_manifest_path: primary.manifest_path,
        dependencies,
    })
}

/// True when `artifact` belongs to the package named exactly
/// `package_name`. Without a package id (synthetic message streams only;
/// Cargo always reports one), the library target name stands in.
fn artifact_is_package(artifact: &CompilerArtifact, package_name: &str) -> bool {
    match artifact.package_id.as_deref() {
        Some(package_id) => {
            package_name_and_version(package_id).is_some_and(|(name, _)| name == package_name)
        }
        None => artifact.target.name == package_name.replace('-', "_"),
    }
}

fn artifact_is_dylib(target: &ArtifactTarget) -> bool {
    if !target.crate_types.is_empty() {
        return target.crate_types.iter().any(|k| k == "dylib");
    }

    target.kind.iter().any(|k| k == "dylib")
}

/// Per-platform dynamic library extensions (no leading dot).
pub fn dylib_extensions() -> &'static [&'static str] {
    if cfg!(target_os = "linux") || cfg!(target_os = "android") {
        &["so"]
    } else if cfg!(target_os = "macos") || cfg!(target_os = "ios") {
        &["dylib"]
    } else if cfg!(target_os = "windows") {
        &["dll"]
    } else {
        // Other Unixes typically use `.so`. Falling through here is
        // honest; an adopter who targets one will surface the failure
        // mode rather than getting a silent wrong guess.
        &["so"]
    }
}

/// Where the lihaaf-managed copy of `cargo_dylib` lives: in the suite's
/// fixture dependency directory `dependency_dir` (see
/// [`fixture_dependency_dir`]), under Cargo's file name. A library that
/// depends on the dylib crate finds this copy there.
pub fn managed_dylib_path(dependency_dir: &Path, cargo_dylib: &Path) -> PathBuf {
    match cargo_dylib.file_name() {
        Some(name) => dependency_dir.join(name),
        // Cargo always reports a file; keep a deterministic name anyway.
        None => dependency_dir.join(format!("libdylib.{}", dylib_extensions()[0])),
    }
}

/// Copy the cargo-emitted dylib to the lihaaf-managed location.
/// the policy: copy is unconditional on every session start; the implementer
/// chooses the file-copy primitive (here: `std::fs::copy`).
pub fn copy_dylib(cargo_dylib: &Path, managed: &Path) -> Result<(), Error> {
    if let Some(parent) = managed.parent() {
        std::fs::create_dir_all(parent).map_err(|e| {
            Error::io(
                e,
                "creating managed dylib parent",
                Some(parent.to_path_buf()),
            )
        })?;
    }
    // Remove any prior file/symlink at the destination to avoid
    // silently overwriting a symlink with a copy or vice versa.
    // The race-free cascade replaces the previous stat-then-act
    // `exists() || symlink_metadata().is_ok()` shape, which had two
    // independent bugs: a TOCTOU window between the check and the
    // removal, and a Windows-side dir-symlink case where
    // DeleteFileW returns PermissionDenied for directories.
    crate::util::remove_path_race_free(managed, "prior managed dylib")?;
    std::fs::copy(cargo_dylib, managed).map_err(|e| {
        Error::io(
            e,
            "copying cargo dylib to managed location",
            Some(managed.to_path_buf()),
        )
    })?;
    Ok(())
}

/// Symlink the cargo-emitted dylib at the lihaaf-managed location.
/// the policy `--use-symlink` opt-in. Unsafe-by-default — the
/// caller asserts no concurrent cargo build will modify `target/`.
pub fn symlink_dylib(cargo_dylib: &Path, managed: &Path) -> Result<(), Error> {
    if let Some(parent) = managed.parent() {
        std::fs::create_dir_all(parent).map_err(|e| {
            Error::io(
                e,
                "creating managed dylib parent",
                Some(parent.to_path_buf()),
            )
        })?;
    }
    // Same race-free cascade as `copy_dylib` — see that function's
    // comment for the rationale.
    crate::util::remove_path_race_free(managed, "prior managed dylib")?;
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(cargo_dylib, managed)
            .map_err(|e| Error::io(e, "symlinking cargo dylib", Some(managed.to_path_buf())))?;
    }
    #[cfg(windows)]
    {
        std::os::windows::fs::symlink_file(cargo_dylib, managed)
            .map_err(|e| Error::io(e, "symlinking cargo dylib", Some(managed.to_path_buf())))?;
    }
    #[cfg(not(any(unix, windows)))]
    {
        // Fall back to a copy on platforms with no symlink primitive.
        // Honest: symlink was attempted and fell through.
        copy_dylib(cargo_dylib, managed)?;
    }
    Ok(())
}

/// Read the mtime of a file as Unix seconds.
pub fn mtime_unix_secs(path: &Path) -> Result<i64, Error> {
    let meta = std::fs::metadata(path)
        .map_err(|e| Error::io(e, "stat file for mtime", Some(path.to_path_buf())))?;
    let mtime = meta
        .modified()
        .map_err(|e| Error::io(e, "reading mtime", Some(path.to_path_buf())))?;
    let dur = mtime
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default();
    Ok(dur.as_secs() as i64)
}

/// Resolve the workspace target directory from the consumer manifest's
/// directory + `target/`. Adopters with a custom `CARGO_TARGET_DIR` get
/// honored — env wins.
pub fn workspace_target_dir(manifest_path: &Path) -> PathBuf {
    if let Ok(env_dir) = std::env::var("CARGO_TARGET_DIR")
        && !env_dir.is_empty()
    {
        return PathBuf::from(env_dir);
    }
    let crate_dir = manifest_path
        .parent()
        .map(|p| p.to_path_buf())
        .unwrap_or_else(|| PathBuf::from("."));
    crate_dir.join("target")
}

/// Per-suite cargo target directory under `<workspace_target>/`.
///
/// The default suite uses `<workspace_target>/lihaaf-build` (kept stable
/// so adopters who never add a named suite see no cache-key change).
/// Named suites
/// use `<workspace_target>/lihaaf-build-<suite>` so each suite's
/// `--features` set lives in its own cargo cache and never thrashes a
/// sibling suite's build artifacts. Suite names are validated by
/// [`crate::config::parse`] to contain only ASCII alphanumerics, hyphens,
/// and underscores, so the substitution is filename-safe on every
/// supported platform.
pub fn build_dir_for_suite(workspace_target: &Path, suite_name: &str) -> PathBuf {
    if suite_name == crate::config::DEFAULT_SUITE_NAME {
        workspace_target.join("lihaaf-build")
    } else {
        workspace_target.join(format!("lihaaf-build-{suite_name}"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// The host triple the synthetic layouts below use.
    const TRIPLE: &str = "x86_64-unknown-linux-gnu";

    /// The managed dylib's file name, reserved in the dependency
    /// directory (the synthetic graphs use a name no unit has).
    fn managed_name() -> &'static std::ffi::OsStr {
        std::ffi::OsStr::new("managed-consumer-dylib")
    }

    impl DependencyArtifacts {
        /// [`DependencyArtifacts::fixture_dependencies`] without
        /// declarations, as for a workspace `cargo metadata` cannot see.
        fn resolve(
            &self,
            dylib_crate: &str,
            suite: &Suite,
            dir: &Path,
            managed_file_name: &std::ffi::OsStr,
        ) -> Result<ResolvedDependencies, Error> {
            self.fixture_dependencies(&FixtureDependencyRequest {
                dylib_crate,
                suite,
                declarations: None,
                host_triple: TRIPLE,
                dir,
                managed_file_name,
            })
        }
    }

    /// One `compiler-artifact` line in Cargo's shape. Cargo also reports
    /// a `profile` object; lihaaf ignores it, so the lines carry one that
    /// would be misleading if it were read (every unit claims the
    /// dylib's profile).
    fn artifact_line(
        package_id: &str,
        name: &str,
        crate_types: &[&str],
        files: &[PathBuf],
    ) -> String {
        json!({
            "reason": "compiler-artifact",
            "package_id": package_id,
            "target": {"kind": crate_types, "crate_types": crate_types, "name": name},
            "profile": {"opt_level": "3", "debuginfo": 0, "debug_assertions": false,
                        "overflow_checks": false, "test": false},
            "features": [],
            "filenames": files,
            "executable": null,
            "fresh": true,
        })
        .to_string()
    }

    /// Create a stub file (and its parent directories); return its path.
    fn touch(path: PathBuf) -> PathBuf {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, b"stub").unwrap();
        path
    }

    /// Set `path`'s modification time `secs` seconds after the epoch.
    fn set_mtime(path: &Path, secs: u64) {
        let file = std::fs::File::options().write(true).open(path).unwrap();
        file.set_modified(std::time::UNIX_EPOCH + std::time::Duration::from_secs(secs))
            .unwrap();
    }

    fn suite(extern_crates: &[&str], dev_deps: &[&str]) -> Suite {
        Suite {
            name: crate::config::DEFAULT_SUITE_NAME.into(),
            extern_crates: extern_crates.iter().map(|s| s.to_string()).collect(),
            fixture_dirs: vec![PathBuf::from("tests/lihaaf/compile_pass")],
            features: vec![],
            edition: "2021".into(),
            dev_deps: dev_deps.iter().map(|s| s.to_string()).collect(),
            build_targets: Default::default(),
            compile_fail_marker: "compile_fail".into(),
            fixture_timeout_secs: 90,
            per_fixture_memory_mb: 1024,
            allow_lints: vec![],
            extra_substitutions: vec![],
            strip_lines: vec![],
            strip_line_prefixes: vec![],
            keep_foreign_span_bodies: false,
            inherited: Default::default(),
        }
    }

    fn config_invalid_message(err: Error) -> String {
        match err {
            Error::Session(Outcome::ConfigInvalid { message }) => message,
            other => panic!("expected CONFIG_INVALID, got {other:?}"),
        }
    }

    /// Where a unit of the probe graph lands, given its side and package.
    type UnitDir<'a> = &'a dyn Fn(Side, &str, &str) -> PathBuf;

    /// Files of the probe graph `consumer` (dylib) → `leaf` (lib) +
    /// `macros` (proc-macro) → `leaf`, which is the shape that makes
    /// Cargo build `leaf` twice: once for the dylib (target side) and once
    /// for the proc macro (host side).
    struct ProbeGraph {
        stream: String,
        target_leaf: PathBuf,
        host_leaf: PathBuf,
        macros: PathBuf,
        primary: PathBuf,
    }

    /// Lay the probe graph out the way a given Cargo release does under
    /// `layout`. The host copy of `leaf` is reported first, is newer, and
    /// its path sorts after the target copy's: no message-order, mtime,
    /// or path rule may pick it.
    fn probe_graph(layout: &BuildLayout, unit_dir: UnitDir<'_>) -> ProbeGraph {
        let ext = dylib_extensions()[0];
        let (target_hash, host_hash) = ("62a5dd789d0d96db", "d045c74b1e14c48f");
        let leaf_files = |side: Side, hash: &str| {
            let dir = unit_dir(side, "leaf", hash);
            vec![
                touch(dir.join(format!("libleaf-{hash}.rlib"))),
                touch(dir.join(format!("libleaf-{hash}.rmeta"))),
            ]
        };
        let host_files = leaf_files(Side::Host, host_hash);
        let target_files = leaf_files(Side::Target, target_hash);
        set_mtime(&target_files[0], 1_000);
        set_mtime(&host_files[0], 2_000);
        let macros = touch(
            unit_dir(Side::Host, "macros", "55e0da91633a19d2")
                .join(format!("libmacros-55e0da91633a19d2.{ext}")),
        );
        let primary = touch(
            layout
                .target_dir
                .join(TRIPLE)
                .join("release")
                .join(format!("libconsumer.{ext}")),
        );
        let leaf_id = "path+file:///work/leaf#0.3.1";
        let stream = [
            artifact_line(leaf_id, "leaf", &["lib"], &host_files),
            artifact_line(leaf_id, "leaf", &["lib"], &target_files),
            artifact_line(
                "path+file:///work/macros#0.2.0",
                "macros",
                &["proc-macro"],
                std::slice::from_ref(&macros),
            ),
            artifact_line(
                "path+file:///work/consumer#0.1.0",
                "consumer",
                &["dylib"],
                std::slice::from_ref(&primary),
            ),
            // Non-artifact messages share the stream and are skipped.
            json!({"reason": "build-finished", "success": true}).to_string(),
        ]
        .join("\n");
        ProbeGraph {
            stream,
            target_leaf: target_files[0].clone(),
            host_leaf: host_files[0].clone(),
            macros,
            primary,
        }
    }

    /// Resolve `extern_crates = ["consumer", "macros"]`,
    /// `dev_deps = ["leaf"]` against `graph` and check the result is
    /// independent of the on-disk layout.
    fn assert_probe_resolution(graph: &ProbeGraph, layout: &BuildLayout) {
        let output = parse_build_output(&graph.stream, "consumer", String::new(), layout).unwrap();
        assert_eq!(
            output.cargo_dylib_path,
            graph.primary.canonicalize().unwrap()
        );
        assert_eq!(output.dylib_lib_name, "consumer");

        let scratch = tempfile::tempdir().unwrap();
        let dir = scratch.path().join("lihaaf/deps");
        let resolved = output
            .dependencies
            .resolve(
                "consumer",
                &suite(&["consumer", "macros"], &["leaf"]),
                &dir,
                managed_name(),
            )
            .unwrap();
        assert!(resolved.warnings.is_empty(), "{:?}", resolved.warnings);
        let name = |path: &Path| path.file_name().unwrap().to_os_string();
        assert_eq!(
            resolved.fixture.externs,
            vec![
                ResolvedExtern {
                    name: "macros".into(),
                    crate_name: "macros".into(),
                    path: dir.join(name(&graph.macros)),
                    selection: None,
                },
                ResolvedExtern {
                    name: "leaf".into(),
                    crate_name: "leaf".into(),
                    path: dir.join(name(&graph.target_leaf)),
                    selection: None,
                },
            ],
            "the target copy of `leaf` must win over the host copy at {}",
            graph.host_leaf.display()
        );
        assert_eq!(
            resolved.fixture.dependency_dir.as_deref(),
            Some(dir.as_path())
        );
        // The directory holds exactly the files a fixture may load: the
        // target copy of `leaf` and the proc macro — not the host copy of
        // `leaf`, and nothing of Cargo's copy of the dylib.
        assert_eq!(
            dir_entries(&dir),
            BTreeSet::from([name(&graph.target_leaf), name(&graph.macros)])
        );
        assert_eq!(
            std::fs::read(dir.join(name(&graph.target_leaf))).unwrap(),
            std::fs::read(&graph.target_leaf).unwrap()
        );
    }

    /// File names in `dir`.
    fn dir_entries(dir: &Path) -> BTreeSet<std::ffi::OsString> {
        std::fs::read_dir(dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect()
    }

    #[test]
    fn per_unit_layout_selects_the_target_copy_by_path() {
        // Cargo 1.100+: every unit gets `<profile>/build/<pkg>/<hash>/out/`
        // below the build directory; target units below `<triple>/`.
        let tmp = tempfile::tempdir().unwrap();
        let layout = BuildLayout::new(&tmp.path().join("lihaaf-build"), TRIPLE);
        let build_dir = layout.build_dir().to_path_buf();
        let unit_dir = move |side: Side, package: &str, hash: &str| {
            let base = match side {
                Side::Target => build_dir.join(TRIPLE),
                Side::Host => build_dir.clone(),
            };
            base.join("release/build")
                .join(package)
                .join(hash)
                .join("out")
        };
        let graph = probe_graph(&layout, &unit_dir);
        assert_probe_resolution(&graph, &layout);
    }

    #[test]
    fn shared_deps_layout_selects_the_target_copy_by_path() {
        // Cargo before 1.100: every unit of one side shares
        // `<profile>/deps/`; with `--target`, the target side's lives
        // below `<triple>/`.
        let tmp = tempfile::tempdir().unwrap();
        let layout = BuildLayout::new(&tmp.path().join("lihaaf-build"), TRIPLE);
        let build_dir = layout.build_dir().to_path_buf();
        let unit_dir = move |side: Side, _: &str, _: &str| match side {
            Side::Target => build_dir.join(TRIPLE).join("release/deps"),
            Side::Host => build_dir.join("release/deps"),
        };
        let graph = probe_graph(&layout, &unit_dir);
        // A leftover from an earlier build (another feature set or
        // toolchain) shares the directory, is newer, and sorts last. It is
        // not in this build's messages, so it must never be chosen.
        let stale = touch(
            layout
                .build_dir()
                .join(TRIPLE)
                .join("release/deps/libleaf-ffffffffffffffff.rlib"),
        );
        set_mtime(&stale, 3_000);
        assert_probe_resolution(&graph, &layout);
    }

    #[test]
    fn units_in_the_target_directory_are_classified_too() {
        // A Cargo release that ignores the build-directory setting keeps
        // every unit in the target directory.
        let tmp = tempfile::tempdir().unwrap();
        let layout = BuildLayout::new(&tmp.path().join("lihaaf-build"), TRIPLE);
        let target_dir = layout.target_dir.clone();
        let unit_dir = move |side: Side, _: &str, _: &str| match side {
            Side::Target => target_dir.join(TRIPLE).join("release/deps"),
            Side::Host => target_dir.join("release/deps"),
        };
        let graph = probe_graph(&layout, &unit_dir);
        assert_probe_resolution(&graph, &layout);
    }

    #[test]
    fn units_outside_the_layout_are_reported_not_used() {
        let tmp = tempfile::tempdir().unwrap();
        let layout = BuildLayout::new(&tmp.path().join("lihaaf-build"), TRIPLE);
        let ext = dylib_extensions()[0];
        let elsewhere = touch(tmp.path().join("elsewhere/libstray-1.rlib"));
        let primary = touch(
            layout
                .target_dir
                .join(TRIPLE)
                .join(format!("release/libconsumer.{ext}")),
        );
        let stream = [
            artifact_line(
                "path+file:///w/stray#0.1.0",
                "stray",
                &["lib"],
                &[elsewhere],
            ),
            artifact_line(
                "path+file:///w/consumer#0.1.0",
                "consumer",
                &["dylib"],
                &[primary],
            ),
        ]
        .join("\n");
        let deps = parse_build_output(&stream, "consumer", String::new(), &layout)
            .unwrap()
            .dependencies;
        assert!(deps.libraries.is_empty());
        let message = config_invalid_message(
            deps.resolve(
                "consumer",
                &suite(&["consumer"], &["stray"]),
                &tmp.path().join("fixture-deps"),
                managed_name(),
            )
            .unwrap_err(),
        );
        assert!(
            message.contains("outside the target and build directories"),
            "{message}"
        );
    }

    /// A crate only a proc macro depends on is compiled for the host only;
    /// the dylib does not link it, so there is no build fixtures can use.
    #[test]
    fn host_only_library_is_config_invalid_with_the_reason() {
        let tmp = tempfile::tempdir().unwrap();
        let layout = BuildLayout::new(&tmp.path().join("lihaaf-build"), TRIPLE);
        let build_dir = layout.build_dir().to_path_buf();
        let unit_dir = move |side: Side, package: &str, _: &str| match side {
            Side::Target => build_dir.join(TRIPLE).join("release/build").join(package),
            Side::Host => build_dir.join("release/build").join(package),
        };
        let ext = dylib_extensions()[0];
        let syn = touch(unit_dir(Side::Host, "syn", "1").join("libsyn-1.rlib"));
        let macros = touch(unit_dir(Side::Host, "macros", "2").join(format!("libmacros-2.{ext}")));
        let primary = touch(
            layout
                .target_dir
                .join(TRIPLE)
                .join(format!("release/libconsumer.{ext}")),
        );
        let stream = [
            artifact_line(
                "registry+https://github.com/rust-lang/crates.io-index#syn@2.0.100",
                "syn",
                &["lib"],
                &[syn],
            ),
            artifact_line(
                "path+file:///w/macros#0.1.0",
                "macros",
                &["proc-macro"],
                std::slice::from_ref(&macros),
            ),
            artifact_line(
                "path+file:///w/consumer#0.1.0",
                "consumer",
                &["dylib"],
                &[primary],
            ),
        ]
        .join("\n");
        let deps = parse_build_output(&stream, "consumer", String::new(), &layout)
            .unwrap()
            .dependencies;

        // The proc macro itself is host-side by definition and resolves.
        let resolved = deps
            .resolve(
                "consumer",
                &suite(&["consumer", "macros"], &[]),
                &tmp.path().join("fixture-deps"),
                managed_name(),
            )
            .unwrap();
        assert_eq!(
            resolved.fixture.externs[0].path,
            tmp.path()
                .join("fixture-deps")
                .join(macros.file_name().unwrap())
        );

        let message = config_invalid_message(
            deps.resolve(
                "consumer",
                &suite(&["consumer"], &["syn"]),
                &tmp.path().join("fixture-deps"),
                managed_name(),
            )
            .unwrap_err(),
        );
        assert!(message.contains("only for the host"), "{message}");
        assert!(message.contains("syn@2.0.100"), "{message}");
        assert!(message.contains("`consumer` does not link it"), "{message}");
    }

    #[test]
    fn only_linkable_rust_libraries_are_recorded() {
        let tmp = tempfile::tempdir().unwrap();
        let layout = BuildLayout::new(&tmp.path().join("lihaaf-build"), TRIPLE);
        let ext = dylib_extensions()[0];
        let unit = |name: &str| layout.build_dir().join(TRIPLE).join("build").join(name);
        let wasm_rlib = touch(unit("wasm").join("libwasm.rlib"));
        let wasm_cdylib = touch(unit("wasm").join(format!("libwasm.{ext}")));
        let rust_dylib = touch(unit("shared").join(format!("libshared.{ext}")));
        let build_script = touch(unit("script").join("build_script_build"));
        let rmeta_only = touch(unit("meta").join("libmeta.rmeta"));
        let primary = touch(
            layout
                .target_dir
                .join(TRIPLE)
                .join(format!("release/libconsumer.{ext}")),
        );
        let stream = [
            artifact_line(
                "path+file:///w/wasm#0.1.0",
                "wasm",
                &["rlib", "cdylib"],
                &[wasm_rlib.clone(), wasm_cdylib],
            ),
            artifact_line(
                "path+file:///w/shared#0.1.0",
                "shared",
                &["dylib"],
                &[rust_dylib],
            ),
            artifact_line(
                "path+file:///w/script#0.1.0",
                "build-script-build",
                &["custom-build"],
                &[build_script],
            ),
            artifact_line("path+file:///w/meta#0.1.0", "meta", &["lib"], &[rmeta_only]),
            artifact_line(
                "path+file:///w/consumer#0.1.0",
                "consumer",
                &["dylib"],
                std::slice::from_ref(&primary),
            ),
        ]
        .join("\n");
        let deps = parse_build_output(&stream, "consumer", String::new(), &layout)
            .unwrap()
            .dependencies;
        let names: Vec<_> = deps
            .libraries
            .iter()
            .map(|l| l.crate_name.as_str())
            .collect();
        assert_eq!(names, ["wasm", "shared"]);
        // The cdylib `.so` is not a Rust library; the rlib is what links.
        assert_eq!(deps.libraries[0].path, wasm_rlib.canonicalize().unwrap());
        let dir = tmp.path().join("deps");
        deps.resolve("consumer", &suite(&["consumer"], &[]), &dir, managed_name())
            .unwrap();
        assert_eq!(
            dir_entries(&dir),
            BTreeSet::from([
                std::ffi::OsString::from("libwasm.rlib"),
                std::ffi::OsString::from(format!("libshared.{ext}")),
            ])
        );
    }

    /// A probe graph with two target-side versions of `rand_core`.
    fn two_versions(tmp: &Path) -> (BuildLayout, DependencyArtifacts, PathBuf, PathBuf) {
        let layout = BuildLayout::new(&tmp.join("lihaaf-build"), TRIPLE);
        let ext = dylib_extensions()[0];
        let dir = layout.build_dir().join(TRIPLE).join("release/deps");
        let old = touch(dir.join("librand_core-a.rlib"));
        let new = touch(dir.join("librand_core-b.rlib"));
        let primary = touch(
            layout
                .target_dir
                .join(TRIPLE)
                .join(format!("release/libconsumer.{ext}")),
        );
        let registry = "registry+https://github.com/rust-lang/crates.io-index";
        let stream = [
            artifact_line(
                &format!("{registry}#rand_core@0.10.1"),
                "rand_core",
                &["lib"],
                std::slice::from_ref(&new),
            ),
            artifact_line(
                &format!("{registry}#rand_core@0.6.4"),
                "rand_core",
                &["lib"],
                std::slice::from_ref(&old),
            ),
            artifact_line(
                "path+file:///w/consumer#0.1.0",
                "consumer",
                &["dylib"],
                &[primary],
            ),
        ]
        .join("\n");
        let deps = parse_build_output(&stream, "consumer", String::new(), &layout)
            .unwrap()
            .dependencies;
        (layout, deps, old, new)
    }

    /// Two versions of one crate on the target side are ambiguous: lihaaf
    /// names them instead of guessing, and a `name@version` entry picks.
    #[test]
    fn several_versions_need_a_version_selector() {
        let tmp = tempfile::tempdir().unwrap();
        let (_, deps, old, new) = two_versions(tmp.path());
        let dir = tmp.path().join("fixture-deps");

        let message = config_invalid_message(
            deps.resolve(
                "consumer",
                &suite(&["consumer"], &["rand_core"]),
                &dir,
                managed_name(),
            )
            .unwrap_err(),
        );
        assert!(
            message.contains(
                "dev_deps entry \"rand_core\" does not resolve: it matches 2 different libraries"
            ),
            "{message}"
        );
        assert!(message.contains("rand_core@0.10.1"), "{message}");
        assert!(message.contains("rand_core@0.6.4"), "{message}");
        assert!(
            message.contains("\"rand_core@0.6\" or \"rand_core@0.10\""),
            "candidates are listed in version order: {message}"
        );
        assert!(
            message.find("rand_core@0.6.4").unwrap() < message.find("rand_core@0.10.1").unwrap(),
            "{message}"
        );
        assert!(
            !dir.exists(),
            "the dependency directory is not touched for a failed resolution"
        );

        // The selector's choice is recorded with the other build's
        // version, for the advice if rustc later sees the builds meet.
        for (entry, expected, version, other) in [
            ("rand_core@0.6", &old, "0.6.4", "0.10.1"),
            ("rand_core@0.6.4", &old, "0.6.4", "0.10.1"),
            ("rand_core@0.10", &new, "0.10.1", "0.6.4"),
            ("rand-core@0.10.1", &new, "0.10.1", "0.6.4"),
        ] {
            let resolved = deps
                .resolve(
                    "consumer",
                    &suite(&["consumer"], &[entry]),
                    &dir,
                    managed_name(),
                )
                .unwrap();
            assert_eq!(
                resolved.fixture.externs,
                vec![ResolvedExtern {
                    name: "rand_core".into(),
                    crate_name: "rand_core".into(),
                    path: dir.join(expected.file_name().unwrap()),
                    selection: Some(VersionSelection::new(
                        entry.into(),
                        version.into(),
                        vec![other.into()],
                    )),
                }],
                "{entry}"
            );
        }
    }

    #[test]
    fn a_version_no_library_has_lists_the_available_ones() {
        let tmp = tempfile::tempdir().unwrap();
        let (_, deps, _, _) = two_versions(tmp.path());
        let message = config_invalid_message(
            deps.resolve(
                "consumer",
                &suite(&["consumer"], &["rand_core@0.7"]),
                &tmp.path().join("fixture-deps"),
                managed_name(),
            )
            .unwrap_err(),
        );
        assert!(message.contains("names version 0.7"), "{message}");
        assert!(message.contains("rand_core@0.6.4"), "{message}");
        assert!(message.contains("rand_core@0.10.1"), "{message}");
    }

    /// Two entries cannot hand fixtures two different libraries under one
    /// crate name.
    #[test]
    fn conflicting_entries_for_one_crate_name_are_rejected() {
        let tmp = tempfile::tempdir().unwrap();
        let (_, deps, _, _) = two_versions(tmp.path());
        let message = config_invalid_message(
            deps.resolve(
                "consumer",
                &suite(&["consumer", "rand_core@0.6"], &["rand_core@0.10"]),
                &tmp.path().join("fixture-deps"),
                managed_name(),
            )
            .unwrap_err(),
        );
        assert!(
            message.contains("keep one entry for `rand_core`"),
            "{message}"
        );
    }

    #[test]
    fn candidates_sort_by_semantic_version() {
        let library = |id: &str| LibraryArtifact {
            crate_name: "x".into(),
            package_id: Some(id.into()),
            manifest_path: None,
            side: Side::Target,
            is_proc_macro: false,
            path: PathBuf::from(format!("/x/{id}")),
            has_rlib: true,
            dynamic: None,
        };
        let (a, b, c, d) = (
            library("r#x@0.10.1"),
            library("r#x@0.6.4"),
            library("r#x@1.0.0"),
            library("r#x@1.0.0-rc.1"),
        );
        let sorted: Vec<&str> = in_version_order(vec![&a, &b, &c, &d])
            .iter()
            .map(|library| library.package().unwrap().1)
            .collect();
        assert_eq!(sorted, ["0.6.4", "0.10.1", "1.0.0-rc.1", "1.0.0"]);
    }

    #[test]
    fn version_examples_use_the_shortest_distinguishing_prefix() {
        let library = |id: &str| LibraryArtifact {
            crate_name: "x".into(),
            package_id: Some(id.into()),
            manifest_path: None,
            side: Side::Target,
            is_proc_macro: false,
            path: PathBuf::from(format!("/x/{id}")),
            has_rlib: true,
            dynamic: None,
        };
        let a = library("r#x@1.2.3");
        let b = library("r#x@1.4.0");
        let c = library("r#x@2.0.0");
        assert_eq!(
            version_examples("x", &[&a, &b, &c]),
            "\"x@1.2\" or \"x@1.4\" or \"x@2\""
        );
        let pre = library("r#x@1.0.0-rc.1");
        let release = library("r#x@1.0.0");
        assert_eq!(
            version_examples("x", &[&pre, &release]),
            "\"x@1.0.0-rc.1\" or \"x@1.0.0\""
        );
    }

    #[test]
    fn missing_dev_dep_fails_loudly_with_fix_guidance() {
        let tmp = tempfile::tempdir().unwrap();
        let layout = BuildLayout::new(&tmp.path().join("lihaaf-build"), TRIPLE);
        let build_dir = layout.build_dir().to_path_buf();
        let unit_dir = move |side: Side, package: &str, hash: &str| match side {
            Side::Target => build_dir.join(TRIPLE).join(package).join(hash),
            Side::Host => build_dir.join(package).join(hash),
        };
        let graph = probe_graph(&layout, &unit_dir);
        let deps = parse_build_output(&graph.stream, "consumer", String::new(), &layout)
            .unwrap()
            .dependencies;
        let dir = tmp.path().join("fixture-deps");
        let err = deps
            .resolve(
                "consumer",
                &suite(&["consumer"], &["leaf", "absent"]),
                &dir,
                managed_name(),
            )
            .unwrap_err();
        let message = config_invalid_message(err);
        assert!(
            message.contains("suite \"default\": dev_deps entry \"absent\""),
            "{message}"
        );
        assert!(
            message.contains("no dependency of `consumer` is named `absent`"),
            "{message}"
        );
        assert!(message.contains("Why this matters:"), "{message}");
        assert!(message.contains("build_targets = [\"tests\"]"), "{message}");
        assert!(
            message.contains("by library name"),
            "every resolution error explains the spellings: {message}"
        );
        assert!(
            !dir.exists(),
            "the dependency directory is not touched for a failed resolution"
        );
    }

    #[test]
    fn missing_extern_crate_says_extern_crates_are_not_collected() {
        let tmp = tempfile::tempdir().unwrap();
        let layout = BuildLayout::new(&tmp.path().join("lihaaf-build"), TRIPLE);
        let build_dir = layout.build_dir().to_path_buf();
        let unit_dir = move |side: Side, package: &str, hash: &str| match side {
            Side::Target => build_dir.join(TRIPLE).join(package).join(hash),
            Side::Host => build_dir.join(package).join(hash),
        };
        let graph = probe_graph(&layout, &unit_dir);
        let deps = parse_build_output(&graph.stream, "consumer", String::new(), &layout)
            .unwrap()
            .dependencies;
        let declarations =
            consumer_declarations(vec![declared("consumer-derive", None, DependencyKind::Dev)]);
        let message = config_invalid_message(
            deps.fixture_dependencies(&FixtureDependencyRequest {
                dylib_crate: "consumer",
                suite: &suite(&["consumer", "consumer-derive"], &[]),
                declarations: Some(&declarations),
                host_triple: TRIPLE,
                dir: &tmp.path().join("fixture-deps"),
                managed_file_name: managed_name(),
            })
            .unwrap_err(),
        );
        assert!(
            message.contains("extern_crates entry \"consumer-derive\""),
            "{message}"
        );
        assert!(
            message.contains("declared in [dev-dependencies] of `consumer`"),
            "{message}"
        );
        assert!(
            message.contains("never collected from dev-dependencies"),
            "{message}"
        );
    }

    #[test]
    fn missing_entry_names_the_library_a_package_actually_provides() {
        let tmp = tempfile::tempdir().unwrap();
        let layout = BuildLayout::new(&tmp.path().join("lihaaf-build"), TRIPLE);
        let ext = dylib_extensions()[0];
        let md5 = touch(
            layout
                .build_dir()
                .join(TRIPLE)
                .join("build/md5/libmd5-1.rlib"),
        );
        let primary = touch(
            layout
                .target_dir
                .join(TRIPLE)
                .join(format!("release/libconsumer.{ext}")),
        );
        let stream = [
            artifact_line(
                "registry+https://github.com/rust-lang/crates.io-index#md-5@0.10.6",
                "md5",
                &["lib"],
                &[md5],
            ),
            artifact_line(
                "path+file:///w/consumer#0.1.0",
                "consumer",
                &["dylib"],
                &[primary],
            ),
        ]
        .join("\n");
        let deps = parse_build_output(&stream, "consumer", String::new(), &layout)
            .unwrap()
            .dependencies;
        let dir = tmp.path().join("fixture-deps");
        // The package name resolves, passed under the library name.
        let resolved = deps
            .resolve(
                "consumer",
                &suite(&["consumer"], &["md-5"]),
                &dir,
                managed_name(),
            )
            .unwrap();
        assert_eq!(resolved.fixture.externs[0].name, "md5");
        // When the entry still fails, the note names the library.
        let message = config_invalid_message(
            deps.resolve(
                "consumer",
                &suite(&["consumer"], &["md-5@1"]),
                &dir,
                managed_name(),
            )
            .unwrap_err(),
        );
        assert!(
            message.contains("package `md-5` provides the library `md5`"),
            "{message}"
        );
    }

    #[test]
    fn dylib_crate_and_duplicate_entries_collapse() {
        let tmp = tempfile::tempdir().unwrap();
        let layout = BuildLayout::new(&tmp.path().join("lihaaf-build"), TRIPLE);
        let build_dir = layout.build_dir().to_path_buf();
        let unit_dir = move |side: Side, package: &str, hash: &str| match side {
            Side::Target => build_dir.join(TRIPLE).join(package).join(hash),
            Side::Host => build_dir.join(package).join(hash),
        };
        let graph = probe_graph(&layout, &unit_dir);
        let deps = parse_build_output(&graph.stream, "consumer", String::new(), &layout)
            .unwrap()
            .dependencies;
        let resolved = deps
            .resolve(
                "consumer",
                // `consumer` is always the managed dylib; `leaf` is
                // requested four times across both keys and spellings.
                &suite(
                    &["consumer", "leaf"],
                    &["consumer", "leaf", "leaf", "leaf@0.3"],
                ),
                &tmp.path().join("fixture-deps"),
                managed_name(),
            )
            .unwrap();
        let names: Vec<_> = resolved
            .fixture
            .externs
            .iter()
            .map(|e| e.name.as_str())
            .collect();
        assert_eq!(names, ["leaf"]);
    }

    #[cfg(unix)]
    #[test]
    fn symlinked_artifacts_are_reported_not_used() {
        use std::os::unix::fs::symlink;

        let tmp = tempfile::tempdir().unwrap();
        let layout = BuildLayout::new(&tmp.path().join("lihaaf-build"), TRIPLE);
        let deps_dir = layout.build_dir().join(TRIPLE).join("release/deps");
        let outside = touch(tmp.path().join("outside/libdemo-abc.rlib"));
        std::fs::create_dir_all(&deps_dir).unwrap();
        let linked = deps_dir.join("libdemo-abc.rlib");
        symlink(&outside, &linked).unwrap();
        let primary = touch(
            layout
                .target_dir
                .join(TRIPLE)
                .join(format!("release/libconsumer.{}", dylib_extensions()[0])),
        );
        let stream = [
            artifact_line("path+file:///w/demo#0.1.0", "demo", &["lib"], &[linked]),
            artifact_line(
                "path+file:///w/consumer#0.1.0",
                "consumer",
                &["dylib"],
                &[primary],
            ),
        ]
        .join("\n");
        let deps = parse_build_output(&stream, "consumer", String::new(), &layout)
            .unwrap()
            .dependencies;
        assert!(deps.libraries.is_empty());

        // Not requested: the run continues with a warning.
        let resolved = deps
            .resolve(
                "consumer",
                &suite(&["consumer"], &[]),
                &tmp.path().join("fixture-deps"),
                managed_name(),
            )
            .unwrap();
        assert_eq!(resolved.warnings.len(), 1);
        assert!(
            resolved.warnings[0].contains("symbolic link"),
            "{:?}",
            resolved.warnings
        );

        // Requested: the error explains why the library is unusable.
        let message = config_invalid_message(
            deps.resolve(
                "consumer",
                &suite(&["consumer"], &["demo"]),
                &tmp.path().join("fixture-deps"),
                managed_name(),
            )
            .unwrap_err(),
        );
        assert!(message.contains("could not use it"), "{message}");
        assert!(message.contains("symbolic link"), "{message}");
    }

    #[test]
    fn package_ids_split_into_name_and_version() {
        let cases = [
            (
                "registry+https://github.com/rust-lang/crates.io-index#serde@1.0.228",
                Some(("serde", "1.0.228")),
            ),
            (
                "path+file:///work/consumer#0.1.0",
                Some(("consumer", "0.1.0")),
            ),
            (
                "path+file:///work/dir#other@0.1.0",
                Some(("other", "0.1.0")),
            ),
            (
                "git+https://github.com/o/repo?branch=main#name@2.0.0-rc.1",
                Some(("name", "2.0.0-rc.1")),
            ),
            (
                "serde 1.0.228 (registry+https://github.com/rust-lang/crates.io-index)",
                Some(("serde", "1.0.228")),
            ),
            (
                "name 2.0.0 (git+https://github.com/o/repo?branch=main#0123abcd)",
                Some(("name", "2.0.0")),
            ),
            ("", None),
        ];
        for (id, expected) in cases {
            assert_eq!(package_name_and_version(id), expected, "{id}");
        }
    }

    /// The source of a package id is what `cargo metadata` reports as a
    /// dependency's `source`, in both id forms; an old-form git id's
    /// revision is not part of it.
    #[test]
    fn package_id_sources_match_metadata_sources() {
        let cases = [
            (
                "registry+https://github.com/rust-lang/crates.io-index#serde@1.0.228",
                "registry+https://github.com/rust-lang/crates.io-index",
            ),
            (
                "git+https://github.com/o/repo?branch=main#name@2.0.0",
                "git+https://github.com/o/repo?branch=main",
            ),
            (
                "name 2.0.0 (git+https://github.com/o/repo?branch=main#0123abcd)",
                "git+https://github.com/o/repo?branch=main",
            ),
            ("path+file:///work/leaf#0.1.0", "path+file:///work/leaf"),
        ];
        for (id, source) in cases {
            assert_eq!(
                parse_package_id(id).map(|id| id.source),
                Some(source),
                "{id}"
            );
        }
    }

    /// The layout the synthetic `/p/lihaaf-build` streams below assume.
    fn synthetic_layout() -> BuildLayout {
        BuildLayout::new(Path::new("/p/lihaaf-build"), TRIPLE)
    }

    /// A target-side path of the synthetic layout.
    fn target_side(file: &str) -> String {
        format!("/p/lihaaf-build/{TRIPLE}/release/{file}")
    }

    fn parse_dylib_path(stdout: &str, crate_name: &str) -> Result<BuildOutput, Error> {
        parse_build_output(stdout, crate_name, String::new(), &synthetic_layout())
    }

    fn dylib_line(package_id: &str, lib_name: &str, crate_types: &[&str], file: &str) -> String {
        json!({
            "reason": "compiler-artifact",
            "package_id": package_id,
            "target": {"name": lib_name, "kind": ["lib"], "crate_types": crate_types},
            "filenames": [file],
        })
        .to_string()
    }

    /// Build scripts' `cargo:rustc-link-search` paths reach fixtures as
    /// Cargo passes them to a crate that links those crates: every
    /// target-side path as an `-L`, deduplicated and sorted by package
    /// (each script's own order kept); host-side ones (proc-macro
    /// dependencies) never as `-L`. Directories inside the build also
    /// join the loader path, from both sides; system directories do not.
    #[test]
    fn build_script_search_paths_reach_fixtures_like_cargo_passes_them() {
        let tmp = tempfile::tempdir().unwrap();
        let target_dir = tmp.path().join("lihaaf-build");
        let layout = BuildLayout::new(&target_dir, TRIPLE);
        let target_out = target_dir.join(format!("build/{TRIPLE}/release/build/z-sys/1/out"));
        let host_out = target_dir.join("build/release/build/m-sys/2/out");
        std::fs::create_dir_all(&target_out).unwrap();
        std::fs::create_dir_all(&host_out).unwrap();
        let dylib = target_dir.join(format!("{TRIPLE}/release/libconsumer.so"));
        let script = |package_id: &str, out_dir: &Path, paths: &[String]| {
            json!({
                "reason": "build-script-executed",
                "package_id": package_id,
                "linked_libs": ["dylib=native"],
                "linked_paths": paths,
                "cfgs": [],
                "env": [],
                "out_dir": out_dir,
            })
            .to_string()
        };
        let target_native = format!("native={}", target_out.display());
        let stdout = [
            script(
                "registry+https://example.org#z-sys@1.0.0",
                &target_out,
                &[target_native.clone(), "/usr/lib/z".to_string()],
            ),
            script(
                "registry+https://example.org#a-sys@1.0.0",
                &target_out,
                &["framework=/opt/a".to_string(), target_native.clone()],
            ),
            script(
                "registry+https://example.org#m-sys@1.0.0",
                &host_out,
                &[format!("native={}", host_out.display())],
            ),
            dylib_line(
                "path+file:///p/consumer#0.1.0",
                "consumer",
                &["dylib"],
                dylib.to_str().unwrap(),
            ),
        ]
        .join("\n");
        let built = parse_build_output(&stdout, "consumer", String::new(), &layout).unwrap();
        let (search_paths, library_dirs) = built.dependencies.native_search();
        assert_eq!(
            search_paths,
            [
                "framework=/opt/a".to_string(),
                target_native.clone(),
                "/usr/lib/z".to_string(),
            ]
        );
        assert_eq!(
            library_dirs,
            [
                target_out.canonicalize().unwrap(),
                host_out.canonicalize().unwrap(),
            ]
        );
    }

    #[test]
    fn primary_is_the_dylib_artifact_of_the_named_package() {
        let ext = dylib_extensions()[0];
        let stream = [
            json!({"reason": "compiler-artifact",
                   "target": {"name": "unrelated", "kind": ["lib"]},
                   "filenames": ["/p/x.rlib"]})
            .to_string(),
            dylib_line(
                "path+file:///p#consumer@0.1.0",
                "consumer",
                &["rlib", "dylib"],
                &target_side(&format!("libconsumer-abc.{ext}")),
            ),
        ]
        .join("\n");
        let output = parse_dylib_path(&stream, "consumer").unwrap();
        assert!(
            output
                .cargo_dylib_path
                .to_string_lossy()
                .ends_with(&format!("libconsumer-abc.{ext}"))
        );
    }

    /// The `--extern` name for the dylib is its library name, which a
    /// `[lib] name` can make differ from the package name.
    #[test]
    fn primary_lib_name_can_differ_from_the_package_name() {
        let ext = dylib_extensions()[0];
        let stream = dylib_line(
            "path+file:///p#consumer@0.1.0",
            "consumer_lib",
            &["rlib", "dylib"],
            &target_side(&format!("libconsumer_lib.{ext}")),
        );
        let output = parse_dylib_path(&stream, "consumer").unwrap();
        assert_eq!(output.dylib_lib_name, "consumer_lib");
    }

    /// The package name in the package id decides, exactly: a package
    /// `other` whose source directory is named `consumer`, or whose
    /// library is named `consumer`, is not the dylib crate.
    #[test]
    fn primary_matching_uses_the_exact_package_name() {
        let ext = dylib_extensions()[0];
        for (package_id, lib_name) in [
            ("path+file:///work/consumer#other@0.1.0", "other"),
            ("path+file:///p#other@0.1.0", "consumer"),
            ("path+file:///p#consumer-x@0.1.0", "consumer_x"),
        ] {
            let stream = dylib_line(
                package_id,
                lib_name,
                &["dylib"],
                &target_side(&format!("lib{lib_name}.{ext}")),
            );
            match parse_dylib_path(&stream, "consumer") {
                Err(Error::Session(Outcome::DylibNotFound { crate_name, .. })) => {
                    assert_eq!(crate_name, "consumer")
                }
                other => panic!("{package_id}: expected DylibNotFound, got {other:?}"),
            }
        }
        // The name-only package id form (name = last path segment).
        let stream = dylib_line(
            "path+file:///workspace/consumer#0.1.0",
            "consumer",
            &["dylib"],
            &target_side(&format!("libconsumer.{ext}")),
        );
        assert!(parse_dylib_path(&stream, "consumer").is_ok());
    }

    #[test]
    fn primary_uses_crate_types_when_cargo_provides_them() {
        let ext = dylib_extensions()[0];
        let stream = format!(
            r#"{{"reason":"compiler-artifact","package_id":"path+file:///p#consumer@0.1.0","target":{{"name":"consumer","kind":["dylib"],"crate_types":["rlib"]}},"filenames":["{}"]}}"#,
            target_side(&format!("libconsumer-not-dylib.{ext}"))
        );
        assert!(matches!(
            parse_dylib_path(&stream, "consumer"),
            Err(Error::Session(Outcome::DylibNotFound { .. }))
        ));
    }

    /// A host-side build of the dylib package is not what fixtures link;
    /// only the target-side one is the primary.
    #[test]
    fn primary_must_be_compiled_for_the_target() {
        let ext = dylib_extensions()[0];
        let host = dylib_line(
            "path+file:///p#consumer@0.1.0",
            "consumer",
            &["dylib"],
            &format!("/p/lihaaf-build/build/release/deps/libconsumer-host.{ext}"),
        );
        assert!(matches!(
            parse_dylib_path(&host, "consumer"),
            Err(Error::Session(Outcome::DylibNotFound { .. }))
        ));
        let stream = [
            host,
            dylib_line(
                "path+file:///p#consumer@0.1.0",
                "consumer",
                &["dylib"],
                &target_side(&format!("libconsumer.{ext}")),
            ),
        ]
        .join("\n");
        let output = parse_dylib_path(&stream, "consumer").unwrap();
        assert!(
            output
                .cargo_dylib_path
                .starts_with(format!("/p/lihaaf-build/{TRIPLE}"))
        );
    }

    #[test]
    fn several_target_side_primaries_are_ambiguous() {
        let ext = dylib_extensions()[0];
        let stream = [
            dylib_line(
                "path+file:///p#consumer@0.1.0",
                "consumer",
                &["dylib"],
                &target_side(&format!("libconsumer-a.{ext}")),
            ),
            dylib_line(
                "path+file:///q#consumer@0.2.0",
                "consumer",
                &["dylib"],
                &target_side(&format!("libconsumer-b.{ext}")),
            ),
        ]
        .join("\n");
        match parse_dylib_path(&stream, "consumer") {
            Err(Error::Session(outcome @ Outcome::DylibAmbiguous { .. })) => {
                assert_eq!(outcome.exit_code(), crate::exit::ExitCode::DylibNotFound);
                let rendered = outcome.to_string();
                assert!(rendered.contains("2 `dylib` artifacts"), "{rendered}");
                assert!(rendered.contains("libconsumer-a"), "{rendered}");
                assert!(rendered.contains("libconsumer-b"), "{rendered}");
            }
            other => panic!("expected DylibAmbiguous, got {other:?}"),
        }
    }

    #[test]
    fn layout_classifies_target_host_and_outside_paths() {
        let roots = synthetic_layout().roots();
        let cases = [
            (
                format!("/p/lihaaf-build/{TRIPLE}/release/libx.so"),
                Some(Side::Target),
            ),
            (
                format!("/p/lihaaf-build/build/{TRIPLE}/release/build/x/1/out/libx.rlib"),
                Some(Side::Target),
            ),
            (
                "/p/lihaaf-build/build/release/build/x/1/out/libx.rlib".to_string(),
                Some(Side::Host),
            ),
            (
                "/p/lihaaf-build/release/deps/libx.rlib".to_string(),
                Some(Side::Host),
            ),
            ("/p/elsewhere/libx.rlib".to_string(), None),
            // A path merely starting with the same characters is outside.
            ("/p/lihaaf-build-other/libx.rlib".to_string(), None),
        ];
        for (path, expected) in cases {
            assert_eq!(roots.side_of(Path::new(&path)), expected, "{path}");
        }
    }

    #[test]
    fn managed_dylib_lives_in_the_dependency_directory_under_cargos_name() {
        let dir = fixture_dependency_dir(Path::new("/p/target"), "spatial");
        assert_eq!(dir, PathBuf::from("/p/target/lihaaf/deps-spatial"));
        assert_eq!(
            managed_dylib_path(&dir, Path::new("/p/b/x86_64/release/libconsumer.so")),
            PathBuf::from("/p/target/lihaaf/deps-spatial/libconsumer.so")
        );
        assert_eq!(
            fixture_dependency_dir(Path::new("/p/target"), crate::config::DEFAULT_SUITE_NAME),
            PathBuf::from("/p/target/lihaaf/deps")
        );
    }

    #[test]
    fn build_dir_for_default_suite_uses_default_name() {
        let p = build_dir_for_suite(Path::new("/p/target"), crate::config::DEFAULT_SUITE_NAME);
        // Single-suite adopters hash against the unsuffixed cargo target
        // dir for cache-key stability.
        assert_eq!(p, PathBuf::from("/p/target/lihaaf-build"));
    }

    #[test]
    fn build_dir_for_named_suite_includes_name() {
        let p = build_dir_for_suite(Path::new("/p/target"), "spatial");
        assert_eq!(p, PathBuf::from("/p/target/lihaaf-build-spatial"));
    }

    #[test]
    fn build_layout_pins_the_build_directory_inside_the_target_directory() {
        let layout = BuildLayout::new(Path::new("/p/target/lihaaf-build"), TRIPLE);
        assert_eq!(
            layout.build_dir(),
            Path::new("/p/target/lihaaf-build/build")
        );
        assert_eq!(layout.triple(), TRIPLE);
        let mut cmd = Command::new("cargo");
        let (env_fragment, target_fragment) = apply_layout(&mut cmd, &layout);
        let args: Vec<_> = cmd
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        assert_eq!(args, ["--target", TRIPLE]);
        let build_dir = cmd
            .get_envs()
            .find_map(|(k, v)| (k == "CARGO_BUILD_BUILD_DIR").then_some(v))
            .flatten()
            .expect("CARGO_BUILD_BUILD_DIR is set");
        assert_eq!(Path::new(build_dir), layout.build_dir());
        assert!(
            env_fragment.starts_with("CARGO_BUILD_BUILD_DIR="),
            "{env_fragment}"
        );
        assert_eq!(target_fragment, format!("--target {TRIPLE}"));
    }

    /// A small graph for the dependency-directory tests: a target-side
    /// rlib, a host-side rlib, a proc macro, a host-side Rust dylib the
    /// proc macro loads, and a package with both `rlib` and `dylib` crate
    /// types built for both sides (each side's dylib uses one file name).
    fn mixed_graph(tmp: &Path) -> (DependencyArtifacts, PathBuf, BuildLayout) {
        let layout = BuildLayout::new(&tmp.join("lihaaf-build"), TRIPLE);
        let ext = dylib_extensions()[0];
        let target = layout.build_dir().join(TRIPLE).join("release/deps");
        let host = layout.build_dir().join("release/deps");
        let leaf = touch(target.join("libleaf-1.rlib"));
        let host_leaf = touch(host.join("libleaf-2.rlib"));
        let macros = touch(host.join(format!("libmacros-3.{ext}")));
        let helper = touch(host.join(format!("libhelper-4.{ext}")));
        let common = |dir: &Path, hash: &str| {
            vec![
                touch(dir.join(format!("libcommon-{hash}.rlib"))),
                touch(dir.join("../uplifted").join(format!("libcommon.{ext}"))),
            ]
        };
        let target_common = common(&target, "5");
        let host_common = common(&host, "6");
        let primary = touch(
            layout
                .target_dir
                .join(TRIPLE)
                .join(format!("release/libconsumer.{ext}")),
        );
        let stream = [
            artifact_line("path+file:///w/leaf#0.1.0", "leaf", &["lib"], &[host_leaf]),
            artifact_line("path+file:///w/leaf#0.1.0", "leaf", &["lib"], &[leaf]),
            artifact_line(
                "path+file:///w/helper#0.1.0",
                "helper",
                &["dylib"],
                &[helper],
            ),
            artifact_line(
                "path+file:///w/common#0.1.0",
                "common",
                &["rlib", "dylib"],
                &host_common,
            ),
            artifact_line(
                "path+file:///w/common#0.1.0",
                "common",
                &["rlib", "dylib"],
                &target_common,
            ),
            artifact_line(
                "path+file:///w/macros#0.1.0",
                "macros",
                &["proc-macro"],
                &[macros],
            ),
            artifact_line(
                "path+file:///w/consumer#0.1.0",
                "consumer",
                &["dylib"],
                std::slice::from_ref(&primary),
            ),
        ]
        .join("\n");
        let deps = parse_build_output(&stream, "consumer", String::new(), &layout)
            .unwrap()
            .dependencies;
        (deps, primary, layout)
    }

    #[test]
    fn dependency_directory_holds_what_fixtures_and_proc_macros_load() {
        let tmp = tempfile::tempdir().unwrap();
        let (deps, _, _) = mixed_graph(tmp.path());
        let ext = dylib_extensions()[0];
        let dir = tmp.path().join("lihaaf/deps");
        // A leftover from an earlier session must not survive.
        touch(dir.join("libstale-0.rlib"));
        let resolved = deps
            .resolve(
                "consumer",
                &suite(&["consumer", "macros"], &["leaf"]),
                &dir,
                managed_name(),
            )
            .unwrap();
        assert_eq!(
            dir_entries(&dir),
            BTreeSet::from([
                std::ffi::OsString::from("libleaf-1.rlib"),
                std::ffi::OsString::from(format!("libmacros-3.{ext}")),
                std::ffi::OsString::from(format!("libhelper-4.{ext}")),
                std::ffi::OsString::from("libcommon-5.rlib"),
                std::ffi::OsString::from(format!("libcommon.{ext}")),
            ]),
            "host-side units with an rlib and the stale file are absent"
        );
        // The one `libcommon` dynamic library is the target side's: proc
        // macros link the host side's rlib statically.
        assert_eq!(
            std::fs::read(dir.join(format!("libcommon.{ext}"))).unwrap(),
            std::fs::read(
                tmp.path()
                    .join("lihaaf-build/build")
                    .join(TRIPLE)
                    .join(format!("release/uplifted/libcommon.{ext}"))
            )
            .unwrap()
        );
        for resolved_extern in &resolved.fixture.externs {
            assert!(
                resolved_extern.path.starts_with(&dir),
                "{resolved_extern:?}"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn dependency_directory_entries_are_hard_links() {
        use std::os::unix::fs::MetadataExt;

        let tmp = tempfile::tempdir().unwrap();
        let (deps, _, layout) = mixed_graph(tmp.path());
        let dir = tmp.path().join("lihaaf/deps");
        let resolved = deps
            .resolve(
                "consumer",
                &suite(&["consumer"], &["leaf"]),
                &dir,
                managed_name(),
            )
            .unwrap();
        assert!(resolved.warnings.is_empty(), "{:?}", resolved.warnings);
        let source = layout
            .build_dir()
            .join(TRIPLE)
            .join("release/deps/libleaf-1.rlib");
        assert_eq!(
            std::fs::metadata(dir.join("libleaf-1.rlib")).unwrap().ino(),
            std::fs::metadata(source).unwrap().ino()
        );
    }

    #[test]
    fn a_library_named_like_the_managed_dylib_is_rejected() {
        let tmp = tempfile::tempdir().unwrap();
        let (deps, _, _) = mixed_graph(tmp.path());
        let message = config_invalid_message(
            deps.resolve(
                "consumer",
                &suite(&["consumer"], &[]),
                &tmp.path().join("deps"),
                std::ffi::OsStr::new("libleaf-1.rlib"),
            )
            .unwrap_err(),
        );
        assert!(message.contains("leaf@0.1.0"), "{message}");
        assert!(message.contains("libleaf-1.rlib"), "{message}");
        assert!(
            message.contains("the managed copy of the `consumer` dylib"),
            "{message}"
        );
        assert!(message.contains("`[lib] name`"), "{message}");
    }

    #[test]
    fn two_libraries_with_one_file_name_are_rejected() {
        let tmp = tempfile::tempdir().unwrap();
        let layout = BuildLayout::new(&tmp.path().join("lihaaf-build"), TRIPLE);
        let ext = dylib_extensions()[0];
        let a = touch(layout.build_dir().join(TRIPLE).join("a/libsame.rlib"));
        let b = touch(layout.build_dir().join(TRIPLE).join("b/libsame.rlib"));
        let primary_file = touch(
            layout
                .target_dir
                .join(TRIPLE)
                .join(format!("release/libconsumer.{ext}")),
        );
        let stream = [
            artifact_line("path+file:///w/a#same@0.1.0", "same", &["lib"], &[a]),
            artifact_line("path+file:///w/b#same@0.2.0", "same", &["lib"], &[b]),
            artifact_line(
                "path+file:///w/consumer#0.1.0",
                "consumer",
                &["dylib"],
                &[primary_file],
            ),
        ]
        .join("\n");
        let deps = parse_build_output(&stream, "consumer", String::new(), &layout)
            .unwrap()
            .dependencies;
        let message = config_invalid_message(
            deps.resolve(
                "consumer",
                &suite(&["consumer"], &[]),
                &tmp.path().join("deps"),
                managed_name(),
            )
            .unwrap_err(),
        );
        assert!(message.contains("libsame.rlib"), "{message}");
        assert!(message.contains("same@0.1.0"), "{message}");
        assert!(message.contains("same@0.2.0"), "{message}");
        assert!(message.contains("a different package"), "{message}");
        assert!(message.contains("distinct names"), "{message}");
    }

    /// One package built for both sides as a Rust dylib without an rlib:
    /// the host build is needed at load time by a proc macro and the
    /// target build by fixtures, under one file name. The message names
    /// both builds and the crate-type fix, not a rename.
    #[test]
    fn one_package_built_twice_under_one_file_name_asks_for_an_rlib() {
        let tmp = tempfile::tempdir().unwrap();
        let layout = BuildLayout::new(&tmp.path().join("lihaaf-build"), TRIPLE);
        let ext = dylib_extensions()[0];
        let target = touch(
            layout
                .target_dir
                .join(TRIPLE)
                .join(format!("release/libshared.{ext}")),
        );
        let host = touch(layout.target_dir.join(format!("release/libshared.{ext}")));
        let primary = touch(
            layout
                .target_dir
                .join(TRIPLE)
                .join(format!("release/libconsumer.{ext}")),
        );
        let stream = [
            artifact_line("path+file:///w/shared#0.1.0", "shared", &["dylib"], &[host]),
            artifact_line(
                "path+file:///w/shared#0.1.0",
                "shared",
                &["dylib"],
                &[target],
            ),
            artifact_line(
                "path+file:///w/consumer#0.1.0",
                "consumer",
                &["dylib"],
                &[primary],
            ),
        ]
        .join("\n");
        let deps = parse_build_output(&stream, "consumer", String::new(), &layout)
            .unwrap()
            .dependencies;
        let message = config_invalid_message(
            deps.resolve(
                "consumer",
                &suite(&["consumer"], &[]),
                &tmp.path().join("deps"),
                managed_name(),
            )
            .unwrap_err(),
        );
        assert!(
            message.contains("another build of the same package"),
            "{message}"
        );
        assert!(
            message.contains("crate-type = [\"rlib\", \"dylib\"]"),
            "{message}"
        );
        assert!(!message.contains("distinct names"), "{message}");
    }

    /// Builds of the dylib's own package other than the primary — a
    /// host-side build for a proc macro that depends on the dylib crate —
    /// are neither placed nor resolvable: fixtures load only the managed
    /// copy, whose file name such a build would otherwise take.
    #[test]
    fn other_builds_of_the_dylib_package_never_reach_fixtures() {
        let tmp = tempfile::tempdir().unwrap();
        let layout = BuildLayout::new(&tmp.path().join("lihaaf-build"), TRIPLE);
        let ext = dylib_extensions()[0];
        let host_dir = layout.build_dir().join("release/deps");
        let host_consumer = [
            touch(host_dir.join("libconsumer-1.rlib")),
            touch(layout.target_dir.join(format!("release/libconsumer.{ext}"))),
        ];
        let helper = touch(host_dir.join(format!("libhelper_macros-2.{ext}")));
        let primary = touch(
            layout
                .target_dir
                .join(TRIPLE)
                .join(format!("release/libconsumer.{ext}")),
        );
        let consumer_id = "path+file:///w/consumer#0.1.0";
        let stream = [
            artifact_line(consumer_id, "consumer", &["rlib", "dylib"], &host_consumer),
            artifact_line(
                "path+file:///w/helper-macros#0.1.0",
                "helper_macros",
                &["proc-macro"],
                &[helper],
            ),
            artifact_line(
                consumer_id,
                "consumer",
                &["rlib", "dylib"],
                std::slice::from_ref(&primary),
            ),
        ]
        .join("\n");
        let deps = parse_build_output(&stream, "consumer", String::new(), &layout)
            .unwrap()
            .dependencies;
        let names: Vec<_> = deps
            .libraries
            .iter()
            .map(|l| l.crate_name.as_str())
            .collect();
        assert_eq!(names, ["helper_macros"]);
        let dir = tmp.path().join("deps");
        // The managed copy's real name: the clash a placed host build
        // would cause.
        let managed = std::ffi::OsString::from(format!("libconsumer.{ext}"));
        deps.resolve(
            "consumer",
            &suite(&["consumer"], &["helper-macros"]),
            &dir,
            &managed,
        )
        .unwrap();
        assert_eq!(
            dir_entries(&dir),
            BTreeSet::from([std::ffi::OsString::from(format!(
                "libhelper_macros-2.{ext}"
            ))])
        );
    }

    #[test]
    fn excluded_packages_are_dropped_from_the_graph() {
        let tmp = tempfile::tempdir().unwrap();
        let (mut deps, _, _) = mixed_graph(tmp.path());
        deps.exclude_package("common");
        assert!(
            deps.libraries
                .iter()
                .all(|library| library.package_name() != Some("common")),
            "{:?}",
            deps.libraries
        );
        assert!(
            deps.libraries
                .iter()
                .any(|library| library.package_name() == Some("leaf"))
        );
    }

    fn os_error(code: i32) -> std::io::Error {
        std::io::Error::from_raw_os_error(code)
    }

    /// Hard links are the normal case; a taken name is never overwritten.
    #[test]
    fn link_or_copy_links_and_never_overwrites_a_taken_name() {
        let tmp = tempfile::tempdir().unwrap();
        let source = tmp.path().join("src/liba.rlib");
        std::fs::create_dir_all(source.parent().unwrap()).unwrap();
        std::fs::write(&source, b"new bytes").unwrap();

        let fresh = tmp.path().join("dst/libb.rlib");
        std::fs::create_dir_all(fresh.parent().unwrap()).unwrap();
        assert!(matches!(
            link_or_copy(&source, &fresh, |from, to| std::fs::hard_link(from, to)),
            Ok(Placement::Linked)
        ));
        assert_eq!(std::fs::read(&fresh).unwrap(), b"new bytes");

        let taken = tmp.path().join("dst/liba.rlib");
        std::fs::write(&taken, b"old bytes").unwrap();
        assert!(matches!(
            link_or_copy(&source, &taken, |from, to| std::fs::hard_link(from, to)),
            Err(PlaceError::Taken)
        ));
        assert_eq!(std::fs::read(&taken).unwrap(), b"old bytes");
    }

    /// A filesystem that cannot hard-link (simulated: another device)
    /// gets a copy with the source's permissions, and the link error is
    /// kept for the warning.
    #[cfg(unix)]
    #[test]
    fn link_or_copy_copies_when_the_filesystem_cannot_link() {
        use std::os::unix::fs::PermissionsExt;

        let tmp = tempfile::tempdir().unwrap();
        let source = tmp.path().join("liba.so");
        std::fs::write(&source, b"library bytes").unwrap();
        std::fs::set_permissions(&source, std::fs::Permissions::from_mode(0o755)).unwrap();
        for (code, kind) in [
            (libc::EXDEV, std::io::ErrorKind::CrossesDevices),
            (libc::EPERM, std::io::ErrorKind::PermissionDenied),
            (libc::EMLINK, std::io::ErrorKind::TooManyLinks),
        ] {
            let destination = tmp.path().join(format!("copy-{code}.so"));
            match link_or_copy(&source, &destination, |_, _| Err(os_error(code))) {
                Ok(Placement::Copied { link_error }) => assert_eq!(link_error.kind(), kind),
                other => panic!("{code}: expected a copy, got {other:?}"),
            }
            assert_eq!(std::fs::read(&destination).unwrap(), b"library bytes");
            assert_eq!(
                std::fs::metadata(&destination)
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o777,
                0o755
            );
        }
    }

    /// A link failure a copy cannot fix (here: missing permission) is an
    /// error, and nothing is created.
    #[cfg(unix)]
    #[test]
    fn link_or_copy_reports_other_link_failures() {
        let tmp = tempfile::tempdir().unwrap();
        let source = touch(tmp.path().join("liba.rlib"));
        let destination = tmp.path().join("dst.rlib");
        match link_or_copy(&source, &destination, |_, _| Err(os_error(libc::EACCES))) {
            Err(PlaceError::Io(Error::Io { context, .. })) => {
                assert!(context.contains("hard-linking"), "{context}")
            }
            other => panic!("expected an I/O error, got {other:?}"),
        }
        assert!(!destination.exists());
    }

    fn declared(package: &str, rename: Option<&str>, kind: DependencyKind) -> DeclaredDependency {
        DeclaredDependency {
            package: package.into(),
            rename: rename.map(str::to_string),
            kind,
            target: None,
            optional: false,
            req: crate::declarations::Requirement::Any,
            source: None,
            path: None,
        }
    }

    /// Declarations of a `consumer` package that is both the dylib and
    /// the package holding the configuration.
    fn consumer_declarations(dependencies: Vec<DeclaredDependency>) -> Declarations {
        Declarations {
            dylib: Some(PackageDeclarations {
                name: "consumer".into(),
                features: std::collections::BTreeMap::from([(
                    "with-extra".to_string(),
                    vec!["dep:extra".to_string()],
                )]),
                dependencies,
            }),
            metadata: None,
            staged: None,
        }
    }

    /// A graph holding the target-side library `realpkg` and the dylib.
    fn realpkg_graph(tmp: &Path) -> DependencyArtifacts {
        let layout = BuildLayout::new(&tmp.join("lihaaf-build"), TRIPLE);
        let ext = dylib_extensions()[0];
        let realpkg = touch(
            layout
                .build_dir()
                .join(TRIPLE)
                .join("release/deps/librealpkg-1.rlib"),
        );
        let primary = touch(
            layout
                .target_dir
                .join(TRIPLE)
                .join(format!("release/libconsumer.{ext}")),
        );
        let stream = [
            artifact_line(
                "path+file:///w/realpkg#0.1.0",
                "realpkg",
                &["lib"],
                &[realpkg],
            ),
            artifact_line(
                "path+file:///w/consumer#0.1.0",
                "consumer",
                &["dylib"],
                &[primary],
            ),
        ]
        .join("\n");
        parse_build_output(&stream, "consumer", String::new(), &layout)
            .unwrap()
            .dependencies
    }

    fn resolve_with(
        deps: &DependencyArtifacts,
        suite: &Suite,
        declarations: &Declarations,
        dir: &Path,
    ) -> Result<ResolvedDependencies, Error> {
        deps.fixture_dependencies(&FixtureDependencyRequest {
            dylib_crate: "consumer",
            suite,
            declarations: Some(declarations),
            host_triple: TRIPLE,
            dir,
            managed_file_name: managed_name(),
        })
    }

    /// A renamed dependency is passed under its key, as Cargo passes it to
    /// the crate that declares it, whether the entry names the key or the
    /// package.
    #[test]
    fn renamed_dependency_keys_resolve_under_the_key() {
        let tmp = tempfile::tempdir().unwrap();
        let deps = realpkg_graph(tmp.path());
        let declarations = consumer_declarations(vec![declared(
            "realpkg",
            Some("alias"),
            DependencyKind::Normal,
        )]);
        let dir = tmp.path().join("fixture-deps");
        // The package name of a renamed dependency names the same
        // declaration, so fixtures receive it under the key too.
        for (entry, name) in [
            ("alias", "alias"),
            ("alias@0.1", "alias"),
            ("realpkg", "alias"),
        ] {
            let resolved =
                resolve_with(&deps, &suite(&["consumer"], &[entry]), &declarations, &dir).unwrap();
            assert_eq!(
                resolved.fixture.externs,
                vec![ResolvedExtern {
                    name: name.into(),
                    crate_name: "realpkg".into(),
                    path: dir.join("librealpkg-1.rlib"),
                    selection: None,
                }],
                "{entry}"
            );
        }
    }

    /// A declared key is authoritative: when its package was not built,
    /// the entry fails with the reason instead of matching some other
    /// library that happens to carry the name.
    #[test]
    fn a_declared_key_that_was_not_built_does_not_fall_back_to_a_library_name() {
        let tmp = tempfile::tempdir().unwrap();
        let deps = realpkg_graph(tmp.path());
        let mut optional = declared("extra-impl", Some("realpkg"), DependencyKind::Normal);
        optional.optional = true;
        let declarations = consumer_declarations(vec![optional]);
        let message = config_invalid_message(
            resolve_with(
                &deps,
                &suite(&["consumer"], &["realpkg"]),
                &declarations,
                &tmp.path().join("fixture-deps"),
            )
            .unwrap_err(),
        );
        assert!(
            message.contains("`realpkg` is an optional dependency"),
            "{message}"
        );
    }

    /// An optional dependency the suite's features leave off; the suite
    /// inherited the entry, which the message names with the fix.
    #[test]
    fn inherited_entry_for_an_optional_dependency_names_the_feature_and_the_inheritance() {
        let tmp = tempfile::tempdir().unwrap();
        let deps = realpkg_graph(tmp.path());
        let mut extra = declared("extra", None, DependencyKind::Normal);
        extra.optional = true;
        let declarations = consumer_declarations(vec![extra]);
        let mut lean = suite(&["consumer"], &["extra"]);
        lean.name = "lean".into();
        lean.inherited.dev_deps = true;
        let message = config_invalid_message(
            resolve_with(
                &deps,
                &lean,
                &declarations,
                &tmp.path().join("fixture-deps"),
            )
            .unwrap_err(),
        );
        assert!(
            message.contains("suite \"lean\": dev_deps entry \"extra\" does not resolve"),
            "{message}"
        );
        assert!(
            message.contains("`extra` is an optional dependency of `consumer`"),
            "{message}"
        );
        assert!(message.contains("builds with features []"), "{message}");
        assert!(message.contains("feature `with-extra`"), "{message}");
        assert!(
            message.contains("inherits the top-level [package.metadata.lihaaf] list"),
            "{message}"
        );
        assert!(message.contains("dev_deps = []"), "{message}");
        assert!(message.contains("Features are not inherited"), "{message}");
    }

    #[test]
    fn platform_specific_dependency_names_the_platform_and_host() {
        let tmp = tempfile::tempdir().unwrap();
        let deps = realpkg_graph(tmp.path());
        let mut windows = declared("winapi", None, DependencyKind::Normal);
        windows.target = Some("cfg(windows)".into());
        let declarations = consumer_declarations(vec![windows]);
        let message = config_invalid_message(
            resolve_with(
                &deps,
                &suite(&["consumer"], &["winapi"]),
                &declarations,
                &tmp.path().join("fixture-deps"),
            )
            .unwrap_err(),
        );
        assert!(
            message.contains("declared in [target.'cfg(windows)'.dependencies] of `consumer`"),
            "{message}"
        );
        assert!(
            message.contains(&format!("this host ({TRIPLE})")),
            "{message}"
        );
        assert!(
            !message.contains("Note: suite"),
            "the default suite inherits nothing: {message}"
        );
    }

    #[test]
    fn dev_and_build_dependencies_explain_why_they_are_not_built() {
        let tmp = tempfile::tempdir().unwrap();
        let deps = realpkg_graph(tmp.path());
        let declarations = consumer_declarations(vec![
            declared("helper", None, DependencyKind::Dev),
            declared("cc", None, DependencyKind::Build),
        ]);
        let dir = tmp.path().join("fixture-deps");
        let dev = config_invalid_message(
            resolve_with(
                &deps,
                &suite(&["consumer"], &["helper"]),
                &declarations,
                &dir,
            )
            .unwrap_err(),
        );
        assert!(
            dev.contains("declared in [dev-dependencies] of `consumer`"),
            "{dev}"
        );
        assert!(
            dev.contains("set build_targets = [\"tests\"] on suite \"default\""),
            "{dev}"
        );
        let build = config_invalid_message(
            resolve_with(&deps, &suite(&["consumer"], &["cc"]), &declarations, &dir).unwrap_err(),
        );
        assert!(
            build.contains("Build-script dependencies are compiled for the host"),
            "{build}"
        );
    }

    /// The configuration lives in a package other than the dylib: a
    /// `[dependencies]` entry of the configuration's package is not part
    /// of the suite build.
    #[test]
    fn dependency_of_the_configuration_package_is_not_built_for_fixtures() {
        let tmp = tempfile::tempdir().unwrap();
        let deps = realpkg_graph(tmp.path());
        let declarations = Declarations {
            dylib: Some(PackageDeclarations {
                name: "consumer".into(),
                features: std::collections::BTreeMap::new(),
                dependencies: vec![],
            }),
            metadata: Some(PackageDeclarations {
                name: "consumer-macros".into(),
                features: std::collections::BTreeMap::new(),
                dependencies: vec![declared("syn", None, DependencyKind::Normal)],
            }),
            staged: None,
        };
        let message = config_invalid_message(
            resolve_with(
                &deps,
                &suite(&["consumer"], &["syn"]),
                &declarations,
                &tmp.path().join("fixture-deps"),
            )
            .unwrap_err(),
        );
        assert!(
            message.contains("declared in [dependencies] of `consumer-macros`"),
            "{message}"
        );
        assert!(
            message.contains("[dev-dependencies] of `consumer-macros`"),
            "the fix points at the configuration's package: {message}"
        );
    }

    /// One unit of a [`synthetic_graph`].
    struct UnitSpec<'a> {
        /// Package id, as Cargo reports it.
        id: &'a str,
        /// Library name.
        name: &'a str,
        /// The directory of the package's `Cargo.toml`.
        dir: &'a str,
    }

    /// The target-side libraries `units` (one rlib each, named after its
    /// index) and the dylib `consumer`, parsed like a suite build's
    /// messages.
    fn synthetic_graph(tmp: &Path, units: &[UnitSpec<'_>]) -> DependencyArtifacts {
        let layout = BuildLayout::new(&tmp.join("lihaaf-build"), TRIPLE);
        let deps_dir = layout.build_dir().join(TRIPLE).join("release/deps");
        let mut stream: Vec<String> = units
            .iter()
            .enumerate()
            .map(|(index, unit)| {
                let file = touch(deps_dir.join(format!("lib{}-{index}.rlib", unit.name)));
                json!({
                    "reason": "compiler-artifact",
                    "package_id": unit.id,
                    "manifest_path": format!("{}/Cargo.toml", unit.dir),
                    "target": {"kind": ["lib"], "crate_types": ["lib"], "name": unit.name},
                    "filenames": [file],
                })
                .to_string()
            })
            .collect();
        let primary = touch(
            layout
                .target_dir
                .join(TRIPLE)
                .join(format!("release/libconsumer.{}", dylib_extensions()[0])),
        );
        stream.push(artifact_line(
            "path+file:///w/consumer#0.1.0",
            "consumer",
            &["dylib"],
            &[primary],
        ));
        parse_build_output(&stream.join("\n"), "consumer", String::new(), &layout)
            .unwrap()
            .dependencies
    }

    const CRATES_IO: &str = "registry+https://github.com/rust-lang/crates.io-index";

    fn registry_dep(package: &str, req: &str) -> DeclaredDependency {
        let mut dep = declared(package, None, DependencyKind::Normal);
        dep.source = Some(CRATES_IO.into());
        dep.req = crate::declarations::Requirement::parse(req);
        dep
    }

    fn path_dep(package: &str, rename: Option<&str>, dir: &str) -> DeclaredDependency {
        let mut dep = declared(package, rename, DependencyKind::Normal);
        dep.path = Some(PathBuf::from(dir));
        dep
    }

    /// The file name an extern resolved to.
    fn extern_file(resolved: &ResolvedDependencies, index: usize) -> String {
        resolved.fixture.externs[index]
            .path
            .file_name()
            .unwrap()
            .to_string_lossy()
            .into_owned()
    }

    fn rand_core_graph(tmp: &Path) -> DependencyArtifacts {
        synthetic_graph(
            tmp,
            &[
                UnitSpec {
                    id: &format!("{CRATES_IO}#rand_core@0.6.4"),
                    name: "rand_core",
                    dir: "/r/rand_core-0.6.4",
                },
                UnitSpec {
                    id: &format!("{CRATES_IO}#rand_core@0.10.1"),
                    name: "rand_core",
                    dir: "/r/rand_core-0.10.1",
                },
            ],
        )
    }

    /// A registry dependency is the build its requirement accepts: the
    /// other version in the graph is not a candidate, so no selector is
    /// needed, and one that contradicts the declaration is rejected.
    #[test]
    fn a_declared_registry_dependency_resolves_to_the_version_its_requirement_accepts() {
        let tmp = tempfile::tempdir().unwrap();
        let deps = rand_core_graph(tmp.path());
        let declarations = consumer_declarations(vec![registry_dep("rand_core", "^0.6")]);
        let dir = tmp.path().join("fixture-deps");
        for entry in ["rand_core", "rand-core", "rand_core@0.6", "rand_core@0.6.4"] {
            let resolved =
                resolve_with(&deps, &suite(&["consumer"], &[entry]), &declarations, &dir).unwrap();
            assert_eq!(resolved.fixture.externs[0].name, "rand_core", "{entry}");
            assert_eq!(extern_file(&resolved, 0), "librand_core-0.rlib", "{entry}");
        }
        let message = config_invalid_message(
            resolve_with(
                &deps,
                &suite(&["consumer"], &["rand_core@0.10"]),
                &declarations,
                &dir,
            )
            .unwrap_err(),
        );
        assert!(message.contains("it names version 0.10"), "{message}");
        assert!(
            message.contains("`rand_core` in [dependencies] of `consumer` is rand_core@0.6.4"),
            "{message}"
        );
        assert!(message.contains("drop the version"), "{message}");
    }

    /// The declared source decides between builds of one package and
    /// version from different sources.
    #[test]
    fn a_declared_source_picks_between_registry_and_git_builds() {
        let tmp = tempfile::tempdir().unwrap();
        let git = "git+https://example.com/leaf?branch=main";
        let deps = synthetic_graph(
            tmp.path(),
            &[
                UnitSpec {
                    id: &format!("{CRATES_IO}#leaf@0.1.0"),
                    name: "leaf",
                    dir: "/r/leaf-0.1.0",
                },
                UnitSpec {
                    id: &format!("{git}#leaf@0.1.0"),
                    name: "leaf",
                    dir: "/g/leaf",
                },
            ],
        );
        let mut from_git = declared("leaf", None, DependencyKind::Normal);
        from_git.source = Some(git.into());
        let declarations = consumer_declarations(vec![from_git]);
        let resolved = resolve_with(
            &deps,
            &suite(&["consumer"], &["leaf"]),
            &declarations,
            &tmp.path().join("fixture-deps"),
        )
        .unwrap();
        assert_eq!(extern_file(&resolved, 0), "libleaf-1.rlib");
    }

    /// `[patch]` builds a registry dependency from another source; with
    /// nothing from the declared source, the requirement alone narrows —
    /// and a requirement the patched build does not meet leaves the
    /// declaration unbuilt.
    #[test]
    fn a_patched_dependency_resolves_by_its_requirement() {
        let tmp = tempfile::tempdir().unwrap();
        let deps = synthetic_graph(
            tmp.path(),
            &[UnitSpec {
                id: "path+file:///w/patched/leaf#leaf@0.1.2",
                name: "leaf",
                dir: "/w/patched/leaf",
            }],
        );
        let dir = tmp.path().join("fixture-deps");
        let declarations = consumer_declarations(vec![registry_dep("leaf", "^0.1")]);
        let resolved =
            resolve_with(&deps, &suite(&["consumer"], &["leaf"]), &declarations, &dir).unwrap();
        assert_eq!(extern_file(&resolved, 0), "libleaf-0.rlib");

        let declarations = consumer_declarations(vec![registry_dep("leaf", "^0.2")]);
        let message = config_invalid_message(
            resolve_with(&deps, &suite(&["consumer"], &["leaf"]), &declarations, &dir).unwrap_err(),
        );
        assert!(
            message.contains("Cargo built no library for it"),
            "{message}"
        );
    }

    /// Two path dependencies of one package name, renamed apart: each key
    /// is its own directory's build, a version that contradicts the key's
    /// build is rejected (pointing at the key that has it), and the bare
    /// package name names both.
    #[test]
    fn renamed_path_dependencies_resolve_by_their_directories() {
        let tmp = tempfile::tempdir().unwrap();
        let deps = synthetic_graph(
            tmp.path(),
            &[
                UnitSpec {
                    id: "path+file:///w/leaf1#leaf@0.1.0",
                    name: "leaf",
                    dir: "/w/leaf1",
                },
                UnitSpec {
                    id: "path+file:///w/leaf2#leaf@0.2.0",
                    name: "leaf",
                    dir: "/w/leaf2",
                },
            ],
        );
        let declarations = consumer_declarations(vec![
            path_dep("leaf", Some("leaf_one"), "/w/leaf1"),
            path_dep("leaf", Some("leaf_two"), "/w/leaf2"),
        ]);
        let dir = tmp.path().join("fixture-deps");
        for (entry, name, file) in [
            ("leaf_two", "leaf_two", "libleaf-1.rlib"),
            ("leaf-one", "leaf_one", "libleaf-0.rlib"),
            ("leaf@0.2", "leaf_two", "libleaf-1.rlib"),
        ] {
            let resolved =
                resolve_with(&deps, &suite(&["consumer"], &[entry]), &declarations, &dir).unwrap();
            assert_eq!(resolved.fixture.externs[0].name, name, "{entry}");
            assert_eq!(resolved.fixture.externs[0].crate_name, "leaf", "{entry}");
            assert_eq!(extern_file(&resolved, 0), file, "{entry}");
        }

        let message = config_invalid_message(
            resolve_with(
                &deps,
                &suite(&["consumer"], &["leaf_two@0.1"]),
                &declarations,
                &dir,
            )
            .unwrap_err(),
        );
        assert!(message.contains("it names version 0.1"), "{message}");
        assert!(
            message.contains("`leaf_two` in [dependencies] of `consumer` is leaf@0.2.0"),
            "{message}"
        );
        assert!(message.contains("list \"leaf_one\""), "{message}");

        let message = config_invalid_message(
            resolve_with(&deps, &suite(&["consumer"], &["leaf"]), &declarations, &dir).unwrap_err(),
        );
        assert!(message.contains("it names 2 dependencies"), "{message}");
        assert!(
            message.contains("list the key fixtures import: \"leaf_one\" or \"leaf_two\""),
            "{message}"
        );
    }

    /// A directly declared dependency is not ambiguous with another
    /// version of the crate that only a dependency of the dylib links.
    #[test]
    fn a_declared_dependency_is_not_ambiguous_with_a_transitive_version() {
        let tmp = tempfile::tempdir().unwrap();
        let deps = synthetic_graph(
            tmp.path(),
            &[
                UnitSpec {
                    id: "path+file:///w/leaf1#leaf@0.1.0",
                    name: "leaf",
                    dir: "/w/leaf1",
                },
                UnitSpec {
                    id: "path+file:///w/leaf2#leaf@0.2.0",
                    name: "leaf",
                    dir: "/w/leaf2",
                },
            ],
        );
        let declarations = consumer_declarations(vec![path_dep("leaf", None, "/w/leaf2")]);
        let dir = tmp.path().join("fixture-deps");
        let resolved =
            resolve_with(&deps, &suite(&["consumer"], &["leaf"]), &declarations, &dir).unwrap();
        assert_eq!(resolved.fixture.externs[0].name, "leaf");
        assert_eq!(extern_file(&resolved, 0), "libleaf-1.rlib");
        let message = config_invalid_message(
            resolve_with(
                &deps,
                &suite(&["consumer"], &["leaf@0.1"]),
                &declarations,
                &dir,
            )
            .unwrap_err(),
        );
        assert!(
            message.contains("`leaf` in [dependencies] of `consumer` is leaf@0.2.0"),
            "{message}"
        );
        assert!(
            message.contains("would hand fixtures a different crate"),
            "{message}"
        );
    }

    /// A requirement that accepts several builds in the graph needs a
    /// version naming the one Cargo chose.
    #[test]
    fn a_loose_requirement_that_accepts_several_builds_needs_a_version() {
        let tmp = tempfile::tempdir().unwrap();
        let deps = rand_core_graph(tmp.path());
        let declarations = consumer_declarations(vec![registry_dep("rand_core", ">=0.6")]);
        let dir = tmp.path().join("fixture-deps");
        let message = config_invalid_message(
            resolve_with(
                &deps,
                &suite(&["consumer"], &["rand_core"]),
                &declarations,
                &dir,
            )
            .unwrap_err(),
        );
        assert!(message.contains("requires `>=0.6`"), "{message}");
        assert!(
            message.contains("\"rand_core@0.6\" or \"rand_core@0.10\""),
            "{message}"
        );
        let resolved = resolve_with(
            &deps,
            &suite(&["consumer"], &["rand_core@0.10"]),
            &declarations,
            &dir,
        )
        .unwrap();
        assert_eq!(extern_file(&resolved, 0), "librand_core-1.rlib");
    }

    /// Declarations of a staged suite: the staged dylib declares nothing
    /// relevant; the collector builds the renamed dev-dependency
    /// `alias = { package = "realpkg" }`.
    fn staged_realpkg_declarations(collected_dir: &str) -> Declarations {
        let mut declarations = consumer_declarations(vec![declared(
            "realpkg",
            Some("alias"),
            DependencyKind::Dev,
        )]);
        declarations.staged = Some(crate::declarations::StagedDeclarations {
            dylib: PackageDeclarations {
                name: "consumer".into(),
                ..Default::default()
            },
            collector: PackageDeclarations {
                name: "__lihaaf_dev_deps_collector".into(),
                features: Default::default(),
                dependencies: vec![path_dep("realpkg", Some("alias"), collected_dir)],
            },
        });
        declarations
    }

    /// In a staged suite, a `dev_deps` entry naming a renamed
    /// dev-dependency by its package reaches fixtures under the key, and
    /// a version is checked against the collected build.
    #[test]
    fn staged_dev_deps_entries_resolve_through_the_collected_declarations() {
        let tmp = tempfile::tempdir().unwrap();
        let deps = synthetic_graph(
            tmp.path(),
            &[UnitSpec {
                id: "path+file:///t/staged-path-deps/realpkg#realpkg@0.1.0",
                name: "realpkg",
                dir: "/t/staged-path-deps/realpkg",
            }],
        );
        let declarations = staged_realpkg_declarations("/t/staged-path-deps/realpkg");
        let mut staged = suite(&["consumer"], &["realpkg"]);
        staged.build_targets = vec!["tests".to_string()].try_into().unwrap();
        let dir = tmp.path().join("fixture-deps");
        let resolved = resolve_with(&deps, &staged, &declarations, &dir).unwrap();
        assert_eq!(
            resolved.fixture.externs,
            vec![ResolvedExtern {
                name: "alias".into(),
                crate_name: "realpkg".into(),
                path: dir.join("librealpkg-0.rlib"),
                selection: None,
            }]
        );

        staged.dev_deps = vec!["alias@9".into()];
        let message =
            config_invalid_message(resolve_with(&deps, &staged, &declarations, &dir).unwrap_err());
        assert!(message.contains("it names version 9"), "{message}");
        assert!(
            message.contains("`alias` in [dev-dependencies] of `consumer` is realpkg@0.1.0"),
            "{message}"
        );
    }

    /// Outside a staged suite, the key of a renamed dev-dependency names
    /// a package the suite build does not compile; a library elsewhere in
    /// the graph that happens to be called like the key is a different
    /// crate and must not be matched.
    #[test]
    fn a_renamed_dev_dependency_key_is_not_matched_by_library_name() {
        let tmp = tempfile::tempdir().unwrap();
        let deps = synthetic_graph(
            tmp.path(),
            &[UnitSpec {
                id: &format!("{CRATES_IO}#alias@1.0.0"),
                name: "alias",
                dir: "/r/alias-1.0.0",
            }],
        );
        let declarations = consumer_declarations(vec![declared(
            "realpkg",
            Some("alias"),
            DependencyKind::Dev,
        )]);
        let message = config_invalid_message(
            resolve_with(
                &deps,
                &suite(&["consumer"], &["alias"]),
                &declarations,
                &tmp.path().join("fixture-deps"),
            )
            .unwrap_err(),
        );
        assert!(
            message.contains(
                "`alias` is the key of a renamed [dev-dependencies] entry of `consumer` for the \
                 package `realpkg`"
            ),
            "{message}"
        );
        assert!(message.contains("different crate"), "{message}");
        assert!(message.contains("build_targets"), "{message}");
    }

    /// An unrenamed dev-dependency key is a crate name like any other: it
    /// resolves to the library of that name the dylib's graph holds.
    #[test]
    fn an_unrenamed_dev_dependency_key_resolves_through_the_graph() {
        let tmp = tempfile::tempdir().unwrap();
        let deps = synthetic_graph(
            tmp.path(),
            &[UnitSpec {
                id: &format!("{CRATES_IO}#serde@1.0.228"),
                name: "serde",
                dir: "/r/serde-1.0.228",
            }],
        );
        let declarations =
            consumer_declarations(vec![declared("serde", None, DependencyKind::Dev)]);
        let resolved = resolve_with(
            &deps,
            &suite(&["consumer"], &["serde"]),
            &declarations,
            &tmp.path().join("fixture-deps"),
        )
        .unwrap();
        assert_eq!(resolved.fixture.externs[0].name, "serde");
    }

    /// An inherited entry's note suggests a list the configuration
    /// accepts: extern_crates must start with the dylib crate, a staged
    /// suite needs at least one dev_deps entry.
    #[test]
    fn inherited_entry_notes_suggest_lists_the_configuration_accepts() {
        let tmp = tempfile::tempdir().unwrap();
        let deps = realpkg_graph(tmp.path());
        let mut extra = declared("extra", None, DependencyKind::Normal);
        extra.optional = true;
        let declarations = consumer_declarations(vec![extra]);
        let dir = tmp.path().join("fixture-deps");

        let mut lean = suite(&["consumer", "extra"], &[]);
        lean.name = "lean".into();
        lean.inherited.extern_crates = true;
        let message =
            config_invalid_message(resolve_with(&deps, &lean, &declarations, &dir).unwrap_err());
        assert!(
            message
                .contains("give the suite its own extern_crates (extern_crates = [\"consumer\"]"),
            "{message}"
        );
        assert!(!message.contains("extern_crates = []"), "{message}");

        let mut staged = suite(&["consumer"], &["extra"]);
        staged.name = "staged".into();
        staged.inherited.dev_deps = true;
        staged.build_targets = vec!["tests".to_string()].try_into().unwrap();
        let message =
            config_invalid_message(resolve_with(&deps, &staged, &declarations, &dir).unwrap_err());
        assert!(
            message.contains("needs at least one), or drop build_targets from the suite"),
            "{message}"
        );
        assert!(!message.contains("dev_deps = []"), "{message}");
    }

    /// Advice to set build_targets = ["tests"] also names the dev_deps
    /// entries that such a suite would reject — dependencies of the
    /// dylib, which move to extern_crates.
    #[test]
    fn build_targets_advice_names_the_entries_that_move_to_extern_crates() {
        let tmp = tempfile::tempdir().unwrap();
        let deps = realpkg_graph(tmp.path());
        let declarations = consumer_declarations(vec![
            declared("realpkg", None, DependencyKind::Normal),
            declared("helper", None, DependencyKind::Dev),
        ]);
        let message = config_invalid_message(
            resolve_with(
                &deps,
                &suite(&["consumer"], &["realpkg", "helper"]),
                &declarations,
                &tmp.path().join("fixture-deps"),
            )
            .unwrap_err(),
        );
        assert!(
            message.contains("dev_deps entry \"helper\" does not resolve"),
            "{message}"
        );
        assert!(
            message.contains(
                "set build_targets = [\"tests\"] on suite \"default\" so lihaaf builds the \
                 [dev-dependencies] listed in dev_deps, and move `realpkg` from dev_deps to \
                 extern_crates"
            ),
            "{message}"
        );
    }

    /// An optional dependency of a configuration package other than the
    /// dylib is not a feature question — suite features apply to the
    /// dylib — but a dependency the suite build does not compile.
    #[test]
    fn an_optional_dependency_of_the_configuration_package_suggests_no_feature() {
        let tmp = tempfile::tempdir().unwrap();
        let deps = realpkg_graph(tmp.path());
        let mut extra = declared("extra", None, DependencyKind::Normal);
        extra.optional = true;
        let declarations = Declarations {
            dylib: Some(PackageDeclarations {
                name: "consumer".into(),
                ..Default::default()
            }),
            metadata: Some(PackageDeclarations {
                name: "consumer-tests".into(),
                features: std::collections::BTreeMap::from([(
                    "with-extra".to_string(),
                    vec!["dep:extra".to_string()],
                )]),
                dependencies: vec![extra],
            }),
            staged: None,
        };
        let message = config_invalid_message(
            resolve_with(
                &deps,
                &suite(&["consumer"], &["extra"]),
                &declarations,
                &tmp.path().join("fixture-deps"),
            )
            .unwrap_err(),
        );
        assert!(!message.contains("with-extra"), "{message}");
        assert!(
            message.contains("declared in [dependencies] of `consumer-tests`"),
            "{message}"
        );
        assert!(
            message.contains("declare it in [dev-dependencies] of `consumer-tests`"),
            "{message}"
        );
    }

    /// Candidates of an undeclared entry are marked with the declaration
    /// that names one of them, and that build's version is suggested
    /// first.
    #[test]
    fn undeclared_candidates_mark_and_suggest_the_declared_build_first() {
        let tmp = tempfile::tempdir().unwrap();
        let deps = synthetic_graph(
            tmp.path(),
            &[
                UnitSpec {
                    id: &format!("{CRATES_IO}#md-5@0.9.0"),
                    name: "md5",
                    dir: "/r/md-5-0.9.0",
                },
                UnitSpec {
                    id: &format!("{CRATES_IO}#md-5@0.10.6"),
                    name: "md5",
                    dir: "/r/md-5-0.10.6",
                },
            ],
        );
        let declarations = consumer_declarations(vec![registry_dep("md-5", "^0.10")]);
        let message = config_invalid_message(
            resolve_with(
                &deps,
                &suite(&["consumer"], &["md5"]),
                &declarations,
                &tmp.path().join("fixture-deps"),
            )
            .unwrap_err(),
        );
        assert!(
            message.contains("md-5@0.10.6 (")
                && message.contains("— the build `consumer` declares as `md-5`"),
            "{message}"
        );
        assert!(
            message.contains(
                "for example \"md5@0.10\" or \"md5@0.9\" — the first is the build `consumer` \
                 declares as `md-5`"
            ),
            "{message}"
        );
        assert!(
            message.contains("Every one of them is in `consumer`'s dependency graph"),
            "{message}"
        );
    }

    /// Two builds sharing a version cannot be told apart by a selector;
    /// the message says so instead of offering the version.
    #[test]
    fn candidates_sharing_a_version_are_not_offered_as_selectors() {
        let tmp = tempfile::tempdir().unwrap();
        let deps = synthetic_graph(
            tmp.path(),
            &[
                UnitSpec {
                    id: &format!("{CRATES_IO}#leaf@0.1.0"),
                    name: "leaf",
                    dir: "/r/leaf-0.1.0",
                },
                UnitSpec {
                    id: "git+https://example.com/leaf#leaf@0.1.0",
                    name: "leaf",
                    dir: "/g/leaf",
                },
            ],
        );
        let message = config_invalid_message(
            deps.resolve(
                "consumer",
                &suite(&["consumer"], &["leaf"]),
                &tmp.path().join("fixture-deps"),
                managed_name(),
            )
            .unwrap_err(),
        );
        assert!(
            message.contains("share a version but come from different sources"),
            "{message}"
        );
        assert!(!message.contains("\"leaf@0.1"), "{message}");
        assert!(message.contains("list its key"), "{message}");
    }

    /// `-C prefer-dynamic` joins whichever variable Cargo reads: the
    /// encoded one whenever it is set (even empty), `RUSTFLAGS` when it is
    /// set (even blank), and neither when neither is set — Cargo then
    /// reads its configuration, which a set variable would hide.
    #[test]
    fn prefer_dynamic_joins_the_flags_variable_cargo_reads() {
        assert_eq!(SuiteRustflags::from_env_values(None, None), None);
        let cases = [
            (Some("   "), None, "RUSTFLAGS", "-C prefer-dynamic"),
            (
                Some("--cfg probe"),
                None,
                "RUSTFLAGS",
                "--cfg probe -C prefer-dynamic",
            ),
            (
                Some("--cfg ignored"),
                Some(""),
                "CARGO_ENCODED_RUSTFLAGS",
                "-C\x1fprefer-dynamic",
            ),
            (
                None,
                Some("--cfg\x1fprobe"),
                "CARGO_ENCODED_RUSTFLAGS",
                "--cfg\x1fprobe\x1f-C\x1fprefer-dynamic",
            ),
        ];
        for (rustflags, encoded, variable, value) in cases {
            let flags = SuiteRustflags::from_env_values(rustflags, encoded).unwrap();
            assert_eq!(
                flags,
                SuiteRustflags::Env {
                    variable,
                    value: value.to_string(),
                },
                "{rustflags:?} {encoded:?}"
            );
            let mut cmd = Command::new("cargo");
            let (env_fragment, args_fragment) = flags.apply(&mut cmd);
            assert_eq!(env_fragment, format!("{variable}={value:?}"));
            assert_eq!(args_fragment, "");
            assert_eq!(cmd.get_args().count(), 0);
            assert_eq!(
                cmd.get_envs()
                    .find_map(|(key, v)| (key == variable).then_some(v))
                    .flatten()
                    .and_then(|v| v.to_str()),
                Some(value)
            );
        }
    }

    /// Through configuration, the flag is one `--config` argument that
    /// Cargo joins with the same key from its configuration files, and no
    /// variable is set (a set variable would hide those files).
    #[test]
    fn prefer_dynamic_joins_a_configuration_key_through_config() {
        let flags = SuiteRustflags::Config {
            key: "target.\"x86_64-unknown-linux-gnu\".rustflags".to_string(),
        };
        let mut cmd = Command::new("cargo");
        let (env_fragment, args_fragment) = flags.apply(&mut cmd);
        let args: Vec<_> = cmd.get_args().collect();
        assert_eq!(
            args,
            [
                "--config",
                "target.\"x86_64-unknown-linux-gnu\".rustflags=[\"-C\", \"prefer-dynamic\"]"
            ]
        );
        assert_eq!(cmd.get_envs().count(), 0);
        assert_eq!(env_fragment, "");
        assert!(args_fragment.starts_with(" --config "), "{args_fragment}");
    }

    /// Cargo's own answer decides the configuration key: `build.rustflags`
    /// unless a `target.*` `rustflags` applies to the host. Runs Cargo on
    /// the dependency-free probe, from directories holding different
    /// `.cargo/config.toml` files.
    #[test]
    fn the_probe_asks_cargo_which_rustflags_key_it_reads() {
        let toolchain = crate::toolchain::capture().expect("rustc and cargo are on PATH");
        let tmp = tempfile::tempdir().unwrap();
        let probe = tmp.path().join("probe");
        let runs = std::cell::Cell::new(0);
        let in_dir = |config: &str| {
            runs.set(runs.get() + 1);
            let cwd = tmp.path().join(format!("cwd-{}", runs.get()));
            std::fs::create_dir_all(cwd.join(".cargo")).unwrap();
            std::fs::write(cwd.join(".cargo/config.toml"), config).unwrap();
            build_rustflags_in_effect(&toolchain, &probe, &cwd)
        };
        assert!(in_dir("").unwrap(), "no configured flags: build.rustflags");
        assert!(
            in_dir("[build]\nrustflags = [\"--cfg\", \"adopter\"]\n").unwrap(),
            "configured build.rustflags"
        );
        assert!(
            !in_dir(&format!(
                "[target.{}]\nrustflags = [\"--cfg\", \"adopter\"]\n",
                toolchain.host
            ))
            .unwrap(),
            "target.<host>.rustflags take precedence"
        );
        assert!(
            !in_dir("[target.'cfg(all())']\nrustflags = [\"--cfg\", \"adopter\"]\n").unwrap(),
            "a matching target.<cfg>.rustflags takes precedence too"
        );

        // A probe failure that is not the probe's own verdict is reported
        // with its invocation, not mistaken for an answer.
        let err = in_dir("[build]\nrustflags = [\"--cfg\", \"not a valid cfg\"]\n").unwrap_err();
        match err {
            Error::Session(Outcome::DylibBuildFailed { invocation, .. }) => {
                assert!(invocation.contains("build --quiet"), "{invocation}");
            }
            other => panic!("expected DylibBuildFailed, got {other:?}"),
        }
    }

    #[test]
    fn rustflags_warning_names_what_cargo_reads_and_ignores() {
        let os = std::ffi::OsStr::new;
        assert_eq!(rustflags_warning(None, None), None);
        assert_eq!(rustflags_warning(Some(os("")), None), None);

        let plain = rustflags_warning(Some(os("--cfg probe")), None).unwrap();
        assert!(plain.starts_with("RUSTFLAGS is set; "), "{plain}");
        assert!(
            plain.contains("proc macros and build scripts are built without them"),
            "{plain}"
        );

        let encoded = rustflags_warning(None, Some(os("--cfg\x1fprobe"))).unwrap();
        assert!(
            encoded.starts_with("CARGO_ENCODED_RUSTFLAGS is set; "),
            "{encoded}"
        );

        let both = rustflags_warning(Some(os("--cfg a")), Some(os("--cfg\x1fb"))).unwrap();
        assert!(both.contains("CARGO_ENCODED_RUSTFLAGS is set"), "{both}");
        assert!(both.contains("RUSTFLAGS is ignored"), "{both}");

        let shadowed = rustflags_warning(Some(os("--cfg a")), Some(os(""))).unwrap();
        assert!(shadowed.starts_with("RUSTFLAGS is ignored"), "{shadowed}");
    }

    #[cfg(unix)]
    #[test]
    fn rustflags_warning_reports_flags_cargo_cannot_read() {
        use std::os::unix::ffi::OsStrExt;

        let invalid = std::ffi::OsStr::from_bytes(b"--cfg \xff");
        let message = rustflags_warning(Some(invalid), None).unwrap();
        assert_eq!(
            message,
            "RUSTFLAGS is ignored: it is not valid Unicode, which Cargo requires."
        );
    }
}
