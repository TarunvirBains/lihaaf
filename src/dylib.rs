//! Dylib build + copy (notable implementation notes: build, copy, and
//! platform-safe paths).
//!
//! ## Choices recorded here
//!
//! - **Cargo invocation**: `cargo rustc -p <crate> --lib --release
//!   --crate-type=dylib --target <host> --message-format=json` with
//!   `-C prefer-dynamic` added to the compiler flags Cargo resolves,
//!   wherever it reads them from (see [`crate::cargo_probe`]).
//!   `cargo rustc` is the only subcommand whose `--crate-type=dylib`
//!   flag overrides the consumer's `[lib]` declaration without
//!   modifying its `Cargo.toml`. `-C prefer-dynamic` makes the dylib link
//!   the standard library dynamically, as the fixtures that link the
//!   dylib do; with a statically linked one in the dylib, a fixture would
//!   see the standard library twice.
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
//! - **File copy primitive**: the managed dylib is copied between open
//!   handles: Cargo's file, opened once as a regular file, is streamed
//!   with `std::io::copy` into a file created exclusively in the fixture
//!   dependency directory, which then takes the source's permissions; a
//!   failed copy is removed (see
//!   [`crate::managed_fs::ManagedDir::copy_new`]). The cost (a few
//!   hundred ms on a warm cache) is acceptable; lihaaf does not ask for
//!   copy-on-write clones (reflinks).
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
//! - **Dedicated `CARGO_TARGET_DIR`**: the added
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
use crate::lockfile::{
    BuildLock, LockedDependency, LockedPackage, Patches, Redirect, SourceKey, Spelling,
};
use crate::managed_fs::{ManagedDir, PlaceError, Placement, SourceFile};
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
    /// The dylib's own unit: entries naming it are the managed dylib, and
    /// its name in fixtures is taken before any entry resolves.
    primary: Option<PrimaryUnit>,
    /// Native library search paths build scripts reported
    /// (`cargo:rustc-link-search`), in Cargo's message order.
    native_paths: Vec<NativeSearchPath>,
    /// Search paths build scripts reported that fixtures do not receive,
    /// each with why — for the session's warnings.
    rejected_search_paths: Vec<String>,
    /// Units whose library Cargo built only as crate types a fixture
    /// cannot link (`cdylib`, `staticlib`) — so a resolution error can say
    /// why a declaration of one found no library.
    unlinkable: Vec<UnlinkableUnit>,
}

/// A library unit Cargo built only as crate types a fixture cannot link.
#[derive(Debug, Clone)]
struct UnlinkableUnit {
    /// Cargo's package id of the unit.
    package_id: String,
    /// The `Cargo.toml` of the unit's package, as Cargo reported it.
    manifest_path: Option<PathBuf>,
    /// The crate types it was built as.
    crate_types: Vec<String>,
}

/// The dylib's own unit, as its `compiler-artifact` message reports it.
#[derive(Debug, Clone, PartialEq, Eq)]
struct PrimaryUnit {
    /// The library name in rustc's spelling: the name of the dylib's
    /// `--extern`, which no entry may pass another library under.
    lib_name: String,
    /// The package name (`dylib_crate`).
    package: String,
    /// The package version.
    version: String,
    /// The features Cargo enabled for the build, every feature another
    /// enabled one implies included: which optional dependencies the dylib
    /// package's build turned on (see
    /// [`PackageDeclarations::optional_enabled`]).
    features: Vec<String>,
}

/// One `linked_paths` entry of a `build-script-executed` message: a
/// native library search path a build script asked for, as lihaaf passes
/// it on.
#[derive(Debug, Clone)]
struct NativeSearchPath {
    /// The package whose build script reported it (ordering only).
    package_id: String,
    /// The `-L` values fixtures receive for it: `native=<dir>`, or
    /// `framework=<dir>`, and for an `all=` or unqualified path on an
    /// Apple host both (see [`SearchKind`]).
    args: Vec<String>,
    /// The side of the build script's package: target-side paths serve
    /// the crates the dylib links, host-side ones the proc macros and
    /// build scripts.
    side: Side,
    /// The directory, canonicalized, when it lies inside the build's
    /// target or build directory.
    loader_dir: Option<PathBuf>,
}

/// The kind of a `cargo:rustc-link-search=[KIND=]PATH` value.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SearchKind {
    /// `native=`: native libraries only.
    Native,
    /// `framework=`: macOS frameworks only.
    Framework,
    /// `all=`, or no kind: every kind rustc searches — Rust crates too.
    All,
    /// `dependency=` or `crate=`: Rust crates only.
    Crate,
}

/// Split a `[KIND=]PATH` search-path spec into its kind and directory.
/// An unknown `kind=` prefix is part of the path, as rustc reads it.
fn split_search_spec(spec: &str) -> (SearchKind, &str) {
    for (prefix, kind) in [
        ("native=", SearchKind::Native),
        ("framework=", SearchKind::Framework),
        ("all=", SearchKind::All),
        ("dependency=", SearchKind::Crate),
        ("crate=", SearchKind::Crate),
    ] {
        if let Some(path) = spec.strip_prefix(prefix) {
            return (kind, path);
        }
    }
    (SearchKind::All, spec)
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

    /// Whether `other` records the same unit: the same file, package id,
    /// library, and side. Two records of one file that disagree about any
    /// of them are not one library.
    fn same_unit(&self, other: &LibraryArtifact) -> bool {
        self.path == other.path
            && self.package_id == other.package_id
            && self.crate_name == other.crate_name
            && self.side == other.side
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
    /// The lockfile the suite build wrote, which says which package each
    /// registry or git declaration resolved to (see
    /// `DependencyArtifacts::declared_edge`); `None` only where no build
    /// wrote one.
    pub lock: Option<&'a BuildLock>,
    /// The target the suite builds for (the host triple): whether a
    /// `[target.<platform>]` declaration applies to it.
    pub target: &'a crate::platform::TargetPlatform,
    /// The sysroot's library directory for the host
    /// (`<sysroot>/lib/rustlib/<host>/lib`), where the standard library's
    /// shared library lives: part of every fixture's loader path.
    pub host_lib_dir: &'a Path,
    /// The loader search path (`LD_LIBRARY_PATH`) the session started
    /// with, kept after lihaaf's own directories.
    pub inherited_loader_path: Option<&'a std::ffi::OsStr>,
    /// The target directory's `lihaaf/` directory, in which the suite's
    /// fixture dependency directory is recreated.
    pub lihaaf_dir: &'a ManagedDir,
    /// The fixture dependency directory's name in `lihaaf_dir` (see
    /// [`fixture_dependency_dir_name`]).
    pub dir_name: &'a str,
    /// The dylib Cargo built, placed in the directory before anything
    /// else.
    pub primary: PrimaryDylib<'a>,
}

/// The dylib Cargo built, and how the session places it in the fixture
/// dependency directory.
#[derive(Debug, Clone, Copy)]
pub struct PrimaryDylib<'a> {
    /// Cargo's dylib file. It must be a regular file: it is opened once,
    /// without following a symbolic link at its name, and copied from that
    /// handle.
    pub cargo_path: &'a Path,
    /// `--use-symlink`: place a symbolic link to Cargo's file instead of a
    /// copy (see the README for that mode's weaker isolation).
    pub symlink: bool,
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
    /// True while lihaaf tries a selector it would suggest (see
    /// [`DependencyArtifacts::verified_selectors`]): only whether the
    /// entry resolves matters, so no advice is composed for it.
    simulating: bool,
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

/// When `entry` is the only `dev_deps` entry of a
/// `build_targets = ["tests"]` suite, the note that moving or removing it
/// also means dropping `build_targets`: a staged suite needs at least one
/// `dev_deps` entry, so advice that leaves the list empty validates only
/// with that step. Empty otherwise. Every message whose advice can move or
/// remove a `dev_deps` entry appends it.
pub(crate) fn only_dev_dep_note(suite: &Suite, entry: &str) -> String {
    let mut entries: Vec<&str> = suite.dev_deps.iter().map(String::as_str).collect();
    entries.sort_unstable();
    entries.dedup();
    if !is_staged(suite) || entries != [entry] {
        return String::new();
    }
    format!(
        "\nNote: \"{entry}\" is suite \"{suite_name}\"'s only dev_deps entry; when you move or \
         remove it, also drop build_targets from the suite (a build_targets = [\"tests\"] suite \
         needs at least one dev_deps entry).",
        suite_name = suite.name,
    )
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
    /// The library crate names (rustc spelling) of every library in
    /// [`Self::dependency_dir`] and of the dylib: every crate a fixture's
    /// rustc can load from the build, which tells a duplicate of one of
    /// them apart from a fixture's own diagnostic.
    pub library_crates: Vec<String>,
    /// The dynamic loader's search path for every fixture's rustc
    /// (`LD_LIBRARY_PATH`), joined once when the suite resolves: the
    /// fixture dependency directory; the native search directories build
    /// scripts reported (both sides) that lie inside the suite's target and
    /// build directories, as Cargo adds them for its own rustc runs — rustc
    /// loads proc macros, and the linker reads the managed dylib's
    /// shared-library dependencies; the sysroot's library directory for the
    /// host; then the entries the session started with. Empty only for
    /// contexts built without a suite build.
    pub loader_path: std::ffi::OsString,
}

/// The joined dynamic-loader search path of [`FixtureDependencies::loader_path`].
///
/// # Errors
///
/// `CONFIG_INVALID` when a directory cannot be part of a search path (it
/// holds the path separator): dropping it, or keeping the inherited value,
/// would load other libraries than the fixture needs, or none.
fn loader_path(
    dependency_dir: &Path,
    native_library_dirs: &[PathBuf],
    host_lib_dir: &Path,
    inherited: Option<&std::ffi::OsStr>,
) -> Result<std::ffi::OsString, Error> {
    let mut dirs: Vec<PathBuf> = vec![dependency_dir.to_path_buf()];
    dirs.extend(native_library_dirs.iter().cloned());
    dirs.push(host_lib_dir.to_path_buf());
    dirs.extend(
        inherited
            .map(|value| std::env::split_paths(value).collect::<Vec<_>>())
            .unwrap_or_default(),
    );
    std::env::join_paths(&dirs).map_err(|error| {
        let offending = dirs
            .iter()
            .find(|dir| std::env::join_paths([dir]).is_err())
            .map_or_else(String::new, |dir| format!(" ({})", dir.display()));
        crate::error::ConfigDiagnostic::new(
            format!("a directory of the fixtures' library search path cannot be part of a search path{offending}: {error}."),
            "rustc loads proc macros, and the linker reads the dylib's library dependencies, \
             through that search path (LD_LIBRARY_PATH); leaving the directory out would load \
             other libraries than the fixtures need, or none.",
            "move the target directory, or the toolchain, to a path without the path separator \
             (`:` on Unix).",
        )
        .into_error()
    })
}

/// [`FixtureDependencies`] plus the non-fatal notes resolution produced.
#[derive(Debug, Clone, Default)]
pub struct ResolvedDependencies {
    /// What each fixture's rustc invocation receives.
    pub fixture: FixtureDependencies,
    /// The managed dylib in the fixture dependency directory: the copy
    /// (or, with `--use-symlink`, the link) of [`PrimaryDylib::cargo_path`].
    pub managed_dylib: PathBuf,
    /// Human-readable warnings (artifacts lihaaf refused to use,
    /// libraries copied because the filesystem could not hard-link
    /// them). The session prints each one; none of them stops the run.
    pub warnings: Vec<String>,
}

/// Why the suite build does not compile a declaration (see
/// [`DependencyArtifacts::activation`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Inactive {
    /// An optional dependency the build's features leave off.
    Optional,
    /// A dependency declared for a platform the build's target is not.
    Platform,
}

/// What a declaration of the suite build reaches, once lihaaf knows
/// whether the build compiles it and which package it resolved to (see
/// [`DependencyArtifacts::declared_edge`]).
#[derive(Debug, Clone, PartialEq, Eq)]
enum Edge {
    /// The build does not compile it.
    Inactive(Inactive),
    /// The build compiles it: the libraries fixtures can use of the
    /// package (or packages, when the lockfile leaves several possible) it
    /// resolved to; empty when Cargo built no library for it.
    Active(Vec<usize>),
}

/// Why lihaaf cannot establish a declaration's edge — each with its own
/// advice.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Uncertainty {
    /// Which package it resolved to: the lockfile is missing, unreadable,
    /// or does not account for the declaring package's declarations.
    Lockfile(String),
    /// Which package it resolved to: the lockfile lists a package its
    /// requirement accepts from a source no declaration names, which only
    /// a `[patch]` lihaaf does not follow (see [`Patches`]) can have
    /// redirected it to.
    Redirect(String),
    /// Whether its platform applies to the build's target.
    Platform(String),
    /// Whether the build turns an optional dependency on.
    Activation(String),
}

/// One package a declaration can have resolved to (see
/// [`feasible_resolutions`]).
#[derive(Debug, Clone)]
struct Resolution {
    /// The dependency the declaring package's lockfile entry lists.
    locked: LockedDependency,
    /// For a path package a `[patch]` redirected the declaration to, the
    /// directories those patches name: the package is the one built from
    /// one of them. `None` otherwise.
    dirs: Option<Vec<PathBuf>>,
}

/// How a declaration can have resolved to a listed dependency (see
/// [`acceptance`]).
enum Acceptance {
    /// From its own source: the package of that source, or for a path
    /// declaration a path package.
    Direct,
    /// Through a `[patch]` of its source.
    Patched(Redirect),
}

/// How `declared` can have resolved to `dependency`, a dependency the
/// declaring package's lockfile entry lists — `None` when it cannot.
///
/// The version must satisfy the declaration's requirement. A path
/// declaration resolves to a path package (its directory is checked
/// against the build graph). A registry or git declaration resolves to
/// the package of its own source — the source, not only the name: two
/// declarations of one package from a registry and from git, or from two
/// repositories, never stand for each other's builds — or to the package
/// a `[patch]` of that source redirects it to (see [`Patches::redirect`]).
/// A `[replace]`d dependency is listed as the package it replaces, of the
/// declared source; the lockfile then names the replacement it is built
/// as.
fn acceptance(
    patches: &Patches,
    declared: &DeclaredDependency,
    dependency: &LockedDependency,
) -> Option<Acceptance> {
    let listed = &dependency.listed;
    if !declared.req.matches(&listed.version) {
        return None;
    }
    if declared.path.is_some() {
        return listed.is_path().then_some(Acceptance::Direct);
    }
    let source = declared
        .source
        .as_deref()
        .and_then(|source| SourceKey::parse(source, Spelling::Plain))?;
    if listed.is_from(&source) {
        return Some(Acceptance::Direct);
    }
    patches
        .redirect(&source, &declared.package, listed)
        .map(Acceptance::Patched)
}

/// The dependencies of `owner`'s lockfile entry that `dep`, one of
/// `owner`'s declarations, can have resolved to.
///
/// The lockfile lists each package's resolved dependencies merged over
/// all of its declarations — every table, every platform, optional ones
/// included — so it does not say which declaration a listed dependency
/// came from. But each declaration resolved to exactly one of them, and
/// each listed dependency of a package came from at least one of
/// `owner`'s declarations of that package: a path declaration resolved
/// to a path package, any other to a package of its source — or one a
/// `[patch]` of its source names — that its requirement accepts (see
/// [`acceptance`]). `dep` can have resolved to a listed dependency exactly
/// when some such assignment of every declaration — `dep` taking that one
/// — covers every listed dependency of the package. With one declaration
/// of the package that is the one dependency listed; with several, the
/// other declarations' sources and requirements rule packages out, and
/// what remains is all a declaration can stand for: two declarations of
/// one source whose requirements both accept two listed versions leave
/// both possible, never a guess between them.
///
/// # Errors
///
/// [`Uncertainty::Lockfile`] when the lockfile cannot be read, lists no
/// entry for `owner`, lists no dependency a declaration of the package
/// accepts, or lists dependencies no assignment covers: it is not this
/// build's. [`Uncertainty::Redirect`] when a listed dependency a
/// requirement accepts comes from a source no declaration names and no
/// `[patch]` lihaaf follows redirects to.
fn feasible_resolutions(
    lock: &BuildLock,
    owner: &PackageDeclarations,
    dep: &DeclaredDependency,
) -> Result<Vec<Resolution>, Uncertainty> {
    let listed: Vec<LockedDependency> = lock
        .dependencies_of(&owner.name, &owner.version)
        .map_err(Uncertainty::Lockfile)?
        .into_iter()
        .filter(|dependency| dependency.listed.name == dep.package)
        .collect();
    let declarations: Vec<&DeclaredDependency> = owner
        .dependencies
        .iter()
        .filter(|declared| declared.package == dep.package)
        .collect();
    let this = declarations
        .iter()
        .position(|declared| std::ptr::eq(*declared, dep))
        .ok_or_else(|| {
            Uncertainty::Lockfile(format!(
                "`{}` is not a declaration of `{}` as `cargo metadata` reported it",
                dep.key(),
                owner.name
            ))
        })?;
    let patches = lock.patches();
    let accepts = |declared: &DeclaredDependency, dependency: &LockedDependency| {
        acceptance(patches, declared, dependency).is_some()
    };
    if let Some(declared) = declarations.iter().find(|declared| {
        !listed
            .iter()
            .any(|dependency| accepts(declared, dependency))
    }) {
        return Err(
            unattributed(lock, owner, &listed, &declarations).unwrap_or_else(|| {
                Uncertainty::Lockfile(format!(
                    "{} lists no dependency `{}` of `{}` {} that {} accepts",
                    lock.path().display(),
                    dep.package,
                    owner.name,
                    owner.version,
                    declared.describe()
                ))
            }),
        );
    }
    let feasible: Vec<Resolution> = listed
        .iter()
        .enumerate()
        .filter_map(|(taken, dependency)| {
            let how = acceptance(patches, declarations[this], dependency)?;
            others_cover(&declarations, this, &listed, taken, &accepts).then(|| Resolution {
                locked: dependency.clone(),
                dirs: match how {
                    Acceptance::Patched(Redirect::Path(dirs)) => Some(dirs),
                    Acceptance::Direct | Acceptance::Patched(Redirect::Source) => None,
                },
            })
        })
        .collect();
    if feasible.is_empty() {
        return Err(
            unattributed(lock, owner, &listed, &declarations).unwrap_or_else(|| {
                Uncertainty::Lockfile(format!(
                    "{} lists dependencies `{}` of `{}` {} that its {} declaration(s) of the \
                     package cannot all have resolved to",
                    lock.path().display(),
                    dep.package,
                    owner.name,
                    owner.version,
                    declarations.len()
                ))
            }),
        );
    }
    Ok(feasible)
}

/// When a dependency `owner`'s lockfile entry lists satisfies a
/// requirement of `declarations` (all of one package) but no declaration
/// can have resolved to it — it comes from a source none of them names,
/// and no `[patch]` lihaaf follows redirects there — the
/// [`Uncertainty::Redirect`] naming it: a `[patch]` lihaaf does not read
/// (Cargo configuration, an alternate registry's name) redirected a
/// declaration. `None` when there is no such dependency.
fn unattributed(
    lock: &BuildLock,
    owner: &PackageDeclarations,
    listed: &[LockedDependency],
    declarations: &[&DeclaredDependency],
) -> Option<Uncertainty> {
    let patches = lock.patches();
    let unexplained: Vec<String> = listed
        .iter()
        .filter(|dependency| {
            declarations
                .iter()
                .all(|declared| acceptance(patches, declared, dependency).is_none())
                && declarations
                    .iter()
                    .any(|declared| declared.req.matches(&dependency.listed.version))
        })
        .map(|dependency| {
            let package = &dependency.listed;
            match &package.source {
                Some(source) => format!("`{}` {} from {source}", package.name, package.version),
                None => format!("the path package `{}` {}", package.name, package.version),
            }
        })
        .collect();
    if unexplained.is_empty() {
        return None;
    }
    let declared = declarations
        .iter()
        .map(|declared| declared.describe())
        .collect::<Vec<_>>()
        .join(", ");
    let patch_note = match patches.problem() {
        Some(problem) => format!(
            "lihaaf could not read the `[patch]` tables of {}: {problem}",
            patches.manifest().display()
        ),
        None => format!(
            "no `[patch]` of {} redirects a declared source to it",
            patches.manifest().display()
        ),
    };
    Some(Uncertainty::Redirect(format!(
        "{lock} lists {unexplained} as a dependency of `{owner}` {version}, from a source none of \
         its declarations of the package names ({declared}), and {patch_note}",
        lock = lock.path().display(),
        unexplained = unexplained.join(", "),
        owner = owner.name,
        version = owner.version,
    )))
}

/// Whether the listed dependencies other than `taken` can each be the
/// resolution of a declaration other than `this`, no declaration taking
/// two: a bipartite matching that covers them, found by augmenting paths
/// (the sets are a package's declarations, a handful).
fn others_cover(
    declarations: &[&DeclaredDependency],
    this: usize,
    listed: &[LockedDependency],
    taken: usize,
    accepts: &dyn Fn(&DeclaredDependency, &LockedDependency) -> bool,
) -> bool {
    /// Find a declaration for listed dependency `wanted`, moving others
    /// along an augmenting path.
    fn augment(
        wanted: usize,
        declarations: &[&DeclaredDependency],
        this: usize,
        listed: &[LockedDependency],
        accepts: &dyn Fn(&DeclaredDependency, &LockedDependency) -> bool,
        assigned: &mut [Option<usize>],
        visited: &mut [bool],
    ) -> bool {
        for declaration in 0..declarations.len() {
            if declaration == this
                || visited[declaration]
                || !accepts(declarations[declaration], &listed[wanted])
            {
                continue;
            }
            visited[declaration] = true;
            let free = match assigned[declaration] {
                None => true,
                Some(other) => augment(
                    other,
                    declarations,
                    this,
                    listed,
                    accepts,
                    assigned,
                    visited,
                ),
            };
            if free {
                assigned[declaration] = Some(wanted);
                return true;
            }
        }
        false
    }

    let mut assigned: Vec<Option<usize>> = vec![None; declarations.len()];
    (0..listed.len())
        .filter(|&index| index != taken)
        .all(|wanted| {
            let mut visited = vec![false; declarations.len()];
            augment(
                wanted,
                declarations,
                this,
                listed,
                accepts,
                &mut assigned,
                &mut visited,
            )
        })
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
            if (has("cdylib") || has("staticlib"))
                && let Some(package_id) = artifact.package_id.clone()
            {
                self.unlinkable.push(UnlinkableUnit {
                    package_id,
                    manifest_path: artifact.manifest_path.clone(),
                    crate_types: crate_types.clone(),
                });
            }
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
            // Every file of one unit lies on one side; a unit whose files
            // disagree cannot be placed on either.
            if side.is_some_and(|known| known != file_side) {
                self.rejected.push(RejectedArtifact {
                    crate_name: crate_name.clone(),
                    path: file.clone(),
                    reason: "the unit's other files are on the other side of the build (target \
                             or host), so lihaaf cannot tell which side it is"
                        .to_string(),
                });
                return;
            }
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

    /// Drop every library built from the package whose `Cargo.toml` is
    /// `manifest` (compared canonicalized). The staged suite build uses it
    /// for its synthetic dev-dependency collector, whose library no fixture
    /// uses — that package exactly, never another of the same name.
    pub(crate) fn exclude_manifest(&mut self, manifest: &Path) {
        let excluded = crate::declarations::canonical(manifest);
        self.libraries.retain(|library| {
            library
                .manifest_path
                .as_deref()
                .is_none_or(|path| crate::declarations::canonical(path) != excluded)
        });
    }

    /// Resolve the request's `extern_crates[1..]` and `dev_deps` against
    /// the build graph, then recreate the suite's fixture dependency
    /// directory.
    ///
    /// The directory is recreated through [`FixtureDependencyRequest::lihaaf_dir`]
    /// without following links, and receives first the managed dylib (a
    /// copy of [`PrimaryDylib::cargo_path`], or a link to it), then a hard
    /// link (or, where the filesystem cannot link, a copy) of every library
    /// a fixture's rustc may load — every unit compiled for the target,
    /// every proc macro, and every Rust `dylib` without an rlib that a proc
    /// macro needs at load time (see [`LibraryArtifact::fixture_files`]) —
    /// and nothing of Cargo's own builds of the dylib crate. Every file is
    /// opened once as a regular file and placed from that handle: a link
    /// is checked to be that very file (on Unix, by device and inode;
    /// elsewhere only to be a regular file), a copy is read from the handle,
    /// and a copy that fails is removed. A name in the directory is never
    /// overwritten, and because the managed dylib is placed first, a
    /// library whose file name the filesystem treats as the managed
    /// dylib's (one differing only in case, on a case-insensitive
    /// filesystem) is reported as a clash. The directory is then the only dependency search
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
    ///    dylib's. A declaration the build does not compile — an optional
    ///    dependency its features leave off, a dependency declared for a
    ///    platform its target is not (see [`Self::activation`]) — is an
    ///    error naming why, whatever the graph holds. The candidates are
    ///    otherwise the declaration's own build (see
    ///    [`Self::declared_edge`]): the package built from its directory
    ///    (a path dependency) or the one of its source — or of the
    ///    `[patch]` that replaces its source — the build's lockfile lists
    ///    for it, told apart from what the package's other declarations of
    ///    the same package resolved to — so a declared dependency is never
    ///    confused with another version of the crate elsewhere in the
    ///    graph, nor with another declaration's build. Fixtures receive it under the
    ///    key of a renamed dependency (`alias = { package = "realpkg" }` is
    ///    passed as `--extern alias=<librealpkg>`, whether the entry says
    ///    `alias` or `realpkg`) and under the library name otherwise, as
    ///    Cargo passes it to the declaring crate. `@<version>` must agree
    ///    with that build, or choose among the builds the lockfile leaves
    ///    possible for the declaration;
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
            .chain(
                self.rejected_search_paths
                    .iter()
                    .map(|why| format!("suite \"{}\": {why}", suite.name)),
            )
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
            let spec = CrateSpec::parse(entry)
                .map_err(|reason| crate_entry_error(&suite.name, key.name(), entry, &reason))?;
            let entry = Entry {
                key,
                text: entry,
                spec: &spec,
                simulating: false,
            };
            let Some((name, chosen)) = self.resolve_entry(request, &entry)? else {
                continue;
            };
            // The dylib's name in fixtures is taken before any entry: no
            // other library may be passed under it.
            if self
                .primary
                .as_ref()
                .is_some_and(|primary| primary.lib_name == name)
            {
                return Err(self.reserved_name_error(request, &entry, chosen));
            }
            match externs.iter().find(|(existing, _, _)| *existing == name) {
                Some((_, existing, _)) if *existing == chosen => {}
                Some((_, existing, _)) => {
                    let mut message = crate::error::ConfigDiagnostic::new(
                        format!(
                            "suite \"{suite_name}\": {key} entry \"{text}\" resolves to {chosen}, \
                             but another entry already passes {existing} as `{name}`.",
                            suite_name = suite.name,
                            key = key.name(),
                            text = entry.text,
                            chosen = describe_library(&self.libraries[chosen]),
                            existing = describe_library(&self.libraries[*existing]),
                        ),
                        format!(
                            "a fixture sees one crate per name; passing two libraries as \
                             `--extern {name}` would make rustc pick one arbitrarily."
                        ),
                        format!("keep one entry for `{name}`."),
                    );
                    if key == EntryKey::DevDeps
                        && let Some(note) =
                            only_dev_dep_note(suite, entry.text).strip_prefix("\nNote: ")
                    {
                        message = message.note(note);
                    }
                    return Err(message.into_error());
                }
                None => {
                    let selection = self.version_selection(request, &entry, chosen);
                    externs.push((name, chosen, selection));
                }
            }
        }

        let (dir, managed_dylib, linked) = self.materialize(request, &mut warnings)?;
        // Every library an entry resolves to has its `--extern` file in the
        // fixture dependency directory (usable libraries are placed whole);
        // Cargo's own directories are never a fixture's search path, so
        // their file is never passed instead.
        let externs = externs
            .into_iter()
            .map(|(name, index, selection)| {
                let path = linked[index].clone().ok_or_else(|| {
                    Error::io(
                        std::io::Error::other(
                            "the library was not placed in the fixture dependency directory",
                        ),
                        format!("passing `{name}` to fixtures"),
                        Some(self.libraries[index].path.clone()),
                    )
                })?;
                Ok(ResolvedExtern {
                    name,
                    crate_name: self.libraries[index].crate_name.clone(),
                    path,
                    selection,
                })
            })
            .collect::<Result<Vec<_>, Error>>()?;

        let (native_search_paths, native_library_dirs) = self.native_search();
        let loader_path = loader_path(
            &dir,
            &native_library_dirs,
            request.host_lib_dir,
            request.inherited_loader_path,
        )?;
        let mut library_crates: Vec<String> = self
            .libraries
            .iter()
            .filter(|library| !library.fixture_files().is_empty())
            .map(|library| library.crate_name.clone())
            .chain(self.primary.iter().map(|primary| primary.lib_name.clone()))
            .collect();
        library_crates.sort();
        library_crates.dedup();
        Ok(ResolvedDependencies {
            managed_dylib,
            fixture: FixtureDependencies {
                dependency_dir: Some(dir),
                externs,
                library_crates,
                native_search_paths,
                loader_path,
            },
            warnings,
        })
    }

    /// The `-L` values and loader directories of
    /// [`FixtureDependencies::native_search_paths`] /
    /// the loader directories of [`FixtureDependencies::loader_path`]: deterministic (sorted
    /// by package, each build script's own order kept) and free of
    /// duplicates, so the command line stays short.
    fn native_search(&self) -> (Vec<String>, Vec<PathBuf>) {
        let mut ordered: Vec<&NativeSearchPath> = self.native_paths.iter().collect();
        // A stable sort keeps each package's own order.
        ordered.sort_by(|a, b| a.package_id.cmp(&b.package_id));
        let mut search_paths: Vec<String> = Vec::new();
        let mut library_dirs: Vec<PathBuf> = Vec::new();
        for path in ordered {
            if path.side == Side::Target {
                for arg in &path.args {
                    if !search_paths.contains(arg) {
                        search_paths.push(arg.clone());
                    }
                }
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
    /// side its output directory lies on.
    ///
    /// Fixtures find Rust crates in one place, the fixture dependency
    /// directory, so a reported path reaches them as a native-only search
    /// path or not at all: `native=` and `framework=` as written, `all=` or
    /// an unqualified path as `native=` (plus `framework=` on an Apple
    /// host), never as a path rustc would search for crates. A Rust-only
    /// kind (`dependency=`, `crate=`), a relative path (relative to a
    /// directory lihaaf cannot know), and a script whose output directory
    /// lies outside the build (lihaaf cannot tell its side) are not passed;
    /// the session warns about each.
    fn record_build_script(
        &mut self,
        script: BuildScriptExecuted,
        roots: &LayoutRoots,
        triple: &str,
    ) {
        let package_id = script.package_id.unwrap_or_default();
        let side = script
            .out_dir
            .as_deref()
            .map(|dir| dir.canonicalize().unwrap_or_else(|_| dir.to_path_buf()))
            .and_then(|dir| roots.side_of(&dir));
        let apple = triple.contains("-apple-");
        for spec in script.linked_paths {
            let (kind, dir) = split_search_spec(&spec);
            let path = Path::new(dir);
            let reject = |why: &str| {
                format!(
                    "{package_id}: the build script's search path `{spec}` is not passed to \
                     fixtures: {why}"
                )
            };
            if kind == SearchKind::Crate {
                self.rejected_search_paths.push(reject(
                    "it is a Rust crate search path, and fixtures find Rust crates only in \
                     lihaaf's fixture dependency directory",
                ));
                continue;
            }
            if !path.is_absolute() {
                self.rejected_search_paths.push(reject(
                    "it is relative, and lihaaf cannot tell which directory it is relative to",
                ));
                continue;
            }
            let Some(side) = side else {
                self.rejected_search_paths.push(reject(
                    "the build script's output directory is outside the build, so lihaaf cannot \
                     tell whether the dylib or a proc macro links the package",
                ));
                continue;
            };
            let args = match kind {
                SearchKind::Native => vec![format!("native={dir}")],
                SearchKind::Framework => vec![format!("framework={dir}")],
                SearchKind::All if apple => {
                    vec![format!("native={dir}"), format!("framework={dir}")]
                }
                SearchKind::All | SearchKind::Crate => vec![format!("native={dir}")],
            };
            let canonical = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
            let loader_dir = roots.side_of(&canonical).is_some().then_some(canonical);
            self.native_paths.push(NativeSearchPath {
                package_id: package_id.clone(),
                args,
                side,
                loader_dir,
            });
        }
    }

    /// The choice the entry's `@<version>` made, when it has one and the
    /// graph holds other builds of the chosen library's crate that
    /// fixtures could use — with the entries, verified to resolve, that
    /// would choose each of those builds instead.
    fn version_selection(
        &self,
        request: &FixtureDependencyRequest<'_>,
        entry: &Entry<'_>,
        chosen: usize,
    ) -> Option<VersionSelection> {
        entry.spec.version.as_ref()?;
        let library = &self.libraries[chosen];
        let version = library.version()?;
        let others: Vec<usize> = self.unique_indexes(|other| {
            other.usable_by_fixtures()
                && other.crate_name == library.crate_name
                && other.path != library.path
                && other.version().is_some_and(|other| other != version)
        });
        let ordered = in_version_order(others.iter().map(|&i| &self.libraries[i]).collect());
        let mut other_versions: Vec<String> = Vec::new();
        for other in ordered {
            if let Some(other) = other.version()
                && !other_versions.iter().any(|known| known == other)
            {
                other_versions.push(other.to_string());
            }
        }
        let suggestions = self
            .verified_selectors(request, entry, &others)
            .into_iter()
            .map(|(_, selector)| selector)
            .collect();
        (!other_versions.is_empty()).then(|| {
            VersionSelection::new(
                entry.text.to_string(),
                version.to_string(),
                other_versions,
                suggestions,
            )
        })
    }

    /// For each library of `targets`, the shortest entry `<name>@<version>`
    /// — the version cut to `MAJOR`, `MAJOR.MINOR`, `MAJOR.MINOR.PATCH`,
    /// or written in full — that resolves through the same rules as `entry`
    /// (see [`Self::fixture_dependencies`]) to exactly that library, in
    /// version order. A library no version reaches (another build shares
    /// its version) has none. Every selector a message offers comes from
    /// here, so following the advice gives the build it names.
    fn verified_selectors(
        &self,
        request: &FixtureDependencyRequest<'_>,
        entry: &Entry<'_>,
        targets: &[usize],
    ) -> Vec<(usize, String)> {
        if entry.simulating {
            return Vec::new();
        }
        let mut ordered: Vec<usize> = targets.to_vec();
        ordered.sort_by_cached_key(|&index| {
            let library = &self.libraries[index];
            (
                version_precedence(library.version().unwrap_or("")),
                library.path.clone(),
            )
        });
        let mut found = Vec::new();
        for index in ordered {
            let target = &self.libraries[index];
            let Some(version) = target.version() else {
                continue;
            };
            let core = version.split(['-', '+']).next().unwrap_or(version);
            let parts: Vec<&str> = core.split('.').collect();
            let mut tries: Vec<String> = (1..=parts.len()).map(|n| parts[..n].join(".")).collect();
            let full = version.split('+').next().unwrap_or(version).to_string();
            if !tries.contains(&full) {
                tries.push(full);
            }
            for selector in tries {
                let text = format!("{}@{selector}", entry.spec.name);
                let Ok(spec) = CrateSpec::parse(&text) else {
                    continue;
                };
                let trial = Entry {
                    key: entry.key,
                    text: &text,
                    spec: &spec,
                    simulating: true,
                };
                if let Ok(Some((_, resolved))) = self.resolve_entry(request, &trial)
                    && self.libraries[resolved].path == target.path
                {
                    found.push((index, text));
                    break;
                }
            }
        }
        found
    }

    /// `"a@1" or "a@2"` for the verified selectors of `targets` (see
    /// [`Self::verified_selectors`]); `None` when no target has one.
    fn selector_examples(
        &self,
        request: &FixtureDependencyRequest<'_>,
        entry: &Entry<'_>,
        targets: &[usize],
    ) -> Option<String> {
        let examples: Vec<String> = self
            .verified_selectors(request, entry, targets)
            .into_iter()
            .map(|(_, selector)| format!("\"{selector}\""))
            .collect();
        (!examples.is_empty()).then(|| examples.join(" or "))
    }

    /// Resolve one entry to `(extern name, library index)`, or `None` for
    /// an entry naming the dylib crate. See [`Self::fixture_dependencies`].
    fn resolve_entry(
        &self,
        request: &FixtureDependencyRequest<'_>,
        entry: &Entry<'_>,
    ) -> Result<Option<(String, usize)>, Error> {
        let crate_name = entry.spec.crate_name();
        let named = request
            .declarations
            .map(|declarations| self.named_declarations(request, entry, declarations))
            .unwrap_or_default();

        // 0. The dylib crate, named by its package or library name: the
        //    managed dylib, which every fixture already receives under its
        //    library name.
        if self.names_primary(request, &crate_name) {
            return match named.first() {
                Some(declaration) => {
                    Err(self.primary_and_declaration_error(request, entry, declaration))
                }
                None => self.check_primary_version(request, entry).map(|()| None),
            };
        }

        // 1. A dependency the suite build compiles, named by its key or —
        //    for a renamed dependency — by its package name.
        if !named.is_empty() {
            return self.resolve_declared(request, entry, &named).map(Some);
        }
        if let Some(declarations) = request.declarations {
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
                    if !host_only.iter().any(|known| known.same_unit(library)) {
                        host_only.push(library);
                    }
                }
                Err(self.selection_error(request, entry, SelectionError::Missing { host_only }))
            }
            Err(error) => Err(self.selection_error(request, entry, error)),
        }
    }

    /// The declarations of the suite build `entry` names — by key, or by
    /// the package of a renamed dependency — in the first group that has
    /// any: a staged suite's `dev_deps` entry looks at the collected
    /// `[dev-dependencies]` first, every other entry at the dylib's
    /// `[dependencies]` first.
    fn named_declarations<'d>(
        &self,
        request: &FixtureDependencyRequest<'_>,
        entry: &Entry<'_>,
        declarations: &'d Declarations,
    ) -> Vec<LinkedDeclaration<'d>> {
        let crate_name = entry.spec.crate_name();
        let linked = declarations.linked();
        let groups = if entry.key == EntryKey::DevDeps && is_staged(request.suite) {
            [LinkGroup::Collected, LinkGroup::Dylib]
        } else {
            [LinkGroup::Dylib, LinkGroup::Collected]
        };
        for group in groups {
            let in_group = || linked.iter().copied().filter(move |d| d.group == group);
            let by_key: Vec<LinkedDeclaration<'d>> =
                in_group().filter(|d| d.dep.has_key(&crate_name)).collect();
            let named: Vec<LinkedDeclaration<'d>> = if by_key.is_empty() {
                in_group()
                    .filter(|d| d.dep.renames_package(&crate_name))
                    .collect()
            } else {
                by_key
            };
            if !named.is_empty() {
                return named;
            }
        }
        Vec::new()
    }

    /// Whether `crate_name` (rustc spelling) names the dylib crate: its
    /// package or its library.
    fn names_primary(&self, request: &FixtureDependencyRequest<'_>, crate_name: &str) -> bool {
        crate_name == request.dylib_crate.replace('-', "_")
            || self
                .primary
                .as_ref()
                .is_some_and(|primary| primary.lib_name == crate_name)
    }

    /// An entry naming the dylib crate passes nothing: the managed dylib
    /// already reaches every fixture. Its `@<version>` must still be the
    /// dylib's: a contradicting one asked for a build that is not there.
    fn check_primary_version(
        &self,
        request: &FixtureDependencyRequest<'_>,
        entry: &Entry<'_>,
    ) -> Result<(), Error> {
        let (Some(selector), Some(primary)) = (&entry.spec.version, &self.primary) else {
            return Ok(());
        };
        if selector.matches(&primary.version) {
            return Ok(());
        }
        Err(self.entry_error(
            request,
            entry,
            &format!(
                "it names the dylib crate at version {selector}, but `{package}` is {version}; \
                 fixtures always receive this build of it, as `{lib}`.",
                package = primary.package,
                version = primary.version,
                lib = primary.lib_name,
            ),
            &format!(
                "Fix: remove the entry — every fixture receives the dylib crate as `{lib}` — \
                 or, if it names a dependency rather than the dylib, list that dependency's key.",
                lib = primary.lib_name,
            ),
        ))
    }

    /// The `CONFIG_INVALID` error for an entry that names both the dylib
    /// crate and a declaration of the suite build (a dependency whose key
    /// is the dylib's package or library name): lihaaf cannot tell which
    /// crate the entry means.
    fn primary_and_declaration_error(
        &self,
        request: &FixtureDependencyRequest<'_>,
        entry: &Entry<'_>,
        declaration: &LinkedDeclaration<'_>,
    ) -> Error {
        let lib = self.primary.as_ref().map_or_else(
            || request.dylib_crate.replace('-', "_"),
            |p| p.lib_name.clone(),
        );
        self.entry_error(
            request,
            entry,
            &format!(
                "it names the dylib crate (package `{dylib}`, library `{lib}`), and also {label}, \
                 a different crate; fixtures receive the dylib crate as `{lib}` already.",
                dylib = request.dylib_crate,
                label = Self::declaration_label(declaration),
            ),
            &format!(
                "Fix: rename the dependency in Cargo.toml (its key is the name fixtures import) \
                 so it differs from `{dylib}` and `{lib}`, and list the new key; or remove the \
                 entry if fixtures only need the dylib crate.",
                dylib = request.dylib_crate,
            ),
        )
    }

    /// The `CONFIG_INVALID` error for an entry that resolves to a library
    /// under the dylib's name in fixtures (`--extern <lib>` is the managed
    /// dylib, so no other library may take it).
    fn reserved_name_error(
        &self,
        request: &FixtureDependencyRequest<'_>,
        entry: &Entry<'_>,
        chosen: usize,
    ) -> Error {
        let lib = self
            .primary
            .as_ref()
            .map_or("", |primary| primary.lib_name.as_str());
        self.entry_error(
            request,
            entry,
            &format!(
                "it resolves to {library}, which fixtures would receive as `{lib}` — the name of \
                 the dylib crate, which every fixture already receives.",
                library = describe_library(&self.libraries[chosen]),
            ),
            "Fix: rename the dependency in Cargo.toml so its key differs from the dylib's \
             library name, and list the new key; or remove the entry.",
        )
    }

    /// Whether the suite build compiles `declaration` — `None` when it
    /// does, else why not: an optional dependency the build's features
    /// leave off, or a dependency declared for a platform the build's
    /// target is not. Decided from what Cargo decides it from — the
    /// features Cargo reported it enabled for the dylib package, and the
    /// target configuration of the build (see [`crate::platform`]) —
    /// never from which libraries happen to be in the graph.
    ///
    /// # Errors
    ///
    /// Why that cannot be told: the platform cannot be read or matched,
    /// or Cargo reported no build of the dylib package to read features
    /// from.
    fn activation(
        &self,
        request: &FixtureDependencyRequest<'_>,
        declaration: &LinkedDeclaration<'_>,
    ) -> Result<Option<Inactive>, Uncertainty> {
        let dep = declaration.dep;
        if dep.optional {
            let enabled = match (declaration.group, &self.primary) {
                (LinkGroup::Dylib, Some(primary)) => declaration.declarer.optional_enabled(
                    &primary.features,
                    &request.suite.features,
                    dep.key(),
                ),
                (LinkGroup::Dylib, None) => {
                    return Err(Uncertainty::Activation(
                        "Cargo reported no build of the dylib package, whose features say \
                         whether the build turns the optional dependency on"
                            .to_string(),
                    ));
                }
                (LinkGroup::Collected, _) => {
                    return Err(Uncertainty::Activation(
                        "the collector declares it optional, and no feature of the collector's \
                         build says whether it is on"
                            .to_string(),
                    ));
                }
            };
            if !enabled {
                return Ok(Some(Inactive::Optional));
            }
        }
        if let Some(platform) = &dep.target
            && !request
                .target
                .applies(platform)
                .map_err(Uncertainty::Platform)?
        {
            return Ok(Some(Inactive::Platform));
        }
        Ok(None)
    }

    /// The edge from `declaration` to what Cargo built for it: whether
    /// the suite build compiles it (see [`Self::activation`]) and, when
    /// it does, the libraries fixtures can use of the package it resolved
    /// to — empty when Cargo built no library for it.
    ///
    /// A path dependency is its directory: the units built from it. A
    /// registry or git dependency is the package of its source the build's
    /// lockfile lists for the declaring package's build, told apart from
    /// the packages its other declarations of the same package resolved to
    /// (see [`feasible_resolutions`]): the patched package when a
    /// `[patch]` of the root manifest redirects the dependency, the
    /// replacement when a `[replace]` does, and never another build of the
    /// crate that something else depends on, nor another declaration's
    /// build from another source. When the lockfile leaves several of the
    /// declaring package's dependencies possible, the libraries of each are
    /// returned, and only an entry's `@<version>` can choose among them.
    ///
    /// # Errors
    ///
    /// Why lihaaf cannot tell whether the build compiles the declaration,
    /// or which package Cargo resolved it to: no lockfile, one that does
    /// not account for the declaring package's declarations, or a graph
    /// with two path packages of one name and version.
    fn declared_edge(
        &self,
        request: &FixtureDependencyRequest<'_>,
        declaration: &LinkedDeclaration<'_>,
    ) -> Result<Edge, Uncertainty> {
        if let Some(inactive) = self.activation(request, declaration)? {
            return Ok(Edge::Inactive(inactive));
        }
        let dep = declaration.dep;
        if let Some(path) = &dep.path {
            let declared = crate::declarations::canonical(path);
            return Ok(Edge::Active(self.unique_indexes(|library| {
                library.usable_by_fixtures()
                    && library.package_name() == Some(dep.package.as_str())
                    && library
                        .source_dir()
                        .is_some_and(|dir| crate::declarations::canonical(dir) == declared)
            })));
        }
        let lock = request.lock.ok_or_else(|| {
            Uncertainty::Lockfile(
                "no lockfile of the suite build was available to tell which package Cargo \
                 resolved it to"
                    .to_string(),
            )
        })?;
        let mut libraries: Vec<usize> = Vec::new();
        for resolution in feasible_resolutions(lock, declaration.built_by, dep)? {
            for index in
                self.locked_libraries(&resolution.locked.resolved, resolution.dirs.as_deref())?
            {
                if !libraries.contains(&index) {
                    libraries.push(index);
                }
            }
        }
        Ok(Edge::Active(libraries))
    }

    /// The libraries fixtures can use that Cargo built for the lockfile
    /// package `locked`: its name, version, and source — and, when `dirs`
    /// names directories (a path package a `[patch]` names), built from
    /// one of them. A path package's lockfile entry names no directory;
    /// Cargo writes one path package of a name and version per lockfile,
    /// so the graph's libraries of such a package come from one directory.
    ///
    /// # Errors
    ///
    /// The graph holds libraries of the path package from two
    /// directories: which one the lockfile means cannot be told.
    fn locked_libraries(
        &self,
        locked: &LockedPackage,
        dirs: Option<&[PathBuf]>,
    ) -> Result<Vec<usize>, Uncertainty> {
        let indexes = self.unique_indexes(|library| {
            library.usable_by_fixtures()
                && library.package_name() == Some(locked.name.as_str())
                && library.version() == Some(locked.version.as_str())
                && library
                    .source()
                    .is_some_and(|source| locked.has_source(source))
                && dirs.is_none_or(|dirs| {
                    library
                        .source_dir()
                        .is_some_and(|dir| dirs.contains(&crate::declarations::canonical(dir)))
                })
        });
        if locked.is_path() {
            let dirs: BTreeSet<PathBuf> = indexes
                .iter()
                .filter_map(|&index| {
                    self.libraries[index]
                        .source_dir()
                        .map(crate::declarations::canonical)
                })
                .collect();
            if dirs.len() > 1 {
                return Err(Uncertainty::Lockfile(format!(
                    "the build holds the path package `{}` {} from {} directories ({}), and the \
                     lockfile does not say which one it is",
                    locked.name,
                    locked.version,
                    dirs.len(),
                    dirs.iter()
                        .map(|dir| dir.display().to_string())
                        .collect::<Vec<_>>()
                        .join(", ")
                )));
            }
        }
        Ok(indexes)
    }

    /// The indexes of the libraries `keep` accepts, one per library: a
    /// unit reported twice — the same file, package, library, and side —
    /// is one library. Records of one file that disagree about what it is
    /// stay apart, so they can never stand for one build.
    fn unique_indexes(&self, keep: impl Fn(&LibraryArtifact) -> bool) -> Vec<usize> {
        let mut indexes: Vec<usize> = Vec::new();
        for (index, library) in self.libraries.iter().enumerate() {
            if keep(library)
                && !indexes
                    .iter()
                    .any(|&kept| self.libraries[kept].same_unit(library))
            {
                indexes.push(index);
            }
        }
        indexes
    }

    /// Resolve an entry that names the declarations `named` (all of one
    /// group, by key or by renamed package): the libraries of the ones the
    /// build compiles, filtered by the entry's `@<version>`, must be one
    /// library passed under one name — the key of a renamed dependency, the
    /// library name otherwise, as Cargo passes it to the declaring crate.
    fn resolve_declared(
        &self,
        request: &FixtureDependencyRequest<'_>,
        entry: &Entry<'_>,
        named: &[LinkedDeclaration<'_>],
    ) -> Result<(String, usize), Error> {
        let mut built: Vec<(&LinkedDeclaration<'_>, Vec<usize>)> = Vec::new();
        let mut inactive: Vec<(&LinkedDeclaration<'_>, Inactive)> = Vec::new();
        for declaration in named {
            match self
                .declared_edge(request, declaration)
                .map_err(|uncertainty| {
                    self.uncertain_declaration_error(request, entry, declaration, &uncertainty)
                })? {
                Edge::Inactive(cause) => inactive.push((declaration, cause)),
                Edge::Active(libraries) if libraries.is_empty() => {}
                Edge::Active(libraries) => built.push((declaration, libraries)),
            }
        }
        if built.is_empty() {
            return Err(self.unbuilt_declaration_error(request, entry, named, &inactive));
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

        // One unit reported twice is one library.
        let mut libraries: Vec<usize> = Vec::new();
        for &index in selected.iter().flat_map(|(_, libraries)| libraries) {
            if !libraries
                .iter()
                .any(|&kept| self.libraries[kept].same_unit(&self.libraries[index]))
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
        // Dropping the version helps only when the declaration then names
        // one build; otherwise the versions that do are the fix.
        let unversioned = CrateSpec {
            name: entry.spec.name.clone(),
            version: None,
        };
        let without_version = Entry {
            key: entry.key,
            text: &entry.spec.name,
            spec: &unversioned,
            simulating: true,
        };
        let all_built: Vec<usize> = built
            .iter()
            .flat_map(|(_, libraries)| libraries.iter().copied())
            .collect();
        let mut fix = if entry.simulating {
            String::new()
        } else if matches!(self.resolve_entry(request, &without_version), Ok(Some(_))) {
            format!(
                "Fix: drop the version (\"{}\"); the declaration already picks the build.",
                entry.spec.name
            )
        } else {
            match self.selector_examples(request, entry, &all_built) {
                Some(examples) => format!(
                    "Fix: name a version the declaration's builds have, for example {examples}."
                ),
                None => "Fix: the declaration's builds share a version, so no version tells \
                         them apart; list the key of the declaration whose build fixtures need."
                    .to_string(),
            }
        };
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
                // Offered only when listing that key alone resolves to
                // exactly the build with this version.
                let other_build = self.edge_libraries(request, &other);
                let matching: Vec<usize> = other_build
                    .iter()
                    .copied()
                    .filter(|&index| {
                        self.libraries[index]
                            .version()
                            .is_some_and(|version| selector.matches(version))
                    })
                    .collect();
                let resolves_alone = other_build.len() == 1;
                if matching.len() == 1 && resolves_alone {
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
        let fix = match self.selector_examples(request, entry, libraries) {
            Some(examples) => format!(
                "Fix: name the version Cargo resolved `{key}` to, for example {examples}.",
                key = declaration.dep.key(),
            ),
            None => format!(
                "Fix: the builds share a version, so no version tells them apart; give `{key}` a \
                 requirement only one of them meets.",
                key = declaration.dep.key(),
            ),
        };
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
            if version_ok && !matching.iter().any(|(_, kept)| kept.same_unit(library)) {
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

    /// The `CONFIG_INVALID` error for an entry naming `declaration` when
    /// lihaaf cannot tell which package Cargo resolved it to (`why`):
    /// guessing could hand fixtures another build of the crate.
    fn uncertain_declaration_error(
        &self,
        request: &FixtureDependencyRequest<'_>,
        entry: &Entry<'_>,
        declaration: &LinkedDeclaration<'_>,
        uncertainty: &Uncertainty,
    ) -> Error {
        let label = Self::declaration_label(declaration);
        let (cause, fix) = match uncertainty {
            Uncertainty::Lockfile(why) => (
                format!(
                    "lihaaf cannot tell which package Cargo resolved {label} to: {why}. Another \
                     build of the crate in the graph would be a guess."
                ),
                "Fix: run the build again so Cargo rewrites Cargo.lock (`cargo \
                 generate-lockfile` when it is missing), then run lihaaf again; if this \
                 persists, report it with the `--verbose` output."
                    .to_string(),
            ),
            Uncertainty::Redirect(why) => (
                format!(
                    "lihaaf cannot tell which package Cargo resolved {label} to: {why}. A package \
                     of another source is a declaration's only through a `[patch]` of its \
                     source, and passing one no declaration accounts for would be a guess."
                ),
                "Fix: lihaaf follows the `[patch]` tables of the workspace root's Cargo.toml, \
                 keyed `crates-io` or by the patched source's URL; move a `[patch]` from Cargo \
                 configuration (`.cargo/config.toml`, `--config`) there, and key one that names \
                 an alternate registry by the registry's index URL. Otherwise, run the build \
                 again so Cargo rewrites Cargo.lock."
                    .to_string(),
            ),
            Uncertainty::Platform(why) => (
                format!(
                    "lihaaf cannot tell whether the suite build compiles {label}, which is \
                     declared for a platform: {why}. A build of the crate the graph holds for \
                     another reason would be a guess."
                ),
                "Fix: write the platform as Cargo reads it (a target triple, or \
                 `cfg(...)`), or remove the entry; when the target's configuration could not \
                 be read, fix what `rustc --print cfg` reports."
                    .to_string(),
            ),
            Uncertainty::Activation(why) => (
                format!(
                    "lihaaf cannot tell whether the suite build compiles {label}, an optional \
                     dependency: {why}. A build of the crate the graph holds for another reason \
                     would be a guess."
                ),
                "Fix: remove the entry, or report this with the `--verbose` output.".to_string(),
            ),
        };
        self.entry_error(request, entry, &cause, &fix)
    }

    /// The libraries `declaration`'s edge reaches, for advice: empty for a
    /// declaration the build does not compile, or one whose edge cannot be
    /// established (advice never relies on a guess).
    fn edge_libraries(
        &self,
        request: &FixtureDependencyRequest<'_>,
        declaration: &LinkedDeclaration<'_>,
    ) -> Vec<usize> {
        match self.declared_edge(request, declaration) {
            Ok(Edge::Active(libraries)) => libraries,
            Ok(Edge::Inactive(_)) | Err(_) => Vec::new(),
        }
    }

    /// Whether `unit` is a build of the package `declaration` resolved to:
    /// built from its directory (a path declaration), or one of the
    /// packages the lockfile leaves possible for it (see
    /// [`feasible_resolutions`]) — never merely a package of its name.
    fn is_declared_unit(
        &self,
        request: &FixtureDependencyRequest<'_>,
        declaration: &LinkedDeclaration<'_>,
        unit: &UnlinkableUnit,
    ) -> bool {
        let dep = declaration.dep;
        let Some(id) = parse_package_id(&unit.package_id) else {
            return false;
        };
        let unit_dir = unit
            .manifest_path
            .as_deref()
            .and_then(Path::parent)
            .map(crate::declarations::canonical);
        if id.name != dep.package {
            return false;
        }
        if let Some(path) = &dep.path {
            return unit_dir == Some(crate::declarations::canonical(path));
        }
        let Some(lock) = request.lock else {
            return false;
        };
        feasible_resolutions(lock, declaration.built_by, dep).is_ok_and(|resolutions| {
            resolutions.iter().any(|resolution| {
                let resolved = &resolution.locked.resolved;
                resolved.name == id.name
                    && resolved.version == id.version
                    && resolved.has_source(id.source)
                    && resolution
                        .dirs
                        .as_ref()
                        .is_none_or(|dirs| unit_dir.as_ref().is_some_and(|dir| dirs.contains(dir)))
            })
        })
    }

    /// The `CONFIG_INVALID` error for an entry naming declarations of the
    /// suite build (see [`Declarations::linked`]) none of which reaches a
    /// library: `inactive` lists the ones the build does not compile, and
    /// why (see [`Self::activation`]) — an optional dependency the suite's
    /// features leave off, a dependency declared for another platform —
    /// and the others are compiled without a library a fixture can link.
    fn unbuilt_declaration_error(
        &self,
        request: &FixtureDependencyRequest<'_>,
        entry: &Entry<'_>,
        named: &[LinkedDeclaration<'_>],
        inactive: &[(&LinkedDeclaration<'_>, Inactive)],
    ) -> Error {
        let suite = request.suite;
        let optional = inactive
            .iter()
            .find(|(_, cause)| *cause == Inactive::Optional)
            .map(|(declaration, _)| *declaration);
        let platform = inactive
            .iter()
            .find(|(_, cause)| *cause == Inactive::Platform)
            .map(|(declaration, _)| *declaration);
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
                    suite_features = quoted_list(
                        &suite
                            .features
                            .iter()
                            .map(|feature| feature.as_str().to_string())
                            .collect::<Vec<_>>()
                    ),
                ),
                match dep.target.as_deref() {
                    None => format!(
                        "Fix: add the feature that enables `{key}` to suite \"{suite_name}\"'s \
                         `features`, or remove the entry.",
                        key = dep.key(),
                        suite_name = suite.name,
                    ),
                    Some(platform) => format!(
                        "Fix: add the feature that enables `{key}` to suite \"{suite_name}\"'s \
                         `features` and run the suite on a host matching `{platform}`, which \
                         `{key}` is declared for, or remove the entry.",
                        key = dep.key(),
                        suite_name = suite.name,
                    ),
                },
            )
        } else if let Some(declaration) = platform {
            (
                format!(
                    "`{key}` is declared in {table} of `{package}`, and Cargo did not build it \
                     for this host ({host}).",
                    key = declaration.dep.key(),
                    table = declaration.table(),
                    package = declaration.declarer.name,
                    host = request.target.triple(),
                ),
                "Fix: remove the entry, or run the suite on a host the dependency is declared \
                 for."
                    .to_string(),
            )
        } else {
            let declaration = &named[0];
            match self
                .unlinkable
                .iter()
                .find(|unit| self.is_declared_unit(request, declaration, unit))
                .map(|unit| &unit.crate_types)
            {
                Some(crate_types) => (
                    format!(
                        "{label} is {described}, and Cargo built its library only as \
                         {crate_types}, which a fixture cannot link: only `lib` / `rlib`, \
                         `dylib`, and `proc-macro` crate types produce Rust libraries.",
                        label = Self::declaration_label(declaration),
                        described = declaration.dep.describe(),
                        crate_types = quoted_list(crate_types),
                    ),
                    format!(
                        "Fix: add \"rlib\" to the [lib] crate-type of `{package}`, or remove the \
                         entry.",
                        package = declaration.dep.package,
                    ),
                ),
                None => (
                    format!(
                        "{label} is {described}, but Cargo built no library for it in this \
                         suite's build.",
                        label = Self::declaration_label(declaration),
                        described = declaration.dep.describe(),
                    ),
                    "Fix: check that the dependency has a library target, or remove the entry."
                        .to_string(),
                ),
            }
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
                format!(
                    "Fix: make `{name}` a dependency of `{dylib_crate}`; {collect}; or remove the \
                     entry.",
                    collect = self.collect_hint(request, entry),
                ),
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
                self.edge_libraries(request, declaration)
                    .iter()
                    .any(|&index| self.libraries[index].same_unit(library))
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
        if entry.simulating {
            return String::new();
        }
        // Each selector offered is checked to resolve to its build, among
        // every candidate — those sharing a version included — so none
        // still names several. A build none reaches is explained below.
        let indexes: Vec<usize> = libraries
            .iter()
            .filter_map(|library| self.libraries.iter().position(|l| l.same_unit(library)))
            .collect();
        let mut selected = self.verified_selectors(request, entry, &indexes);
        let tied: Vec<&LibraryArtifact> = libraries
            .iter()
            .copied()
            .filter(|library| {
                !selected
                    .iter()
                    .any(|(index, _)| self.libraries[*index].same_unit(library))
            })
            .collect();
        // The build a declaration of the suite build names comes first.
        selected
            .sort_by_key(|(index, _)| self.declaring(request, &self.libraries[*index]).is_none());
        let mut fix = String::new();
        if let Some((first, _)) = selected.first() {
            fix = format!(
                "Fix: name the version you mean, for example {}",
                selected
                    .iter()
                    .map(|(_, selector)| format!("\"{selector}\""))
                    .collect::<Vec<_>>()
                    .join(" or ")
            );
            if let Some(declaration) = self.declaring(request, &self.libraries[*first]) {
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
        // A suite that inherits dev_deps has no list of its own to add to:
        // adding to the top-level list would change every suite inheriting it.
        let list_it = if suite.inherited.dev_deps {
            "add it to the suite's own dev_deps together with the inherited entries it needs"
        } else {
            "list it in dev_deps"
        };
        let mut hint = format!(
            "for a crate only fixtures use, declare it in [dev-dependencies] of \
             `{configuration_package}`, {list_it}, and set build_targets = [\"tests\"] on \
             suite \"{suite_name}\"",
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
        let mut message = crate::error::ConfigDiagnostic::new(
            format!(
                "suite \"{suite_name}\": {key} entry \"{text}\" does not resolve: {cause}",
                suite_name = suite.name,
                text = entry.text,
            ),
            format!(
                "lihaaf passes every extern_crates / dev_deps entry to each fixture as an \
                 `--extern` flag. Without exactly one library to point at, fixtures that use \
                 `{crate_name}` would fail with crate-resolution or type errors instead of \
                 exercising `{dylib_crate}`, and `--bless` would record those errors as snapshots.",
                dylib_crate = request.dylib_crate,
            ),
            // Callers write the fix as a sentence starting `Fix: `.
            fix.strip_prefix("Fix: ").unwrap_or(fix),
        );
        if let EntryKey::DevDeps = entry.key {
            let note = only_dev_dep_note(suite, entry.text);
            if let Some(note) = note.strip_prefix("\nNote: ") {
                message = message.note(note);
            }
        }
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
            message = message.note(format!(
                "suite \"{suite_name}\" has no {key} of its own and inherits the top-level \
                 [package.metadata.lihaaf] list, which is where \"{text}\" comes from. If its \
                 fixtures do not use `{crate_name}`, {own_list}. Features are not inherited, so a \
                 crate the top-level features enable may be missing from a suite that sets none.",
                suite_name = suite.name,
                text = entry.text,
            ));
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
                message = message.note(format!(
                    "package `{package}` provides the library `{}`, which fixtures import as `{}`.",
                    library.crate_name, library.crate_name
                ));
            }
        }
        for rejected in self.rejected.iter().filter(|r| r.crate_name == crate_name) {
            message = message.note(format!(
                "Cargo reported {} for `{crate_name}`, but lihaaf could not use it: {}.",
                rejected.path.display(),
                rejected.reason
            ));
        }
        message.detail(SPELLING_HINT).into_error()
    }

    /// Recreate the request's fixture dependency directory with the
    /// managed dylib and every library's [`LibraryArtifact::fixture_files`]
    /// (see [`Self::fixture_dependencies`]). Returns the directory's path,
    /// the managed dylib's path in it, and per library the path of its
    /// `--extern` file inside it (`None` for a library with no file there,
    /// which only a host-side rlib can be — never a fixture's `--extern`).
    fn materialize(
        &self,
        request: &FixtureDependencyRequest<'_>,
        warnings: &mut Vec<String>,
    ) -> Result<(PathBuf, PathBuf, Vec<Option<PathBuf>>), Error> {
        let lihaaf_dir = request.lihaaf_dir;
        let dir_name = std::ffi::OsStr::new(request.dir_name);
        let dir_path = lihaaf_dir.path().join(dir_name);
        let io = |e: std::io::Error, context: &str, path: &Path| {
            Error::io(e, context.to_string(), Some(path.to_path_buf()))
        };
        // The previous run's directory goes only as lihaaf's own: one
        // without lihaaf's marker stops the session, whatever it holds.
        lihaaf_dir.remove_owned_dir(dir_name).map_err(|e| {
            Error::owned_dir(
                e,
                "removing the fixture dependency directory",
                dir_path.clone(),
            )
        })?;
        let dir = lihaaf_dir
            .create_owned_dir(dir_name)
            .map_err(|e| io(e, "creating the fixture dependency directory", &dir_path))?;

        // The managed dylib first: its name is then taken in the
        // filesystem's own terms before any library is placed.
        let primary = request.primary;
        let managed_dylib = managed_dylib_path(&dir_path, primary.cargo_path);
        let primary_name = managed_dylib.file_name().unwrap_or_default().to_os_string();
        if primary.symlink {
            dir.symlink(&primary_name, primary.cargo_path)
                .map_err(|e| io(e, "symlinking cargo dylib", &managed_dylib))?;
        } else {
            SourceFile::open(primary.cargo_path)
                .and_then(|source| dir.copy_new(&primary_name, &source))
                .map_err(|e| io(e, "copying cargo dylib to managed location", &managed_dylib))?;
        }

        // File name in the directory → the file it came from and the
        // library that placed it, so two different libraries can never
        // silently share a name.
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
                        dir: &dir_path,
                        name,
                        library,
                        holder,
                        dylib_crate: request.dylib_crate,
                    }
                    .into_error()
                };
                let destination = dir_path.join(name);
                if name == primary_name {
                    return Err(clash(Holder::ManagedDylib));
                }
                match placed.get(name) {
                    Some((source, _)) if source == file => {}
                    Some((_, other)) => {
                        return Err(clash(Holder::Library(&self.libraries[*other])));
                    }
                    None => {
                        let placement = SourceFile::open(file)
                            .map_err(PlaceError::Io)
                            .and_then(|source| dir.place_file(name, &source));
                        match placement {
                            Ok(Placement::Linked) => {}
                            Ok(Placement::Copied { link_error }) => {
                                copied += 1;
                                first_link_error.get_or_insert(link_error);
                            }
                            // The directory was just recreated, so the name
                            // is taken by a file placed under a name the
                            // filesystem considers equal (a case-insensitive
                            // filesystem) — never overwrite it.
                            Err(PlaceError::Taken) => {
                                return Err(clash(self.taken_holder(
                                    name,
                                    &primary_name,
                                    placed.iter().map(|(other, (_, index))| (other, *index)),
                                )));
                            }
                            Err(PlaceError::Io(error)) => {
                                return Err(io(
                                    error,
                                    &format!(
                                        "placing {} in the fixture dependency directory",
                                        file.display()
                                    ),
                                    &destination,
                                ));
                            }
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
                "suite \"{}\": could not hard-link {copied} libraries into {} \
                 (first error: {error}); copied them instead, which costs disk space and time \
                 on every run",
                request.suite.name,
                dir_path.display()
            ));
        }
        Ok((dir_path, managed_dylib, linked))
    }
}

impl DependencyArtifacts {
    /// Who holds `name` when the filesystem reports it taken in a freshly
    /// created directory although no placed name equals it: on a
    /// case-insensitive filesystem, the managed dylib (`primary_name`) or a
    /// library placed under a name equal to `name` but for letter case.
    fn taken_holder<'a, 'n>(
        &'a self,
        name: &std::ffi::OsStr,
        primary_name: &std::ffi::OsStr,
        placed: impl IntoIterator<Item = (&'n std::ffi::OsString, usize)>,
    ) -> Holder<'a> {
        let folded = |other: &std::ffi::OsStr| other.to_string_lossy().to_lowercase();
        let wanted = folded(name);
        if folded(primary_name) == wanted {
            return Holder::ManagedDylib;
        }
        placed
            .into_iter()
            .find(|(other, _)| folded(other) == wanted)
            .map_or(Holder::Unknown, |(_, index)| {
                Holder::Library(&self.libraries[index])
            })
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

/// The `CONFIG_INVALID` error for an `extern_crates` / `dev_deps` entry
/// (of the key `key`, in suite `suite`) that is not a crate name with an
/// optional `@<version>`; `reason` says what is wrong with it.
pub(crate) fn crate_entry_error(suite: &str, key: &str, entry: &str, reason: &str) -> Error {
    crate::error::ConfigDiagnostic::new(
        format!(
            "suite \"{suite}\": {key} entry \"{entry}\" is not a crate name with an optional \
             `@<version>`: {reason}."
        ),
        "lihaaf resolves each entry to one library Cargo built for the suite and passes it to \
         fixtures as an `--extern` flag; the optional version picks one of several versions of a \
         crate.",
        "write the entry as the dependency's key or the crate's name (ASCII letters, digits, `-`, \
         `_`, starting with a letter or `_`), optionally followed by `@` and MAJOR, MAJOR.MINOR, \
         MAJOR.MINOR.PATCH, or MAJOR.MINOR.PATCH-PRE — for example \"serde\" or \
         \"rand_core@0.6\".",
    )
    .into_error()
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
        crate::error::ConfigDiagnostic::new(
            claim,
            "fixtures find every library through that one directory; one of the two would be \
             hidden, and rustc would load the wrong crate.",
            fix.strip_prefix("Fix: ").unwrap_or(&fix),
        )
        .into_error()
    }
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
pub(crate) struct PackageIdParts<'a> {
    /// The package name.
    pub(crate) name: &'a str,
    /// The package version.
    pub(crate) version: &'a str,
    /// The source, in the spelling `cargo metadata` uses for a
    /// dependency's `source` (`registry+https://...`, `git+https://...`,
    /// `path+file:///...`), without a git revision.
    pub(crate) source: &'a str,
}

/// Split a Cargo package id into its name, version, and source.
///
/// Handles the package-id-spec form Cargo emits since 1.77
/// (`<source>#<name>@<version>`, or `<source>#<version>` when the name
/// equals the source's last path segment) and the earlier
/// `<name> <version> (<source>)` form, whose git sources carry the
/// revision after `#`.
pub(crate) fn parse_package_id(package_id: &str) -> Option<PackageIdParts<'_>> {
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

/// The name of a suite's fixture dependency directory in
/// `<workspace_target>/lihaaf/`: `deps` for the default suite,
/// `deps-<suite>` for named suites (mirroring the manifest naming). It
/// lives beside the manifest rather than in the per-session temp
/// directory so a `--verbose` rustc command line stays re-runnable after
/// the session ends; the next session recreates it.
pub fn fixture_dependency_dir_name(suite_name: &str) -> String {
    if suite_name == crate::config::DEFAULT_SUITE_NAME {
        "deps".to_string()
    } else {
        format!("deps-{suite_name}")
    }
}

/// Parameters needed to build the dylib.
#[derive(Debug, Clone)]
pub struct BuildParams<'a> {
    /// `dylib_crate` from the metadata.
    pub crate_name: &'a str,
    /// The suite's `features`, one `--features` value each.
    pub features: &'a [crate::config::Feature],
    /// Path to the consumer's `Cargo.toml`.
    pub manifest_path: &'a Path,
    /// Where to put the lihaaf-private target directory. Caller chooses;
    /// session uses `<workspace_target>/lihaaf-build`.
    pub target_dir: &'a Path,
    /// Captured rustc identity: its host triple is the `--target` of the
    /// build.
    pub toolchain: &'a Toolchain,
    /// The build's compiler flags (resolved once per session).
    pub rustflags: &'a crate::cargo_probe::SuiteRustflags,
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
/// `--target` and the pinned build directory.
pub(crate) fn apply_layout(cmd: &mut Command, layout: &BuildLayout) {
    cmd.arg("--target").arg(layout.triple());
    cmd.env("CARGO_BUILD_BUILD_DIR", layout.build_dir());
}

/// Build the consumer crate as a release-mode dylib.
///
/// Returns the path of the cargo-emitted artifact in the dedicated
/// lihaaf target dir and the dependency graph of the build. The caller
/// copies (or symlinks) the artifact into the suite's fixture dependency
/// directory (see [`managed_dylib_path`]).
///
/// `params.target_dir` must be the suite's build directory as lihaaf's own
/// (the session opens or creates it with its marker first): this function
/// creates no directory of its own, so it never makes one without the
/// marker.
///
/// # Errors
///
/// [`Outcome::DylibBuildFailed`] when Cargo fails, [`Error::SubprocessSpawn`]
/// when it cannot be run, and the errors of [`parse_build_output`].
pub fn build(params: &BuildParams<'_>) -> Result<BuildOutput, Error> {
    let layout = BuildLayout::new(params.target_dir, &params.toolchain.host);

    // Compose the cargo invocation. `cargo rustc` is the subcommand
    // because it's the only one whose `--crate-type=dylib` overrides
    // `[lib]` without modifying the consumer's Cargo.toml.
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
    apply_layout(&mut cmd, &layout);

    for feature in params.features {
        cmd.arg("--features").arg(feature.as_str());
    }

    // `-C prefer-dynamic` makes the dylib share the dynamically linked
    // standard library of the fixtures that link it. The flags are part of cargo's
    // fingerprint hash; a dedicated target dir avoids thrashing the
    // adopter's normal `cargo build` cache.
    params.rustflags.apply(&mut cmd);

    // The invocation for diagnostics, rendered from the command itself so
    // the adopter can paste it into a shell.
    let invocation = crate::command_line::render(&cmd);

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
    /// The features Cargo enabled for the unit.
    #[serde(default)]
    features: Vec<String>,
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
    // Cargo's message stream is the record of every unit and search path;
    // a line lihaaf cannot read could be one of them, so it is an error,
    // never skipped.
    let unreadable = |line: &str, error: serde_json::Error| Error::JsonParse {
        context: format!("Cargo's build messages from `{invocation}`"),
        message: format!("{error} in the line {line:?}"),
    };
    for line in stdout.lines() {
        if line.trim().is_empty() {
            continue;
        }
        let message =
            serde_json::from_str::<MessageReason>(line).map_err(|e| unreadable(line, e))?;
        if message.reason == "build-script-executed" {
            let script = serde_json::from_str::<BuildScriptExecuted>(line)
                .map_err(|e| unreadable(line, e))?;
            dependencies.record_build_script(script, &roots, layout.triple());
            continue;
        }
        if message.reason != "compiler-artifact" {
            continue;
        }
        let artifact =
            serde_json::from_str::<CompilerArtifact>(line).map_err(|e| unreadable(line, e))?;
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
    dependencies.primary = Some(PrimaryUnit {
        lib_name: dylib_lib_name.clone(),
        package: crate_name.to_string(),
        version: primary
            .package_id
            .as_deref()
            .and_then(package_name_and_version)
            .map(|(_, version)| version.to_string())
            .unwrap_or_default(),
        features: primary.features.clone(),
    });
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
/// [`fixture_dependency_dir_name`]), under Cargo's file name. A library that
/// depends on the dylib crate finds this copy there.
pub fn managed_dylib_path(dependency_dir: &Path, cargo_dylib: &Path) -> PathBuf {
    match cargo_dylib.file_name() {
        Some(name) => dependency_dir.join(name),
        // Cargo always reports a file; keep a deterministic name anyway.
        None => dependency_dir.join(format!("libdylib.{}", dylib_extensions()[0])),
    }
}

/// The name of a suite's Cargo target directory in `<workspace_target>/`.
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
pub fn build_dir_name(suite_name: &str) -> String {
    if suite_name == crate::config::DEFAULT_SUITE_NAME {
        "lihaaf-build".to_string()
    } else {
        format!("lihaaf-build-{suite_name}")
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
            let (lihaaf_dir, primary) = request_dirs(dir, managed_file_name);
            self.fixture_dependencies(&FixtureDependencyRequest {
                dylib_crate,
                suite,
                declarations: None,
                lock: None,
                target: &crate::platform::TargetPlatform::linux_for_tests(),
                host_lib_dir: Path::new("/r/lib/rustlib/x86_64-unknown-linux-gnu/lib"),
                inherited_loader_path: None,
                lihaaf_dir: &lihaaf_dir,
                dir_name: dir.file_name().unwrap().to_str().unwrap(),
                primary: PrimaryDylib {
                    cargo_path: &primary,
                    symlink: false,
                },
            })
        }
    }

    /// For a fixture dependency directory `dir`: its opened parent, and a
    /// stand-in for Cargo's dylib named `managed_file_name`, written
    /// outside `dir`.
    fn request_dirs(dir: &Path, managed_file_name: &std::ffi::OsStr) -> (ManagedDir, PathBuf) {
        let parent = dir.parent().unwrap();
        let source = parent.join("cargo-dylib-stand-in");
        std::fs::create_dir_all(&source).unwrap();
        let primary = source.join(managed_file_name);
        std::fs::write(&primary, b"managed dylib").unwrap();
        (ManagedDir::open_root(parent).unwrap(), primary)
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
        // Cargo reports a path package's manifest beside its id.
        let manifest_path = package_id
            .strip_prefix("path+file://")
            .and_then(|rest| rest.split_once('#'))
            .map(|(dir, _)| format!("{dir}/Cargo.toml"));
        json!({
            "reason": "compiler-artifact",
            "package_id": package_id,
            "manifest_path": manifest_path,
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

    /// The message of a `CONFIG_INVALID` error, which must say why and
    /// how to fix it.
    #[track_caller]
    fn config_invalid_message(err: Error) -> String {
        match err {
            Error::Session(Outcome::ConfigInvalid { message }) => {
                crate::error::assert_config_diagnostic(&message);
                message
            }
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
        // `leaf`, and nothing of Cargo's copy of the dylib but the managed
        // dylib itself.
        assert_eq!(
            dir_entries(&dir),
            BTreeSet::from([
                name(&graph.target_leaf),
                name(&graph.macros),
                managed_name().to_os_string(),
            ])
        );
        assert_eq!(
            std::fs::read(dir.join(name(&graph.target_leaf))).unwrap(),
            std::fs::read(&graph.target_leaf).unwrap()
        );
    }

    /// File names in `dir`, a fixture dependency directory, but the
    /// ownership marker every one of them holds (asserted here).
    fn dir_entries(dir: &Path) -> BTreeSet<std::ffi::OsString> {
        let marker = std::ffi::OsStr::new(crate::managed_fs::OWNERSHIP_MARKER);
        let mut names: BTreeSet<std::ffi::OsString> = std::fs::read_dir(dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        assert!(names.remove(marker), "{} holds no marker", dir.display());
        names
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
        // The staged route is offered too.
        assert!(
            message.contains("list it in dev_deps, and set build_targets = [\"tests\"]"),
            "{message}"
        );

        // A named suite that inherits dev_deps has no list of its own.
        let mut inheriting = suite(&["consumer"], &["syn"]);
        inheriting.name = "named".into();
        inheriting.inherited.dev_deps = true;
        let message = config_invalid_message(
            deps.resolve(
                "consumer",
                &inheriting,
                &tmp.path().join("fixture-deps"),
                managed_name(),
            )
            .unwrap_err(),
        );
        assert!(
            message.contains(
                "add it to the suite's own dev_deps together with the inherited entries it needs"
            ),
            "{message}"
        );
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
                managed_name().to_os_string(),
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
        // The suggestion is the shortest entry that resolves to the other
        // build, spelled as the entry spells the crate.
        for (entry, expected, version, other, suggestion) in [
            ("rand_core@0.6", &old, "0.6.4", "0.10.1", "rand_core@0.10"),
            ("rand_core@0.6.4", &old, "0.6.4", "0.10.1", "rand_core@0.10"),
            ("rand_core@0.10", &new, "0.10.1", "0.6.4", "rand_core@0.6"),
            ("rand-core@0.10.1", &new, "0.10.1", "0.6.4", "rand-core@0.6"),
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
                        vec![suggestion.into()],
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

    /// Every selector a message offers resolves to the build it names:
    /// with two builds of `1.0.0` from different sources and one of
    /// `1.1.0`, `x@1` would match all three — the offer is `x@1.1`, and the
    /// two `1.0.0` builds, which no version tells apart, are explained
    /// instead. A pre-release needs its full version.
    #[test]
    fn offered_selectors_are_checked_to_resolve() {
        let tmp = tempfile::tempdir().unwrap();
        let deps = synthetic_graph(
            tmp.path(),
            &[
                UnitSpec {
                    id: &format!("{CRATES_IO}#x@1.0.0"),
                    name: "x",
                    dir: "/r/x-1.0.0",
                },
                UnitSpec {
                    id: "git+https://example.com/x#x@1.0.0",
                    name: "x",
                    dir: "/g/x",
                },
                UnitSpec {
                    id: &format!("{CRATES_IO}#x@1.1.0"),
                    name: "x",
                    dir: "/r/x-1.1.0",
                },
                UnitSpec {
                    id: &format!("{CRATES_IO}#x@2.0.0-rc.1"),
                    name: "x",
                    dir: "/r/x-2.0.0-rc.1",
                },
            ],
        );
        let dir = tmp.path().join("fixture-deps");
        let message = config_invalid_message(
            deps.resolve(
                "consumer",
                &suite(&["consumer"], &["x"]),
                &dir,
                managed_name(),
            )
            .unwrap_err(),
        );
        assert!(
            message.contains("for example \"x@1.1\" or \"x@2.0.0-rc.1\"."),
            "{message}"
        );
        assert!(!message.contains("\"x@1\""), "{message}");
        assert!(
            message.contains("share a version but come from different sources"),
            "{message}"
        );
        // Each offered entry does resolve to one build.
        for offered in ["x@1.1", "x@2.0.0-rc.1"] {
            deps.resolve(
                "consumer",
                &suite(&["consumer"], &[offered]),
                &dir,
                managed_name(),
            )
            .unwrap_or_else(|e| panic!("{offered}: {e}"));
        }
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
                lock: None,
                target: &crate::platform::TargetPlatform::linux_for_tests(),
                host_lib_dir: Path::new("/r/lib/rustlib/x86_64-unknown-linux-gnu/lib"),
                inherited_loader_path: None,
                lihaaf_dir: &request_dirs(&tmp.path().join("fixture-deps"), managed_name()).0,
                dir_name: "fixture-deps",
                primary: PrimaryDylib {
                    cargo_path: &request_dirs(&tmp.path().join("fixture-deps"), managed_name()).1,
                    symlink: false,
                },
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
        let target_native = format!("native={}", target_out.display());
        let stdout = [
            script_line(
                "registry+https://example.org#z-sys@1.0.0",
                Some(&target_out),
                &[target_native.clone(), "/usr/lib/z".to_string()],
            ),
            script_line(
                "registry+https://example.org#a-sys@1.0.0",
                Some(&target_out),
                &["framework=/opt/a".to_string(), target_native.clone()],
            ),
            script_line(
                "registry+https://example.org#m-sys@1.0.0",
                Some(&host_out),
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
        // An unqualified path searches for crates too; fixtures receive it
        // as a native-only search path.
        assert_eq!(
            search_paths,
            [
                "framework=/opt/a".to_string(),
                target_native.clone(),
                "native=/usr/lib/z".to_string(),
            ]
        );
        assert_eq!(
            library_dirs,
            [
                target_out.canonicalize().unwrap(),
                host_out.canonicalize().unwrap(),
            ]
        );
        assert!(built.dependencies.rejected_search_paths.is_empty());
    }

    /// A `build-script-executed` line with the given output directory and
    /// `linked_paths`.
    fn script_line(package_id: &str, out_dir: Option<&Path>, paths: &[String]) -> String {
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
    }

    /// Fixtures find Rust crates only in the fixture dependency directory:
    /// a build script's Rust-crate search path (`dependency=`, `crate=`) is
    /// never passed, `all=` becomes native-only, and a relative path or a
    /// script lihaaf cannot place on a side is not passed either — each
    /// with a warning naming it.
    #[test]
    fn build_script_search_paths_never_add_a_crate_search_path() {
        let tmp = tempfile::tempdir().unwrap();
        let target_dir = tmp.path().join("lihaaf-build");
        let layout = BuildLayout::new(&target_dir, TRIPLE);
        let target_out = target_dir.join(format!("build/{TRIPLE}/release/build/z-sys/1/out"));
        std::fs::create_dir_all(&target_out).unwrap();
        let dylib = target_dir.join(format!("{TRIPLE}/release/libconsumer.so"));
        let outside = tmp.path().join("elsewhere/out");
        let stdout = [
            script_line(
                "registry+https://example.org#z-sys@1.0.0",
                Some(&target_out),
                &[
                    "dependency=/stale/deps".to_string(),
                    "crate=/stale/crates".to_string(),
                    "all=/opt/all".to_string(),
                    "native=relative/lib".to_string(),
                ],
            ),
            script_line(
                "registry+https://example.org#o-sys@1.0.0",
                Some(&outside),
                &["native=/opt/o".to_string()],
            ),
            script_line(
                "registry+https://example.org#n-sys@1.0.0",
                None,
                &["native=/opt/n".to_string()],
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
        let (search_paths, _) = built.dependencies.native_search();
        assert_eq!(search_paths, ["native=/opt/all".to_string()]);
        let rejected = &built.dependencies.rejected_search_paths;
        assert_eq!(rejected.len(), 5, "{rejected:#?}");
        for (spec, why) in [
            ("`dependency=/stale/deps`", "a Rust crate search path"),
            ("`crate=/stale/crates`", "a Rust crate search path"),
            ("`native=relative/lib`", "it is relative"),
            ("`native=/opt/o`", "outside the build"),
            ("`native=/opt/n`", "outside the build"),
        ] {
            assert!(
                rejected
                    .iter()
                    .any(|line| line.contains(spec) && line.contains(why)),
                "{spec}: {rejected:#?}"
            );
        }
        // On an Apple host an `all=` path keeps framework search too.
        let apple = BuildLayout::new(&target_dir, "aarch64-apple-darwin");
        let apple_out = target_dir.join("build/aarch64-apple-darwin/release/build/z/1/out");
        std::fs::create_dir_all(&apple_out).unwrap();
        let mut deps = DependencyArtifacts::default();
        deps.record_build_script(
            serde_json::from_str(&script_line(
                "registry+https://example.org#z-sys@1.0.0",
                Some(&apple_out),
                &["/opt/all".to_string()],
            ))
            .unwrap(),
            &apple.roots(),
            apple.triple(),
        );
        assert_eq!(
            deps.native_search().0,
            [
                "native=/opt/all".to_string(),
                "framework=/opt/all".to_string()
            ]
        );
    }

    /// Cargo's messages are the record of every unit and search path: a
    /// line lihaaf cannot read is an error, never skipped.
    #[test]
    fn a_cargo_message_lihaaf_cannot_read_is_an_error() {
        let layout = BuildLayout::new(Path::new("/t/lihaaf-build"), TRIPLE);
        for line in [
            "not json at all",
            r#"{"reason":"build-script-executed","linked_paths":"native=/x"}"#,
            r#"{"reason":"compiler-artifact","target":{"name":"x"}}"#,
        ] {
            match parse_build_output(line, "consumer", "cargo rustc".into(), &layout) {
                Err(Error::JsonParse { context, message }) => {
                    assert!(context.contains("cargo rustc"), "{context}");
                    assert!(message.contains("in the line"), "{message}");
                }
                other => panic!("{line}: expected JsonParse, got {other:?}"),
            }
        }
        // Messages lihaaf does not read, and blank lines, are fine.
        let skipped = "\n{\"reason\":\"build-finished\",\"success\":true}\n";
        assert!(matches!(
            parse_build_output(skipped, "consumer", String::new(), &layout),
            Err(Error::Session(Outcome::DylibNotFound { .. }))
        ));
    }

    /// One unit's files lie on one side; a unit reported on both is not
    /// placed on either.
    #[test]
    fn a_unit_whose_files_lie_on_both_sides_is_rejected() {
        let tmp = tempfile::tempdir().unwrap();
        let layout = BuildLayout::new(&tmp.path().join("lihaaf-build"), TRIPLE);
        let rlib = touch(
            layout
                .build_dir()
                .join(TRIPLE)
                .join("release/deps/libtwo-1.rlib"),
        );
        let dylib = touch(
            layout
                .build_dir()
                .join("release/deps")
                .join(format!("libtwo-1.{}", dylib_extensions()[0])),
        );
        let mut deps = DependencyArtifacts::default();
        deps.record_unit(
            serde_json::from_str(&artifact_line(
                "path+file:///w/two#0.1.0",
                "two",
                &["rlib", "dylib"],
                &[rlib, dylib],
            ))
            .unwrap(),
            &layout.roots(),
        );
        assert!(deps.libraries.is_empty());
        assert!(
            deps.rejected
                .iter()
                .any(|r| r.reason.contains("other side of the build")),
            "{:?}",
            deps.rejected
        );
    }

    /// The loader path is the dependency directory, the build's native
    /// directories, the host's standard library, then the session's own
    /// entries — and a directory that cannot be part of a search path is
    /// CONFIG_INVALID, not dropped in favor of the inherited value.
    #[test]
    fn the_loader_path_is_ordered_and_joined_or_rejected() {
        let joined = loader_path(
            Path::new("/t/lihaaf/deps"),
            &[PathBuf::from("/t/build/z/out")],
            Path::new("/r/lib/rustlib/x/lib"),
            Some(std::ffi::OsStr::new("/home/u/lib:/opt/lib")),
        )
        .unwrap();
        assert_eq!(
            std::env::split_paths(&joined).collect::<Vec<_>>(),
            [
                PathBuf::from("/t/lihaaf/deps"),
                PathBuf::from("/t/build/z/out"),
                PathBuf::from("/r/lib/rustlib/x/lib"),
                PathBuf::from("/home/u/lib"),
                PathBuf::from("/opt/lib"),
            ]
        );
        #[cfg(unix)]
        {
            let message = config_invalid_message(
                loader_path(
                    Path::new("/t/odd:dir/lihaaf/deps"),
                    &[],
                    Path::new("/r/lib/rustlib/x/lib"),
                    None,
                )
                .unwrap_err(),
            );
            assert!(message.contains("(/t/odd:dir/lihaaf/deps)"), "{message}");
            assert!(
                message.contains("\nFix: move the target directory"),
                "{message}"
            );
        }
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
        assert_eq!(fixture_dependency_dir_name("spatial"), "deps-spatial");
        let dir = Path::new("/p/target/lihaaf/deps-spatial");
        assert_eq!(
            managed_dylib_path(dir, Path::new("/p/b/x86_64/release/libconsumer.so")),
            PathBuf::from("/p/target/lihaaf/deps-spatial/libconsumer.so")
        );
        assert_eq!(
            fixture_dependency_dir_name(crate::config::DEFAULT_SUITE_NAME),
            "deps"
        );
    }

    /// On a case-insensitive filesystem a library whose file name differs
    /// from the managed dylib's only in case finds the name taken: the
    /// managed dylib is placed first, so the clash names it.
    #[test]
    fn a_name_taken_up_to_case_is_attributed_to_its_holder() {
        let tmp = tempfile::tempdir().unwrap();
        let (deps, _, _) = mixed_graph(tmp.path());
        let primary = std::ffi::OsStr::new("libConsumer.so");
        assert!(matches!(
            deps.taken_holder(std::ffi::OsStr::new("libconsumer.so"), primary, []),
            Holder::ManagedDylib
        ));
        let placed = std::ffi::OsString::from("libLeaf-1.rlib");
        match deps.taken_holder(
            std::ffi::OsStr::new("libleaf-1.rlib"),
            primary,
            [(&placed, 0)],
        ) {
            Holder::Library(library) => {
                assert_eq!(library.crate_name, deps.libraries[0].crate_name)
            }
            _ => panic!("expected the placed library"),
        }
        assert!(matches!(
            deps.taken_holder(std::ffi::OsStr::new("libother.rlib"), primary, []),
            Holder::Unknown
        ));
    }

    /// The managed dylib is placed from a regular file only: Cargo's file
    /// replaced by a symbolic link is refused rather than followed. With
    /// `--use-symlink` the managed dylib is a link to Cargo's file.
    #[cfg(unix)]
    #[test]
    fn the_managed_dylib_is_placed_from_a_regular_file() {
        let tmp = tempfile::tempdir().unwrap();
        let (deps, _, _) = mixed_graph(tmp.path());
        let lihaaf = tmp.path().join("lihaaf");
        std::fs::create_dir_all(&lihaaf).unwrap();
        let lihaaf_dir = ManagedDir::open_root(&lihaaf).unwrap();
        let outside = tempfile::tempdir().unwrap();
        std::fs::write(outside.path().join("libconsumer.so"), b"elsewhere").unwrap();
        let linked = tmp.path().join("cargo/libconsumer.so");
        std::fs::create_dir_all(linked.parent().unwrap()).unwrap();
        std::os::unix::fs::symlink(outside.path().join("libconsumer.so"), &linked).unwrap();
        let request = |cargo_path: &Path, symlink: bool| {
            deps.fixture_dependencies(&FixtureDependencyRequest {
                dylib_crate: "consumer",
                suite: &suite(&["consumer"], &[]),
                declarations: None,
                lock: None,
                target: &crate::platform::TargetPlatform::linux_for_tests(),
                host_lib_dir: Path::new("/r/lib/rustlib/x86_64-unknown-linux-gnu/lib"),
                inherited_loader_path: None,
                lihaaf_dir: &lihaaf_dir,
                dir_name: "deps",
                primary: PrimaryDylib {
                    cargo_path,
                    symlink,
                },
            })
        };
        let error = request(&linked, false).unwrap_err().to_string();
        assert!(error.contains("not a regular file"), "{error}");

        let regular = tmp.path().join("cargo/libreal.so");
        std::fs::write(&regular, b"dylib bytes").unwrap();
        let copied = request(&regular, false).unwrap();
        assert_eq!(copied.managed_dylib, lihaaf.join("deps/libreal.so"));
        assert_eq!(
            std::fs::read(&copied.managed_dylib).unwrap(),
            b"dylib bytes"
        );
        assert!(
            !copied
                .managed_dylib
                .symlink_metadata()
                .unwrap()
                .is_symlink()
        );

        let symlinked = request(&regular, true).unwrap();
        assert_eq!(
            std::fs::read_link(&symlinked.managed_dylib).unwrap(),
            regular
        );
    }

    #[test]
    fn build_dir_for_default_suite_uses_default_name() {
        // Single-suite adopters hash against the unsuffixed cargo target
        // dir for cache-key stability.
        assert_eq!(
            build_dir_name(crate::config::DEFAULT_SUITE_NAME),
            "lihaaf-build"
        );
    }

    #[test]
    fn build_dir_for_named_suite_includes_name() {
        assert_eq!(build_dir_name("spatial"), "lihaaf-build-spatial");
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
        apply_layout(&mut cmd, &layout);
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
        assert_eq!(
            crate::command_line::render(&cmd),
            format!("CARGO_BUILD_BUILD_DIR=/p/target/lihaaf-build/build cargo --target {TRIPLE}")
        );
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
        // A leftover from an earlier session, in the directory that
        // session created, must not survive.
        std::fs::create_dir_all(dir.parent().unwrap()).unwrap();
        ManagedDir::open_root(dir.parent().unwrap())
            .unwrap()
            .create_owned_dir(std::ffi::OsStr::new("deps"))
            .unwrap();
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
                managed_name().to_os_string(),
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
            BTreeSet::from([
                std::ffi::OsString::from(format!("libhelper_macros-2.{ext}")),
                managed,
            ])
        );
    }

    #[test]
    fn excluded_packages_are_dropped_from_the_graph() {
        let tmp = tempfile::tempdir().unwrap();
        let (mut deps, _, _) = mixed_graph(tmp.path());
        let common = deps
            .libraries
            .iter()
            .find(|library| library.package_name() == Some("common"))
            .and_then(|library| library.manifest_path.clone())
            .expect("the graph reports common's manifest");
        deps.exclude_manifest(&common);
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

    fn declared(package: &str, rename: Option<&str>, kind: DependencyKind) -> DeclaredDependency {
        DeclaredDependency {
            package: package.into(),
            rename: rename.map(str::to_string),
            kind,
            target: None,
            optional: false,
            req: crate::declarations::Requirement::Any,
            source: None,
            // A path dependency at `/w/<package>`, where the synthetic
            // graphs put the package of that name.
            path: Some(PathBuf::from(format!("/w/{package}"))),
        }
    }

    /// Declarations of a `consumer` package that is both the dylib and
    /// the package holding the configuration.
    fn consumer_declarations(dependencies: Vec<DeclaredDependency>) -> Declarations {
        Declarations {
            dylib: Some(PackageDeclarations {
                name: "consumer".into(),
                version: "0.1.0".into(),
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

    /// The lockfile of a build in which `consumer` 0.1.0 depends on `deps`
    /// (lockfile dependency strings) and the lockfile lists `packages`
    /// (`(name, version, source)`) besides it.
    fn consumer_lock(deps: &[&str], packages: &[(&str, &str, Option<&str>)]) -> BuildLock {
        let mut text = format!(
            "version = 4\n\n[[package]]\nname = \"consumer\"\nversion = \"0.1.0\"\n\
             dependencies = [{}]\n",
            deps.iter()
                .map(|dep| format!("\"{dep}\""))
                .collect::<Vec<_>>()
                .join(", ")
        );
        for (name, version, source) in packages {
            text.push_str(&format!(
                "\n[[package]]\nname = \"{name}\"\nversion = \"{version}\"\n"
            ));
            if let Some(source) = source {
                text.push_str(&format!("source = \"{source}\"\n"));
            }
        }
        BuildLock::from_text(Path::new("/w/Cargo.lock"), &text)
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
        resolve_with_lock(deps, suite, declarations, None, dir)
    }

    /// [`resolve_with`] with the build's lockfile.
    fn resolve_with_lock(
        deps: &DependencyArtifacts,
        suite: &Suite,
        declarations: &Declarations,
        lock: Option<&BuildLock>,
        dir: &Path,
    ) -> Result<ResolvedDependencies, Error> {
        let (lihaaf_dir, primary) = request_dirs(dir, managed_name());
        deps.fixture_dependencies(&FixtureDependencyRequest {
            dylib_crate: "consumer",
            suite,
            declarations: Some(declarations),
            lock,
            target: &crate::platform::TargetPlatform::linux_for_tests(),
            host_lib_dir: Path::new("/r/lib/rustlib/x86_64-unknown-linux-gnu/lib"),
            inherited_loader_path: None,
            lihaaf_dir: &lihaaf_dir,
            dir_name: dir.file_name().unwrap().to_str().unwrap(),
            primary: PrimaryDylib {
                cargo_path: &primary,
                symlink: false,
            },
        })
    }

    /// Every message dependency resolution can stop a session with has the
    /// one shape configuration errors take — the problem, then a
    /// `Why this matters:` line, then a `Fix:` line — whichever way the
    /// entry fails.
    #[test]
    fn every_resolution_error_says_why_and_how_to_fix_it() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("fixture-deps");
        let realpkg = realpkg_graph(tmp.path());
        let (_, two_versions, _, _) = two_versions(&tmp.path().join("two"));
        let mut optional = declared("extra", None, DependencyKind::Normal);
        optional.optional = true;
        let mut platform = declared("winonly", None, DependencyKind::Normal);
        platform.target = Some("cfg(windows)".into());
        let source_only = registry_dep("realpkg", "1");
        let renamed_dev = declared("realpkg", Some("alias"), DependencyKind::Dev);
        let cases: Vec<(&str, Result<ResolvedDependencies, Error>)> = vec![
            (
                "no such crate",
                resolve_with(
                    &realpkg,
                    &suite(&["consumer"], &["nope"]),
                    &consumer_declarations(vec![]),
                    &dir,
                ),
            ),
            (
                "malformed entry",
                resolve_with(
                    &realpkg,
                    &suite(&["consumer"], &["no pe"]),
                    &consumer_declarations(vec![]),
                    &dir,
                ),
            ),
            (
                "ambiguous",
                two_versions.resolve(
                    "consumer",
                    &suite(&["consumer"], &["rand_core"]),
                    &dir,
                    managed_name(),
                ),
            ),
            (
                "no version match",
                two_versions.resolve(
                    "consumer",
                    &suite(&["consumer"], &["rand_core@9"]),
                    &dir,
                    managed_name(),
                ),
            ),
            (
                "optional left off",
                resolve_with(
                    &realpkg,
                    &suite(&["consumer"], &["extra"]),
                    &consumer_declarations(vec![optional]),
                    &dir,
                ),
            ),
            (
                "another platform",
                resolve_with(
                    &realpkg,
                    &suite(&["consumer"], &["winonly"]),
                    &consumer_declarations(vec![platform]),
                    &dir,
                ),
            ),
            (
                "no lockfile",
                resolve_with(
                    &realpkg,
                    &suite(&["consumer"], &["realpkg"]),
                    &consumer_declarations(vec![source_only]),
                    &dir,
                ),
            ),
            (
                "unlinked renamed key",
                resolve_with(
                    &realpkg,
                    &suite(&["consumer"], &["alias"]),
                    &consumer_declarations(vec![renamed_dev]),
                    &dir,
                ),
            ),
            (
                "dylib at another version",
                resolve_with(
                    &realpkg,
                    &suite(&["consumer"], &["consumer@9"]),
                    &consumer_declarations(vec![]),
                    &dir,
                ),
            ),
            (
                "two entries, one name",
                two_versions.resolve(
                    "consumer",
                    &suite(&["consumer", "rand_core@0.6"], &["rand_core@0.10"]),
                    &dir,
                    managed_name(),
                ),
            ),
        ];
        for (case, result) in cases {
            let message = config_invalid_message(result.expect_err(case));
            let why = message.find("\nWhy this matters: ");
            let fix = message.find("\nFix: ");
            assert!(
                why.is_some() && fix.is_some() && why < fix,
                "{case}: {message}"
            );
        }
    }

    /// An entry naming the dylib crate passes nothing (the managed dylib is
    /// always passed), but its version must be the dylib's: a contradicting
    /// one was consumed silently.
    #[test]
    fn an_entry_naming_the_dylib_crate_must_agree_with_its_version() {
        let tmp = tempfile::tempdir().unwrap();
        let deps = realpkg_graph(tmp.path());
        let declarations = consumer_declarations(vec![]);
        let dir = tmp.path().join("fixture-deps");
        for entry in ["consumer", "consumer@0.1", "consumer@0.1.0"] {
            let resolved =
                resolve_with(&deps, &suite(&["consumer"], &[entry]), &declarations, &dir).unwrap();
            assert!(resolved.fixture.externs.is_empty(), "{entry}");
        }
        let message = config_invalid_message(
            resolve_with(
                &deps,
                &suite(&["consumer"], &["consumer@2"]),
                &declarations,
                &dir,
            )
            .unwrap_err(),
        );
        assert!(
            message.contains(
                "it names the dylib crate at version 2, but `consumer` is 0.1.0; fixtures always \
                 receive this build of it, as `consumer`."
            ),
            "{message}"
        );
        assert!(message.contains("\nFix: remove the entry"), "{message}");
    }

    /// The dylib's name in fixtures is reserved: an entry that names both
    /// the dylib crate and a dependency of it, or one that would pass
    /// another library under the dylib's name, is CONFIG_INVALID instead of
    /// being skipped or shadowing the managed dylib.
    #[test]
    fn the_dylib_crates_name_is_reserved_before_any_entry_resolves() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("fixture-deps");
        let deps = realpkg_graph(tmp.path());
        // A dependency renamed to the dylib's own name.
        let declarations = consumer_declarations(vec![declared(
            "realpkg",
            Some("consumer"),
            DependencyKind::Normal,
        )]);
        let message = config_invalid_message(
            resolve_with(
                &deps,
                &suite(&["consumer"], &["consumer"]),
                &declarations,
                &dir,
            )
            .unwrap_err(),
        );
        assert!(
            message.contains(
                "it names the dylib crate (package `consumer`, library `consumer`), and also \
                 `consumer` in [dependencies] of `consumer`, a different crate"
            ),
            "{message}"
        );

        // A dependency whose library is called like the dylib.
        let deps = synthetic_graph(
            tmp.path(),
            &[UnitSpec {
                id: "path+file:///w/realpkg#realpkg@0.1.0",
                name: "consumer",
                dir: "/w/realpkg",
            }],
        );
        let declarations =
            consumer_declarations(vec![declared("realpkg", None, DependencyKind::Normal)]);
        let message = config_invalid_message(
            resolve_with(
                &deps,
                &suite(&["consumer"], &["realpkg"]),
                &declarations,
                &dir,
            )
            .unwrap_err(),
        );
        assert!(
            message.contains("which fixtures would receive as `consumer` — the name of the dylib"),
            "{message}"
        );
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

    /// The cause and fix follow what actually keeps a declared dependency
    /// out of the build: features that do enable it are not the cause, an
    /// optional platform-specific dependency needs both the feature and the
    /// platform, and a `cdylib` / `staticlib`-only library is named as such.
    #[test]
    fn unbuilt_declarations_get_the_advice_that_fits() {
        let tmp = tempfile::tempdir().unwrap();
        let resolve = |deps: &DependencyArtifacts, suite: &Suite, dep: DeclaredDependency| {
            config_invalid_message(
                resolve_with(
                    deps,
                    suite,
                    &consumer_declarations(vec![dep]),
                    &tmp.path().join("fixture-deps"),
                )
                .unwrap_err(),
            )
        };
        let deps = realpkg_graph(tmp.path());
        let mut extra = declared("extra", None, DependencyKind::Normal);
        extra.optional = true;
        extra.target = Some("cfg(windows)".into());

        // `with-extra` enables it (Cargo reports the feature enabled for the
        // dylib's build): the platform is the cause.
        let mut enabled = suite(&["consumer"], &["extra"]);
        enabled.features = vec!["with-extra".parse().unwrap()];
        let mut with_extra = realpkg_graph(tmp.path());
        if let Some(primary) = with_extra.primary.as_mut() {
            primary.features = vec!["with-extra".to_string()];
        }
        let message = resolve(&with_extra, &enabled, extra.clone());
        assert!(
            message.contains("declared in [target.'cfg(windows)'.dependencies] of `consumer`")
                && !message.contains("add the feature"),
            "{message}"
        );

        // No feature enables it, and it is for another platform too.
        let message = resolve(&deps, &suite(&["consumer"], &["extra"]), extra);
        assert!(
            message.contains("`extra` is an optional dependency of `consumer`")
                && message.contains("run the suite on a host matching `cfg(windows)`"),
            "{message}"
        );

        // Built only as a cdylib.
        let layout = BuildLayout::new(&tmp.path().join("cdylib-build"), TRIPLE);
        let ext = dylib_extensions()[0];
        let cdylib = touch(
            layout
                .target_dir
                .join(TRIPLE)
                .join(format!("release/libcdylib_only.{ext}")),
        );
        let primary = touch(
            layout
                .target_dir
                .join(TRIPLE)
                .join(format!("release/libconsumer.{ext}")),
        );
        let stream = [
            artifact_line(
                "path+file:///w/cdylib-only#0.1.0",
                "cdylib_only",
                &["cdylib"],
                &[cdylib],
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
        let message = resolve(
            &deps,
            &suite(&["consumer"], &["cdylib-only"]),
            declared("cdylib-only", None, DependencyKind::Normal),
        );
        assert!(
            message.contains("Cargo built its library only as `cdylib`")
                && message.contains("Fix: add \"rlib\" to the [lib] crate-type of `cdylib-only`"),
            "{message}"
        );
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
                ..PackageDeclarations::default()
            }),
            metadata: Some(PackageDeclarations {
                name: "consumer-macros".into(),
                features: std::collections::BTreeMap::new(),
                dependencies: vec![declared("syn", None, DependencyKind::Normal)],
                ..PackageDeclarations::default()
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
        synthetic_graph_with_features(tmp, units, &[])
    }

    /// [`synthetic_graph`], with Cargo reporting `features` enabled for the
    /// dylib package's build.
    fn synthetic_graph_with_features(
        tmp: &Path,
        units: &[UnitSpec<'_>],
        features: &[&str],
    ) -> DependencyArtifacts {
        synthetic_graph_with_unlinkable(tmp, units, &[], features)
    }

    /// [`synthetic_graph_with_features`], plus `unlinkable` units whose
    /// library Cargo built only as a `cdylib`.
    fn synthetic_graph_with_unlinkable(
        tmp: &Path,
        units: &[UnitSpec<'_>],
        unlinkable: &[UnitSpec<'_>],
        features: &[&str],
    ) -> DependencyArtifacts {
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
        for (index, unit) in unlinkable.iter().enumerate() {
            let file = touch(deps_dir.join(format!(
                "lib{}_c{index}.{}",
                unit.name,
                dylib_extensions()[0]
            )));
            stream.push(
                json!({
                    "reason": "compiler-artifact",
                    "package_id": unit.id,
                    "manifest_path": format!("{}/Cargo.toml", unit.dir),
                    "target": {"kind": ["cdylib"], "crate_types": ["cdylib"], "name": unit.name},
                    "filenames": [file],
                })
                .to_string(),
            );
        }
        let primary = touch(
            layout
                .target_dir
                .join(TRIPLE)
                .join(format!("release/libconsumer.{}", dylib_extensions()[0])),
        );
        let mut primary_line: serde_json::Value = serde_json::from_str(&artifact_line(
            "path+file:///w/consumer#0.1.0",
            "consumer",
            &["dylib"],
            &[primary],
        ))
        .unwrap();
        primary_line["features"] = json!(features);
        stream.push(primary_line.to_string());
        parse_build_output(&stream.join("\n"), "consumer", String::new(), &layout)
            .unwrap()
            .dependencies
    }

    const CRATES_IO: &str = "registry+https://github.com/rust-lang/crates.io-index";

    fn registry_dep(package: &str, req: &str) -> DeclaredDependency {
        let mut dep = declared(package, None, DependencyKind::Normal);
        dep.path = None;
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
        let lock = consumer_lock(
            &["rand_core 0.6.4"],
            &[
                ("rand_core", "0.6.4", Some(CRATES_IO)),
                ("rand_core", "0.10.1", Some(CRATES_IO)),
            ],
        );
        let dir = tmp.path().join("fixture-deps");
        for entry in ["rand_core", "rand-core", "rand_core@0.6", "rand_core@0.6.4"] {
            let resolved = resolve_with_lock(
                &deps,
                &suite(&["consumer"], &[entry]),
                &declarations,
                Some(&lock),
                &dir,
            )
            .unwrap();
            assert_eq!(resolved.fixture.externs[0].name, "rand_core", "{entry}");
            assert_eq!(extern_file(&resolved, 0), "librand_core-0.rlib", "{entry}");
        }
        let message = config_invalid_message(
            resolve_with_lock(
                &deps,
                &suite(&["consumer"], &["rand_core@0.10"]),
                &declarations,
                Some(&lock),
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
        from_git.path = None;
        from_git.source = Some(git.into());
        let declarations = consumer_declarations(vec![from_git]);
        // The lockfile names the git build (its source carries the
        // revision, which package ids leave out).
        let git_locked = format!("{git}#0123abcd");
        let lock = consumer_lock(
            &[&format!("leaf 0.1.0 ({git_locked})")],
            &[
                ("leaf", "0.1.0", Some(CRATES_IO)),
                ("leaf", "0.1.0", Some(&git_locked)),
            ],
        );
        let resolved = resolve_with_lock(
            &deps,
            &suite(&["consumer"], &["leaf"]),
            &declarations,
            Some(&lock),
            &tmp.path().join("fixture-deps"),
        )
        .unwrap();
        assert_eq!(extern_file(&resolved, 0), "libleaf-1.rlib");
        // Without a lockfile there is no telling the two builds apart.
        let message = config_invalid_message(
            resolve_with(
                &deps,
                &suite(&["consumer"], &["leaf"]),
                &declarations,
                &tmp.path().join("fixture-deps"),
            )
            .unwrap_err(),
        );
        assert!(
            message.contains("lihaaf cannot tell which package Cargo resolved `leaf`"),
            "{message}"
        );
    }

    /// `[patch]` builds a registry dependency from another source. The
    /// lockfile names the patched package as the dylib's dependency, and
    /// the root manifest's `[patch.crates-io]` names its directory, so it
    /// is the declaration's build — also beside an unpatched build of the
    /// crate from the declared source that another package depends on, and
    /// even when that build also satisfies the requirement. Without that
    /// patch, a package of another source is no declaration's.
    #[test]
    fn a_patched_dependency_resolves_to_the_patch_the_lockfile_names() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("fixture-deps");
        let patches = || {
            crate::lockfile::Patches::from_text(
                Path::new("/w/Cargo.toml"),
                "[patch.crates-io]\nleaf = { path = \"patched/leaf\" }\n",
            )
        };
        for (registry_version, req) in [("0.9.0", "1"), ("1.0.0", ">=1")] {
            let deps = synthetic_graph(
                tmp.path(),
                &[
                    UnitSpec {
                        id: &format!("{CRATES_IO}#leaf@{registry_version}"),
                        name: "leaf",
                        dir: "/r/leaf",
                    },
                    UnitSpec {
                        id: "path+file:///w/patched/leaf#leaf@1.1.5",
                        name: "leaf",
                        dir: "/w/patched/leaf",
                    },
                ],
            );
            let declarations = consumer_declarations(vec![registry_dep("leaf", req)]);
            let lock = consumer_lock(
                &["leaf 1.1.5"],
                &[
                    ("leaf", registry_version, Some(CRATES_IO)),
                    ("leaf", "1.1.5", None),
                ],
            );
            let resolved = resolve_with_lock(
                &deps,
                &suite(&["consumer"], &["leaf"]),
                &declarations,
                Some(&lock.clone().with_patches(patches())),
                &dir,
            )
            .unwrap();
            assert_eq!(extern_file(&resolved, 0), "libleaf-1.rlib", "{req}");

            let message = config_invalid_message(
                resolve_with_lock(
                    &deps,
                    &suite(&["consumer"], &["leaf"]),
                    &declarations,
                    Some(&lock),
                    &dir,
                )
                .unwrap_err(),
            );
            assert!(
                message.contains(
                    "/w/Cargo.lock lists the path package `leaf` 1.1.5 as a dependency of \
                     `consumer` 0.1.0, from a source none of its declarations of the package \
                     names"
                ),
                "{req}: {message}"
            );
            assert!(
                message.contains("no `[patch]` of /w/Cargo.toml redirects a declared source"),
                "{req}: {message}"
            );
            assert!(
                message.contains("move a `[patch]` from Cargo configuration"),
                "{req}: {message}"
            );
        }
        // A patch of the directory the graph's build does not come from
        // names another package.
        let deps = synthetic_graph(
            tmp.path(),
            &[UnitSpec {
                id: "path+file:///w/other/leaf#leaf@1.1.5",
                name: "leaf",
                dir: "/w/other/leaf",
            }],
        );
        let lock = consumer_lock(&["leaf"], &[("leaf", "1.1.5", None)]).with_patches(patches());
        let message = config_invalid_message(
            resolve_with_lock(
                &deps,
                &suite(&["consumer"], &["leaf"]),
                &consumer_declarations(vec![registry_dep("leaf", "1")]),
                Some(&lock),
                &dir,
            )
            .unwrap_err(),
        );
        assert!(
            message.contains("Cargo built no library for it"),
            "{message}"
        );
    }

    /// An optional registry dependency the build leaves off is not bound to
    /// another package of that name in the graph — here a path package of
    /// the same version that another dependency brings in. The lockfile
    /// names the registry package, which Cargo did not build.
    #[test]
    fn an_unbuilt_declaration_never_binds_another_package_of_its_name() {
        let tmp = tempfile::tempdir().unwrap();
        let deps = synthetic_graph(
            tmp.path(),
            &[UnitSpec {
                id: "path+file:///w/vendored/leaf#leaf@1.0.0",
                name: "leaf",
                dir: "/w/vendored/leaf",
            }],
        );
        let mut alias = registry_dep("leaf", "1");
        alias.rename = Some("alias".into());
        alias.optional = true;
        let declarations = consumer_declarations(vec![alias]);
        // `consumer` depends on the registry `leaf` (its optional alias)
        // and on `mid`, which depends on the path `leaf`.
        let lock = consumer_lock(
            &[
                "leaf 1.0.0 (registry+https://github.com/rust-lang/crates.io-index)",
                "mid",
            ],
            &[
                ("leaf", "1.0.0", Some(CRATES_IO)),
                ("leaf", "1.0.0", None),
                ("mid", "0.1.0", None),
            ],
        );
        for entry in ["alias", "leaf"] {
            let message = config_invalid_message(
                resolve_with_lock(
                    &deps,
                    &suite(&["consumer"], &[entry]),
                    &declarations,
                    Some(&lock),
                    &tmp.path().join("fixture-deps"),
                )
                .unwrap_err(),
            );
            assert!(
                message.contains("`alias` is an optional dependency of `consumer`"),
                "{entry}: {message}"
            );
        }
    }

    /// One package declares `leaf` twice: `published`, an optional
    /// registry dependency, and `local`, a path dependency whose package is
    /// version 1.0.0 — which `published`'s requirement also accepts. The
    /// lockfile lists both resolutions for `consumer` without saying which
    /// declaration made which. With `published` off, it is not built, and
    /// `local`'s library is the only `leaf` in the graph: `published` used
    /// to receive it. Now it is the optional dependency the build leaves
    /// off; turned on, it is the registry build — `local` can only have
    /// resolved to the path package, so the registry one is `published`'s —
    /// and an `@<version>` is constrained to that declaration's build, not
    /// the other's.
    #[test]
    fn a_declaration_never_receives_another_declarations_build_of_its_package() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("fixture-deps");
        let mut published = registry_dep("leaf", "1");
        published.rename = Some("published".into());
        published.optional = true;
        let local = path_dep("leaf", Some("local"), "/w/leaf");
        let declarations = consumer_declarations(vec![published, local]);
        let lock = consumer_lock(
            &[
                "leaf 1.0.0",
                "leaf 1.2.3 (registry+https://github.com/rust-lang/crates.io-index)",
            ],
            &[("leaf", "1.0.0", None), ("leaf", "1.2.3", Some(CRATES_IO))],
        );
        let path_leaf = UnitSpec {
            id: "path+file:///w/leaf#leaf@1.0.0",
            name: "leaf",
            dir: "/w/leaf",
        };
        let registry_leaf = UnitSpec {
            id: &format!("{CRATES_IO}#leaf@1.2.3"),
            name: "leaf",
            dir: "/r/leaf-1.2.3",
        };

        // `published` off: only the path package is built.
        let off = synthetic_graph(tmp.path(), &[path_leaf]);
        let message = config_invalid_message(
            resolve_with_lock(
                &off,
                &suite(&["consumer"], &["published"]),
                &declarations,
                Some(&lock),
                &dir,
            )
            .unwrap_err(),
        );
        assert!(
            message.contains("`published` is an optional dependency of `consumer`"),
            "{message}"
        );
        let resolved = resolve_with_lock(
            &off,
            &suite(&["consumer"], &["local"]),
            &declarations,
            Some(&lock),
            &dir,
        )
        .unwrap();
        assert_eq!(resolved.fixture.externs[0].name, "local");
        assert_eq!(extern_file(&resolved, 0), "libleaf-0.rlib");

        // `published` on (its implicit feature): both are built, and each
        // key is its own declaration's build.
        let on = synthetic_graph_with_features(
            tmp.path(),
            &[
                UnitSpec {
                    id: "path+file:///w/leaf#leaf@1.0.0",
                    name: "leaf",
                    dir: "/w/leaf",
                },
                registry_leaf,
            ],
            &["published"],
        );
        for (entry, name, file) in [
            ("published", "published", "libleaf-1.rlib"),
            ("published@1.2", "published", "libleaf-1.rlib"),
            ("local", "local", "libleaf-0.rlib"),
        ] {
            let resolved = resolve_with_lock(
                &on,
                &suite(&["consumer"], &[entry]),
                &declarations,
                Some(&lock),
                &dir,
            )
            .unwrap();
            assert_eq!(resolved.fixture.externs[0].name, name, "{entry}");
            assert_eq!(extern_file(&resolved, 0), file, "{entry}");
        }
        let message = config_invalid_message(
            resolve_with_lock(
                &on,
                &suite(&["consumer"], &["published@1.0"]),
                &declarations,
                Some(&lock),
                &dir,
            )
            .unwrap_err(),
        );
        assert!(
            message.contains("`published` in [dependencies] of `consumer` is leaf@1.2.3"),
            "{message}"
        );
        assert!(message.contains("list \"local\""), "{message}");
    }

    /// The same competition from git: an optional git declaration the
    /// build leaves off never receives the path package another
    /// declaration of `leaf` builds, whatever the requirements accept.
    #[test]
    fn an_unbuilt_git_declaration_never_receives_a_path_build_of_its_package() {
        let tmp = tempfile::tempdir().unwrap();
        let git = "git+https://example.com/leaf?branch=main";
        let mut forked = registry_dep("leaf", "*");
        forked.rename = Some("forked".into());
        forked.source = Some(git.into());
        forked.optional = true;
        let declarations =
            consumer_declarations(vec![forked, path_dep("leaf", Some("local"), "/w/leaf")]);
        let locked_git = format!("{git}#0123abcd");
        let lock = consumer_lock(
            &["leaf 1.0.0", &format!("leaf 1.0.0 ({locked_git})")],
            &[
                ("leaf", "1.0.0", None),
                ("leaf", "1.0.0", Some(&locked_git)),
            ],
        );
        let deps = synthetic_graph(
            tmp.path(),
            &[UnitSpec {
                id: "path+file:///w/leaf#leaf@1.0.0",
                name: "leaf",
                dir: "/w/leaf",
            }],
        );
        let message = config_invalid_message(
            resolve_with_lock(
                &deps,
                &suite(&["consumer"], &["forked"]),
                &declarations,
                Some(&lock),
                &tmp.path().join("fixture-deps"),
            )
            .unwrap_err(),
        );
        assert!(
            message.contains("`forked` is an optional dependency of `consumer`"),
            "{message}"
        );
    }

    /// A declaration for another platform than the build's target is not
    /// compiled for it, whatever the graph holds: here `mid` brings in the
    /// very package `winonly` names, and the entry used to receive it — the
    /// platform was only looked at to explain a missing build. A
    /// declaration whose platform matches the target resolves as any
    /// other, and one whose platform cannot be read is an error, not a
    /// guess.
    #[test]
    fn a_declaration_for_another_platform_never_receives_a_build_of_its_package() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("fixture-deps");
        let deps = synthetic_graph(
            tmp.path(),
            &[UnitSpec {
                id: &format!("{CRATES_IO}#winonly@1.0.0"),
                name: "winonly",
                dir: "/r/winonly-1.0.0",
            }],
        );
        let lock = consumer_lock(
            &["mid", "winonly"],
            &[
                ("mid", "0.1.0", None),
                ("winonly", "1.0.0", Some(CRATES_IO)),
            ],
        );
        let declared_for = |platform: &str| {
            let mut dep = registry_dep("winonly", "1");
            dep.target = Some(platform.into());
            consumer_declarations(vec![dep, path_dep("mid", None, "/w/mid")])
        };
        let resolve = |platform: &str| {
            resolve_with_lock(
                &deps,
                &suite(&["consumer"], &["winonly"]),
                &declared_for(platform),
                Some(&lock),
                &dir,
            )
        };
        for platform in ["cfg(windows)", "x86_64-pc-windows-msvc", "cfg(not(unix))"] {
            let message = config_invalid_message(resolve(platform).unwrap_err());
            assert!(
                message.contains(&format!(
                    "`winonly` is declared in [target.'{platform}'.dependencies] of `consumer`, \
                     and Cargo did not build it for this host"
                )),
                "{platform}: {message}"
            );
        }
        for platform in [
            "cfg(unix)",
            "x86_64-unknown-linux-gnu",
            "cfg(all(unix, target_os = \"linux\"))",
        ] {
            let resolved = resolve(platform).unwrap();
            assert_eq!(extern_file(&resolved, 0), "libwinonly-0.rlib", "{platform}");
        }
        let message = config_invalid_message(resolve("cfg(unix").unwrap_err());
        assert!(
            message.contains("lihaaf cannot tell whether the suite build compiles `winonly`"),
            "{message}"
        );
    }

    /// An optional path dependency the build leaves off is not compiled for
    /// it, even when another dependency builds the very directory it names
    /// — path declarations used to skip the check. A strong feature
    /// (`local/std`) turns it on; a weak one (`local?/std`) does not.
    #[test]
    fn an_optional_path_declaration_is_resolved_only_when_its_features_turn_it_on() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("fixture-deps");
        let mut local = path_dep("leaf", Some("local"), "/w/leaf");
        local.optional = true;
        let mut declarations = consumer_declarations(vec![local, path_dep("mid", None, "/w/mid")]);
        if let Some(dylib) = declarations.dylib.as_mut() {
            dylib.features = std::collections::BTreeMap::from([
                ("strong".to_string(), vec!["local/std".to_string()]),
                ("weak".to_string(), vec!["local?/std".to_string()]),
                ("local".to_string(), vec!["dep:local".to_string()]),
            ]);
        }
        let units = [
            UnitSpec {
                id: "path+file:///w/leaf#leaf@1.0.0",
                name: "leaf",
                dir: "/w/leaf",
            },
            UnitSpec {
                id: "path+file:///w/mid#mid@0.1.0",
                name: "mid",
                dir: "/w/mid",
            },
        ];
        for (features, resolves) in [
            (&[][..], false),
            (&["weak"][..], false),
            (&["strong"][..], true),
            (&["local"][..], true),
        ] {
            let deps = synthetic_graph_with_features(tmp.path(), &units, features);
            let result = resolve_with(
                &deps,
                &suite(&["consumer"], &["local"]),
                &declarations,
                &dir,
            );
            match (resolves, result) {
                (true, Ok(resolved)) => {
                    assert_eq!(extern_file(&resolved, 0), "libleaf-0.rlib", "{features:?}");
                }
                (false, Err(error)) => {
                    let message = config_invalid_message(error);
                    assert!(
                        message.contains("`local` is an optional dependency of `consumer`"),
                        "{features:?}: {message}"
                    );
                }
                (resolves, result) => panic!("{features:?}: {resolves} {result:?}"),
            }
        }
    }

    /// A `[replace]`d registry dependency resolves to its replacement, the
    /// package the lockfile builds for it — named, as Cargo writes it,
    /// without the commit the replacement's own source pins.
    #[test]
    fn a_replaced_dependency_resolves_to_its_replacement() {
        let tmp = tempfile::tempdir().unwrap();
        let git = "git+https://example.com/leaf#0123456789abcdef";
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
        let declarations = consumer_declarations(vec![registry_dep("leaf", "0.1")]);
        let text = format!(
            "version = 4\n\n[[package]]\nname = \"consumer\"\nversion = \"0.1.0\"\n\
             dependencies = [\"leaf 0.1.0 ({CRATES_IO})\"]\n\n\
             [[package]]\nname = \"leaf\"\nversion = \"0.1.0\"\nsource = \"{CRATES_IO}\"\n\
             replace = \"leaf 0.1.0 (git+https://example.com/leaf)\"\n\n\
             [[package]]\nname = \"leaf\"\nversion = \"0.1.0\"\nsource = \"{git}\"\n"
        );
        let lock = BuildLock::from_text(Path::new("/w/Cargo.lock"), &text);
        let resolved = resolve_with_lock(
            &deps,
            &suite(&["consumer"], &["leaf"]),
            &declarations,
            Some(&lock),
            &tmp.path().join("fixture-deps"),
        )
        .unwrap();
        assert_eq!(extern_file(&resolved, 0), "libleaf-1.rlib");
    }

    /// `consumer` declares `leaf` twice, both requiring `1`: `published`
    /// from crates.io, `forked` from a git repository (`git`). Each key is
    /// its own source's build; a version naming the other declaration's
    /// build is refused instead of passing it under the key — every
    /// requirement accepts both, so the source is what tells them apart.
    fn assert_aliases_receive_only_their_own_builds(
        forked_source: &str,
        published_source: &str,
        lock_sources: (&str, &str),
    ) {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("fixture-deps");
        let deps = synthetic_graph(
            tmp.path(),
            &[
                UnitSpec {
                    id: &format!("{published_source}#leaf@1.2.0"),
                    name: "leaf",
                    dir: "/r/leaf-1.2.0",
                },
                UnitSpec {
                    id: &format!("{forked_source}#leaf@1.7.0"),
                    name: "leaf",
                    dir: "/g/leaf",
                },
            ],
        );
        let mut published = registry_dep("leaf", "1");
        published.rename = Some("published".into());
        published.source = Some(published_source.into());
        let mut forked = registry_dep("leaf", "1");
        forked.rename = Some("forked".into());
        forked.source = Some(forked_source.into());
        let declarations = consumer_declarations(vec![published, forked]);
        let (published_locked, forked_locked) = lock_sources;
        let lock = consumer_lock(
            &["leaf 1.2.0", "leaf 1.7.0"],
            &[
                ("leaf", "1.2.0", Some(published_locked)),
                ("leaf", "1.7.0", Some(forked_locked)),
            ],
        );
        let resolve = |entry: &str| {
            resolve_with_lock(
                &deps,
                &suite(&["consumer"], &[entry]),
                &declarations,
                Some(&lock),
                &dir,
            )
        };
        for (entry, name, file) in [
            ("published", "published", "libleaf-0.rlib"),
            ("published@1.2", "published", "libleaf-0.rlib"),
            ("forked", "forked", "libleaf-1.rlib"),
            ("forked@1", "forked", "libleaf-1.rlib"),
            ("leaf@1.7", "forked", "libleaf-1.rlib"),
        ] {
            let resolved = resolve(entry).unwrap();
            assert_eq!(resolved.fixture.externs[0].name, name, "{entry}");
            assert_eq!(extern_file(&resolved, 0), file, "{entry}");
        }
        for (entry, own) in [
            (
                "published@1.7",
                "`published` in [dependencies] of `consumer` is leaf@1.2.0",
            ),
            (
                "forked@1.2",
                "`forked` in [dependencies] of `consumer` is leaf@1.7.0",
            ),
        ] {
            let message = config_invalid_message(resolve(entry).unwrap_err());
            assert!(message.contains(own), "{entry}: {message}");
        }
        let message = config_invalid_message(resolve("leaf").unwrap_err());
        assert!(
            message.contains("list the key fixtures import: \"forked\" or \"published\""),
            "{message}"
        );
    }

    #[test]
    fn aliases_from_a_registry_and_git_receive_only_their_own_builds() {
        let git = "git+https://example.com/leaf?branch=main";
        assert_aliases_receive_only_their_own_builds(
            git,
            CRATES_IO,
            (CRATES_IO, &format!("{git}#0123abcd")),
        );
    }

    #[test]
    fn aliases_from_two_repositories_receive_only_their_own_builds() {
        let one = "git+https://example.com/one/leaf";
        let two = "git+https://example.com/two/leaf?tag=v1.7.0";
        assert_aliases_receive_only_their_own_builds(
            two,
            one,
            (&format!("{one}#0123abcd"), &format!("{two}#4567ef01")),
        );
    }

    /// `published`'s package builds only a `cdylib`, which no fixture can
    /// link, so the fork `forked` declares is the only `leaf` library in
    /// the graph: `published` used to receive it, even without a version.
    /// Now it is the declaration whose build has no library — whatever
    /// version the entry names — and `forked` still resolves.
    #[test]
    fn a_declaration_whose_build_has_no_library_never_receives_another_source() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("fixture-deps");
        let git = "git+https://example.com/leaf";
        let deps = synthetic_graph_with_unlinkable(
            tmp.path(),
            &[UnitSpec {
                id: &format!("{git}#leaf@1.7.0"),
                name: "leaf",
                dir: "/g/leaf",
            }],
            &[UnitSpec {
                id: &format!("{CRATES_IO}#leaf@1.2.0"),
                name: "leaf",
                dir: "/r/leaf-1.2.0",
            }],
            &[],
        );
        let mut published = registry_dep("leaf", "1");
        published.rename = Some("published".into());
        let mut forked = registry_dep("leaf", "1");
        forked.rename = Some("forked".into());
        forked.source = Some(git.into());
        let declarations = consumer_declarations(vec![published, forked]);
        let lock = consumer_lock(
            &["leaf 1.2.0", "leaf 1.7.0"],
            &[
                ("leaf", "1.2.0", Some(CRATES_IO)),
                ("leaf", "1.7.0", Some(&format!("{git}#0123abcd"))),
            ],
        );
        let resolve = |entry: &str| {
            resolve_with_lock(
                &deps,
                &suite(&["consumer"], &[entry]),
                &declarations,
                Some(&lock),
                &dir,
            )
        };
        for entry in ["published", "published@1.7", "published@1"] {
            let message = config_invalid_message(resolve(entry).unwrap_err());
            assert!(
                message.contains(
                    "`published` in [dependencies] of `consumer` is `published` (package `leaf`, \
                     source registry+https://github.com/rust-lang/crates.io-index, version `^1`), \
                     and Cargo built its library only as `cdylib`"
                ),
                "{entry}: {message}"
            );
        }
        let resolved = resolve("forked").unwrap();
        assert_eq!(extern_file(&resolved, 0), "libleaf-0.rlib");
        // The fork's library is no reason to blame a `cdylib` that is not
        // the declaration's own build: here the registry package is the
        // fork's sibling, and the fork has none.
        let only_fork_unlinkable = synthetic_graph_with_unlinkable(
            tmp.path(),
            &[],
            &[UnitSpec {
                id: &format!("{git}#leaf@1.7.0"),
                name: "leaf",
                dir: "/g/leaf",
            }],
            &[],
        );
        let message = config_invalid_message(
            resolve_with_lock(
                &only_fork_unlinkable,
                &suite(&["consumer"], &["published"]),
                &declarations,
                Some(&lock),
                &dir,
            )
            .unwrap_err(),
        );
        assert!(
            message.contains("but Cargo built no library for it"),
            "{message}"
        );
    }

    /// A git branch with a `/` is one source in three spellings: as
    /// written (`cargo metadata`, and lockfiles before version 4) and
    /// percent-encoded (package ids, and version 4 lockfiles).
    #[test]
    fn a_git_reference_names_its_build_in_every_spelling() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("fixture-deps");
        let deps = synthetic_graph(
            tmp.path(),
            &[
                UnitSpec {
                    id: "git+https://example.com/leaf?branch=feature%2Fx#leaf@1.7.0",
                    name: "leaf",
                    dir: "/g/leaf-x",
                },
                UnitSpec {
                    id: "git+https://example.com/leaf#leaf@1.7.0",
                    name: "leaf",
                    dir: "/g/leaf",
                },
            ],
        );
        let mut feature = registry_dep("leaf", "*");
        feature.source = Some("git+https://example.com/leaf?branch=feature/x".into());
        let declarations = consumer_declarations(vec![feature]);
        for (version, locked) in [
            (
                "version = 4\n",
                "git+https://example.com/leaf?branch=feature%2Fx#3812da9a",
            ),
            (
                "version = 3\n",
                "git+https://example.com/leaf?branch=feature/x#3812da9a",
            ),
        ] {
            let text = format!(
                "{version}\n[[package]]\nname = \"consumer\"\nversion = \"0.1.0\"\n\
                 dependencies = [\"leaf\"]\n\n\
                 [[package]]\nname = \"leaf\"\nversion = \"1.7.0\"\nsource = \"{locked}\"\n"
            );
            let lock = BuildLock::from_text(Path::new("/w/Cargo.lock"), &text);
            let resolved = resolve_with_lock(
                &deps,
                &suite(&["consumer"], &["leaf"]),
                &declarations,
                Some(&lock),
                &dir,
            )
            .unwrap();
            assert_eq!(extern_file(&resolved, 0), "libleaf-0.rlib", "{version}");
        }
    }

    /// Requirements decide with Cargo's pre-release rules: `^1.0.0-beta.1`
    /// accepts `1.0.0-beta.3`, and a second declaration requiring `1.2`
    /// can only have resolved to 1.2.0, so the pre-release is the first
    /// declaration's; a plain `1` never takes a pre-release.
    #[test]
    fn pre_releases_resolve_by_cargos_requirement_rules() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("fixture-deps");
        let deps = synthetic_graph(
            tmp.path(),
            &[
                UnitSpec {
                    id: &format!("{CRATES_IO}#leaf@1.0.0-beta.3"),
                    name: "leaf",
                    dir: "/r/leaf-beta",
                },
                UnitSpec {
                    id: &format!("{CRATES_IO}#leaf@1.2.0"),
                    name: "leaf",
                    dir: "/r/leaf-1.2.0",
                },
            ],
        );
        let lock = consumer_lock(
            &["leaf 1.0.0-beta.3", "leaf 1.2.0"],
            &[
                ("leaf", "1.0.0-beta.3", Some(CRATES_IO)),
                ("leaf", "1.2.0", Some(CRATES_IO)),
            ],
        );
        let mut early = registry_dep("leaf", "^1.0.0-beta.1");
        early.rename = Some("early".into());
        let mut late = registry_dep("leaf", "1.2");
        late.rename = Some("late".into());
        let declarations = consumer_declarations(vec![early, late]);
        for (entry, file) in [("early", "libleaf-0.rlib"), ("late", "libleaf-1.rlib")] {
            let resolved = resolve_with_lock(
                &deps,
                &suite(&["consumer"], &[entry]),
                &declarations,
                Some(&lock),
                &dir,
            )
            .unwrap();
            assert_eq!(extern_file(&resolved, 0), file, "{entry}");
        }
        // `1` accepts 1.2.0 but not the pre-release, which no declaration
        // could then have resolved to: the lockfile is not this build's.
        let mut plain = registry_dep("leaf", "1");
        plain.rename = Some("plain".into());
        let mut late = registry_dep("leaf", "1.2");
        late.rename = Some("late".into());
        let declarations = consumer_declarations(vec![plain, late]);
        let message = config_invalid_message(
            resolve_with_lock(
                &deps,
                &suite(&["consumer"], &["plain"]),
                &declarations,
                Some(&lock),
                &dir,
            )
            .unwrap_err(),
        );
        assert!(message.contains("cannot all have resolved to"), "{message}");
    }

    /// Two records of one file that disagree about which package built it
    /// are not one library: they stay apart, and an entry matching both is
    /// ambiguous instead of taking the first.
    #[test]
    fn records_of_one_file_that_disagree_are_not_one_library() {
        let tmp = tempfile::tempdir().unwrap();
        let layout = BuildLayout::new(&tmp.path().join("lihaaf-build"), TRIPLE);
        let shared = touch(
            layout
                .build_dir()
                .join(TRIPLE)
                .join("release/deps/libleaf-1.rlib"),
        );
        let primary = touch(
            layout
                .target_dir
                .join(TRIPLE)
                .join(format!("release/libconsumer.{}", dylib_extensions()[0])),
        );
        let stream = [
            artifact_line(
                "path+file:///w/leaf#leaf@1.0.0",
                "leaf",
                &["lib"],
                std::slice::from_ref(&shared),
            ),
            artifact_line(
                "path+file:///w/other#leaf@1.0.0",
                "leaf",
                &["lib"],
                std::slice::from_ref(&shared),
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
            resolve_with(
                &deps,
                &suite(&["consumer"], &["leaf"]),
                &consumer_declarations(vec![]),
                &tmp.path().join("fixture-deps"),
            )
            .unwrap_err(),
        );
        assert!(
            message.contains("it matches 2 different libraries"),
            "{message}"
        );
    }

    /// A requirement the lockfile's dependency does not meet means the
    /// lockfile is not the build's: the entry is not resolved by a guess.
    #[test]
    fn a_lockfile_that_contradicts_the_declaration_resolves_nothing() {
        let tmp = tempfile::tempdir().unwrap();
        let deps = synthetic_graph(
            tmp.path(),
            &[UnitSpec {
                id: "path+file:///w/patched/leaf#leaf@0.1.2",
                name: "leaf",
                dir: "/w/patched/leaf",
            }],
        );
        let declarations = consumer_declarations(vec![registry_dep("leaf", "^0.2")]);
        let lock = consumer_lock(&["leaf"], &[("leaf", "0.1.2", None)]);
        let message = config_invalid_message(
            resolve_with_lock(
                &deps,
                &suite(&["consumer"], &["leaf"]),
                &declarations,
                Some(&lock),
                &tmp.path().join("fixture-deps"),
            )
            .unwrap_err(),
        );
        assert!(
            message.contains(
                "/w/Cargo.lock lists no dependency `leaf` of `consumer` 0.1.0 that `leaf` (source \
                 registry+https://github.com/rust-lang/crates.io-index, version `^0.2`) accepts"
            ),
            "{message}"
        );
        assert!(message.contains("\nFix: run the build again"), "{message}");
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

    /// A requirement that accepts several builds needs a version naming
    /// the one Cargo chose — but only when the lockfile leaves several
    /// possible for that declaration.
    #[test]
    fn a_loose_requirement_that_accepts_several_builds_needs_a_version() {
        let tmp = tempfile::tempdir().unwrap();
        let deps = rand_core_graph(tmp.path());
        let packages = [
            ("rand_core", "0.6.4", Some(CRATES_IO)),
            ("rand_core", "0.10.1", Some(CRATES_IO)),
        ];
        let dir = tmp.path().join("fixture-deps");
        let resolve = |declarations: &Declarations, lock: &BuildLock, entry: &str| {
            resolve_with_lock(
                &deps,
                &suite(&["consumer"], &[entry]),
                declarations,
                Some(lock),
                &dir,
            )
        };
        // The lockfile says which build `>=0.6` resolved to: no version is
        // needed, and another one contradicts the declaration.
        let declarations = consumer_declarations(vec![registry_dep("rand_core", ">=0.6")]);
        let lock = consumer_lock(&["rand_core 0.10.1"], &packages);
        let resolved = resolve(&declarations, &lock, "rand_core").unwrap();
        assert_eq!(extern_file(&resolved, 0), "librand_core-1.rlib");
        assert!(resolve(&declarations, &lock, "rand_core@0.6").is_err());

        // A dev-dependency pins the other version: it can only have
        // resolved to 0.6.4, so 0.10.1 — which one of the package's
        // declarations resolved to — is `>=0.6`'s, and the entry needs no
        // version. (It used to ask for one.)
        let mut pinned = registry_dep("rand_core", "=0.6.4");
        pinned.kind = DependencyKind::Dev;
        let declarations = consumer_declarations(vec![registry_dep("rand_core", ">=0.6"), pinned]);
        let lock = consumer_lock(&["rand_core 0.6.4", "rand_core 0.10.1"], &packages);
        let resolved = resolve(&declarations, &lock, "rand_core").unwrap();
        assert_eq!(extern_file(&resolved, 0), "librand_core-1.rlib");
        let message =
            config_invalid_message(resolve(&declarations, &lock, "rand_core@0.6").unwrap_err());
        assert!(
            message.contains("`rand_core` in [dependencies] of `consumer` is rand_core@0.10.1"),
            "{message}"
        );

        // Two loose declarations that both accept both versions leave both
        // possible for each: only a version can say which one this is, and
        // one is accepted only among those two builds.
        let mut loose = registry_dep("rand_core", ">=0.6, <1");
        loose.kind = DependencyKind::Dev;
        let declarations = consumer_declarations(vec![registry_dep("rand_core", ">=0.6"), loose]);
        let message =
            config_invalid_message(resolve(&declarations, &lock, "rand_core").unwrap_err());
        assert!(message.contains("requires `>=0.6`"), "{message}");
        assert!(
            message.contains("\"rand_core@0.6\" or \"rand_core@0.10\""),
            "{message}"
        );
        let resolved = resolve(&declarations, &lock, "rand_core@0.10").unwrap();
        assert_eq!(extern_file(&resolved, 0), "librand_core-1.rlib");
        // A version neither build has: dropping it would leave the entry
        // ambiguous, so the advice names the versions that resolve.
        let message =
            config_invalid_message(resolve(&declarations, &lock, "rand_core@0.7").unwrap_err());
        assert!(!message.contains("drop the version"), "{message}");
        assert!(
            message.contains("for example \"rand_core@0.6\" or \"rand_core@0.10\""),
            "{message}"
        );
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
                ..PackageDeclarations::default()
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
                ..PackageDeclarations::default()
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
        let lock = consumer_lock(
            &["md-5 0.10.6"],
            &[
                ("md-5", "0.9.0", Some(CRATES_IO)),
                ("md-5", "0.10.6", Some(CRATES_IO)),
            ],
        );
        let message = config_invalid_message(
            resolve_with_lock(
                &deps,
                &suite(&["consumer"], &["md5"]),
                &declarations,
                Some(&lock),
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
