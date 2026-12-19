//! Dylib build + copy (notable implementation notes: build, copy, and
//! platform-safe paths).
//!
//! ## Implementer choices recorded here
//!
//! Three implementation decisions live in this module. Each is explained
//! inline with its rationale anchored to the checks here.
//! the choice:
//!
//! - **Cargo invocation** (the policy — "implementer chooses the specific
//!   cargo subcommand"): `cargo rustc -p <crate> --lib --release
//!   --crate-type=dylib --message-format=json` with
//!   `RUSTFLAGS="-C prefer-dynamic"`. Validated end-to-end by the
//!   inventory-on-dylib spike (verdict `GO_NATIVE`; the policy).
//!   `cargo rustc` is the only subcommand whose `--crate-type=dylib`
//!   flag overrides the consumer's `[lib]` declaration without
//!   modifying its `Cargo.toml`. The `prefer-dynamic` flag is required
//!   for compile-time-link consumers per the spike's findings.
//!
//! - **File copy primitive** (the policy — "implementer chooses the file-copy
//!   primitive"): `std::fs::copy`. POSIX semantics on Linux/macOS,
//!   `CopyFileW` on Windows. The cost (~few hundred ms on a warm cache
//!   is acceptable; the v0.2 reflink optimization is
//!   anchored deferral.
//!
//! - **Dedicated `CARGO_TARGET_DIR`** (spike note): `RUSTFLAGS=
//!   "-C prefer-dynamic"` is part of cargo's fingerprint hash, so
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

use crate::config::Suite;
use crate::error::{Error, Outcome};
use crate::toolchain::Toolchain;

/// Result of a successful suite build.
#[derive(Debug, Clone)]
pub struct BuildOutput {
    /// The primary dylib reported by Cargo.
    pub cargo_dylib_path: PathBuf,
    /// The Rust libraries Cargo reported for the same build, including
    /// units that were already fresh.
    pub dependencies: DependencyArtifacts,
}

/// The Rust libraries one suite build produced, as Cargo reported them.
///
/// Cargo's artifact layout is not a stable interface. Toolchains before
/// Rust 1.100 share one `<profile>/deps/` directory across the whole
/// graph; Cargo 1.100's build-dir layout gives every compilation unit
/// its own `<profile>/build/<package>/<hash>/out/` directory, and a
/// configured `build-dir` can move units outside the target directory
/// altogether. Cargo's `compiler-artifact` messages name the files of
/// every unit in the graph — fresh units included — so this record is
/// built from those messages (see [`parse_build_output`]) and works the
/// same under every layout.
///
/// Turn the record into per-fixture rustc inputs with
/// [`Self::fixture_dependencies`].
#[derive(Debug, Clone, Default)]
pub struct DependencyArtifacts {
    /// Every directory holding a library from the graph, plus the
    /// primary dylib's directory. Each becomes a `-L dependency=<dir>`
    /// search path: that is how rustc locates the transitive
    /// dependencies of the crates lihaaf passes explicitly.
    search_dirs: BTreeSet<PathBuf>,
    /// Directories of dependencies built as Rust `dylib`s. Only these
    /// (plus the managed dylib and the sysroot) need to be visible to the
    /// dynamic linker: rlibs are static archives, and rustc opens
    /// proc-macro libraries by absolute path.
    loader_dirs: BTreeSet<PathBuf>,
    /// One entry per linkable library unit, in Cargo's message order.
    libraries: Vec<LibraryArtifact>,
    /// Library files Cargo reported that lihaaf refused to use.
    rejected: Vec<RejectedArtifact>,
    /// Cargo's `profile` object for the primary dylib. Dependencies the
    /// dylib links share it; copies Cargo builds for proc macros and
    /// build scripts use the `build-override` profile instead.
    primary_profile: Option<serde_json::Value>,
}

/// One linkable library unit (rlib, Rust dylib, or proc macro).
#[derive(Debug, Clone)]
struct LibraryArtifact {
    /// Library target name in rustc's spelling (`-` replaced by `_`).
    crate_name: String,
    /// Cargo package id, when Cargo reported one.
    package_id: Option<String>,
    /// Cargo's `profile` object for the unit.
    profile: Option<serde_json::Value>,
    /// The file `--extern` points at: the unit's `.rlib` when it has
    /// one, otherwise its proc-macro or Rust dylib file.
    path: PathBuf,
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
    /// Crate name in rustc's spelling (`-` replaced by `_`).
    pub name: String,
    /// Library file the flag points at.
    pub path: PathBuf,
}

/// Everything a fixture's rustc invocation needs from the suite build,
/// besides the managed dylib itself.
#[derive(Debug, Clone, Default)]
pub struct FixtureDependencies {
    /// rustc argument file (passed as `@<path>`) holding one
    /// `-L dependency=<dir>` pair per library directory of the build
    /// graph. An argument file keeps the command line short however large
    /// the graph is: under Cargo's per-unit layout the directory count
    /// grows with the graph, and Windows caps a command line at 32,767
    /// characters. `None` when the build reported no library directories.
    pub search_path_args_file: Option<PathBuf>,
    /// One entry per `extern_crates[1..]` / `dev_deps` crate, in
    /// configuration order, without duplicates or the dylib crate (which
    /// always resolves to the managed dylib).
    pub externs: Vec<ResolvedExtern>,
    /// Directories of dependencies built as Rust `dylib`s. The dynamic
    /// linker needs these in addition to the managed dylib's directory
    /// and the sysroot.
    pub loader_dirs: Vec<PathBuf>,
}

/// [`FixtureDependencies`] plus the non-fatal notes resolution produced.
#[derive(Debug, Clone, Default)]
pub struct ResolvedDependencies {
    /// What each fixture's rustc invocation receives.
    pub fixture: FixtureDependencies,
    /// Human-readable warnings (ambiguous crate names, artifacts lihaaf
    /// refused to use). The session prints each one; none of them stops
    /// the run.
    pub warnings: Vec<String>,
}

/// Outcome of matching one requested crate name against the graph.
enum Selection<'a> {
    /// Exactly one library fits.
    Unique(&'a LibraryArtifact),
    /// Several libraries share the name and the profile rule could not
    /// separate them; `chosen` is the deterministic pick.
    Ambiguous {
        chosen: &'a LibraryArtifact,
        others: Vec<&'a LibraryArtifact>,
    },
    /// No library carries the name.
    Missing,
}

impl DependencyArtifacts {
    /// Record one non-primary `compiler-artifact` message.
    ///
    /// Only linkable Rust libraries are recorded: `.rlib` files of `lib` /
    /// `rlib` crate types, plus the platform dynamic library of `dylib`
    /// and `proc-macro` crate types. Build scripts, binaries, `.rmeta`
    /// files, and `cdylib` / `staticlib` outputs carry no metadata a
    /// fixture could link against and are skipped.
    fn record_unit(&mut self, artifact: CompilerArtifact) {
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
            let path = match validate_library_file(file) {
                Ok(path) => path,
                Err(reason) => {
                    self.rejected.push(RejectedArtifact {
                        crate_name: crate_name.clone(),
                        path: file.clone(),
                        reason,
                    });
                    continue;
                }
            };
            if let Some(dir) = file.parent() {
                self.search_dirs.insert(dir.to_path_buf());
                if kind == LibraryFile::RustDylib {
                    self.loader_dirs.insert(dir.to_path_buf());
                }
            }
            match kind {
                LibraryFile::Rlib => rlib = Some(path),
                LibraryFile::ProcMacro | LibraryFile::RustDylib => dynamic = Some(path),
            }
        }
        if let Some(path) = rlib.or(dynamic) {
            self.libraries.push(LibraryArtifact {
                crate_name,
                package_id: artifact.package_id,
                profile: artifact.profile,
                path,
            });
        }
    }

    /// Resolve `suite`'s `extern_crates[1..]` and `dev_deps` against the
    /// build graph and write the search-path argument file to
    /// `args_file`.
    ///
    /// Resolution is deterministic and never depends on file timestamps:
    ///
    /// 1. A crate name with one library in the graph resolves to it.
    /// 2. When several libraries share the name — typically the same
    ///    package built twice, once for the dylib and once (with the
    ///    `build-override` profile) for a proc macro or build script —
    ///    the library built with the primary dylib's profile wins, because
    ///    that is the copy the dylib links. Handing a fixture the other
    ///    copy makes every type that crosses into the dylib a mismatch.
    /// 3. If that still leaves several (for example two semver-incompatible
    ///    versions), the highest version wins, then the lexicographically
    ///    greatest package id and path. The choice is reported as a
    ///    warning because lihaaf cannot tell which copy the fixtures mean.
    ///
    /// Entries naming the dylib crate are skipped (the managed dylib is
    /// always passed), and duplicate entries collapse to one `--extern`.
    ///
    /// # Errors
    ///
    /// - [`Outcome::ConfigInvalid`] when an entry names no library in the
    ///   graph. Proceeding would make every fixture that uses the crate
    ///   fail with a crate-resolution error that `--bless` could record
    ///   as a snapshot.
    /// - [`Error::Io`] when the argument file cannot be written or a
    ///   directory path cannot be represented in it (non-UTF-8, or
    ///   containing a line break).
    pub fn fixture_dependencies(
        &self,
        dylib_crate: &str,
        suite: &Suite,
        args_file: &Path,
    ) -> Result<ResolvedDependencies, Error> {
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

        let dylib_name = dylib_crate.replace('-', "_");
        let requests = suite
            .extern_crates
            .iter()
            .skip(1)
            .map(|name| ("extern_crates", name))
            .chain(suite.dev_deps.iter().map(|name| ("dev_deps", name)));
        let mut seen = BTreeSet::new();
        let mut externs = Vec::new();
        for (key, requested) in requests {
            let crate_name = requested.replace('-', "_");
            if crate_name == dylib_name || !seen.insert(crate_name.clone()) {
                continue;
            }
            let chosen = match self.select_library(&crate_name) {
                Selection::Unique(library) => library,
                Selection::Ambiguous { chosen, others } => {
                    warnings.push(ambiguity_warning(
                        &suite.name,
                        key,
                        requested,
                        dylib_crate,
                        chosen,
                        &others,
                    ));
                    chosen
                }
                Selection::Missing => {
                    return Err(self.missing_extern_error(suite, key, requested, dylib_crate));
                }
            };
            externs.push(ResolvedExtern {
                name: crate_name,
                path: chosen.path.clone(),
            });
        }

        let search_path_args_file = if self.search_dirs.is_empty() {
            None
        } else {
            write_search_path_args(args_file, &self.search_dirs)?;
            Some(args_file.to_path_buf())
        };

        Ok(ResolvedDependencies {
            fixture: FixtureDependencies {
                search_path_args_file,
                externs,
                loader_dirs: self.loader_dirs.iter().cloned().collect(),
            },
            warnings,
        })
    }

    /// Apply the selection rules documented on
    /// [`Self::fixture_dependencies`] to one crate name.
    fn select_library(&self, crate_name: &str) -> Selection<'_> {
        let candidates: Vec<&LibraryArtifact> = self
            .libraries
            .iter()
            .filter(|library| library.crate_name == crate_name)
            .collect();
        match candidates.len() {
            0 => return Selection::Missing,
            1 => return Selection::Unique(candidates[0]),
            _ => {}
        }

        let same_profile: Vec<&LibraryArtifact> = candidates
            .iter()
            .copied()
            .filter(|library| library.profile.is_some() && library.profile == self.primary_profile)
            .collect();
        let mut pool = if same_profile.is_empty() {
            candidates
        } else {
            same_profile
        };
        if pool.len() == 1 {
            return Selection::Unique(pool[0]);
        }

        pool.sort_by(|a, b| selection_key(a).cmp(&selection_key(b)));
        let Some(chosen) = pool.pop() else {
            return Selection::Missing;
        };
        // Report the runners-up from the closest to the farthest.
        pool.reverse();
        Selection::Ambiguous {
            chosen,
            others: pool,
        }
    }

    /// Build the `CONFIG_INVALID` error for an entry with no library.
    fn missing_extern_error(
        &self,
        suite: &Suite,
        key: &str,
        requested: &str,
        dylib_crate: &str,
    ) -> Error {
        let crate_name = requested.replace('-', "_");
        let fix = if key == "extern_crates" {
            format!(
                "Fix: make `{requested}` a dependency of `{dylib_crate}`, or remove the entry. \
                 extern_crates entries are never collected from dev-dependencies."
            )
        } else if suite.build_targets.is_empty() {
            format!(
                "Fix: make `{requested}` a dependency of `{dylib_crate}`; if only the crate \
                 holding [package.metadata.lihaaf] depends on it (for example in \
                 [dev-dependencies]), set build_targets = [\"tests\"] on this suite so lihaaf \
                 builds it; otherwise remove the entry."
            )
        } else {
            "Fix: list the library name of the package, which may differ from the \
             [dev-dependencies] key, or remove the entry."
                .to_string()
        };
        let mut message = format!(
            "suite \"{suite_name}\": {key} entry \"{requested}\" matches no library in the \
             dependency graph Cargo built for `{dylib_crate}`.\n\
             Why this matters: lihaaf passes every extern_crates / dev_deps entry to each fixture \
             as an `--extern` flag. Without a library to point at, fixtures that use \
             `{crate_name}` would fail with crate-resolution errors instead of exercising \
             `{dylib_crate}`, and `--bless` would record those errors as snapshots.\n\
             {fix}",
            suite_name = suite.name,
        );

        // `write!` into a `String` cannot fail (`fmt::Write for String` is
        // infallible), so the `fmt::Result`s below are discarded.
        let mut hinted = BTreeSet::new();
        for library in &self.libraries {
            let Some(package) = library
                .package_id
                .as_deref()
                .and_then(package_name_and_version)
                .map(|(name, _)| name)
            else {
                continue;
            };
            if package.replace('-', "_") == crate_name
                && library.crate_name != crate_name
                && hinted.insert(library.crate_name.clone())
            {
                let _ = write!(
                    message,
                    "\nNote: package `{package}` provides the library `{}`; list that name instead.",
                    library.crate_name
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
        Error::Session(Outcome::ConfigInvalid { message })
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

/// Sort key for the last selection step: version, then package id, then
/// path. Larger sorts later; the largest wins.
fn selection_key(library: &LibraryArtifact) -> (Option<VersionKey>, Option<&str>, &Path) {
    let version = library
        .package_id
        .as_deref()
        .and_then(package_name_and_version)
        .and_then(|(_, version)| version_key(version));
    (
        version,
        library.package_id.as_deref(),
        library.path.as_path(),
    )
}

/// Render the warning for an ambiguous crate name.
fn ambiguity_warning(
    suite: &str,
    key: &str,
    requested: &str,
    dylib_crate: &str,
    chosen: &LibraryArtifact,
    others: &[&LibraryArtifact],
) -> String {
    let mut warning = format!(
        "suite \"{suite}\": {key} entry \"{requested}\" matches {} libraries in the dependency \
         graph Cargo built for `{dylib_crate}`; passing {}",
        others.len() + 1,
        describe_library(chosen)
    );
    // `write!` into a `String` cannot fail, so the results are discarded.
    for other in others {
        let _ = write!(warning, "; not passing {}", describe_library(other));
    }
    let _ = write!(
        warning,
        ". lihaaf cannot tell which copy fixtures mean, so values of this crate that cross into \
         `{dylib_crate}` may not type-check."
    );
    warning
}

/// `name@version (path)` when the package id parses, else `path`.
fn describe_library(library: &LibraryArtifact) -> String {
    match library
        .package_id
        .as_deref()
        .and_then(package_name_and_version)
    {
        Some((name, version)) => format!("{name}@{version} ({})", library.path.display()),
        None => library.path.display().to_string(),
    }
}

/// `(major, minor, patch, is_release)` — a release sorts above any
/// pre-release of the same version, as in semver precedence.
type VersionKey = (u64, u64, u64, bool);

/// Split a Cargo package id into package name and version.
///
/// Handles the package-id-spec form Cargo emits since 1.77
/// (`<source>#<name>@<version>`, or `<source>#<version>` when the name
/// equals the source's last path segment) and the earlier
/// `<name> <version> (<source>)` form.
fn package_name_and_version(package_id: &str) -> Option<(&str, &str)> {
    if let Some((source, fragment)) = package_id.rsplit_once('#') {
        if let Some((name, version)) = fragment.rsplit_once('@') {
            return Some((name, version));
        }
        let path = source.split('?').next().unwrap_or(source);
        let name = path.trim_end_matches('/').rsplit('/').next()?;
        return (!name.is_empty()).then_some((name, fragment));
    }
    let mut parts = package_id.split_whitespace();
    Some((parts.next()?, parts.next()?))
}

/// Parse `MAJOR.MINOR.PATCH[-PRE][+BUILD]` into a [`VersionKey`].
fn version_key(version: &str) -> Option<VersionKey> {
    let core = version.split('+').next()?;
    let (core, is_release) = match core.split_once('-') {
        Some((core, _pre)) => (core, false),
        None => (core, true),
    };
    let mut parts = core.split('.').map(|part| part.parse::<u64>().ok());
    let major = parts.next()??;
    let minor = parts.next()??;
    let patch = parts.next()??;
    if parts.next().is_some() {
        return None;
    }
    Some((major, minor, patch, is_release))
}

/// Write the rustc argument file holding one `-L dependency=<dir>` pair
/// per directory, one argument per line.
///
/// rustc reads `@<path>` files as UTF-8 and takes every line verbatim as
/// one argument, so a directory that is not valid UTF-8 or that contains
/// a line break cannot be represented; both are reported as I/O errors
/// rather than written in a mangled form.
fn write_search_path_args(path: &Path, dirs: &BTreeSet<PathBuf>) -> Result<(), Error> {
    let mut contents = String::new();
    for dir in dirs {
        let text = dir.to_str().filter(|text| !text.contains(['\n', '\r']));
        let Some(text) = text else {
            return Err(Error::io(
                std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "dependency directory is not valid UTF-8 or contains a line break",
                ),
                "writing the rustc dependency argument file",
                Some(dir.clone()),
            ));
        };
        contents.push_str("-L\ndependency=");
        contents.push_str(text);
        contents.push('\n');
    }
    crate::util::write_file_atomic(path, contents.as_bytes())
}

/// Where a suite's rustc dependency argument file lives:
/// `<workspace_target>/lihaaf/rustc-dependency-paths.args` for the
/// default suite, `rustc-dependency-paths-<suite>.args` for named suites
/// (mirroring the manifest naming). The file sits beside the manifest
/// rather than in the per-session temp directory so a `--verbose` rustc
/// command line stays re-runnable after the session ends.
pub fn dependency_args_path_for_suite(workspace_target: &Path, suite_name: &str) -> PathBuf {
    let lihaaf_dir = workspace_target.join("lihaaf");
    if suite_name == crate::config::DEFAULT_SUITE_NAME {
        lihaaf_dir.join("rustc-dependency-paths.args")
    } else {
        lihaaf_dir.join(format!("rustc-dependency-paths-{suite_name}.args"))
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
    /// Captured rustc identity, for the diagnostic if cargo can't find
    /// rustc.
    pub toolchain: &'a Toolchain,
}

/// Build the consumer crate as a release-mode dylib.
///
/// Returns the path of the cargo-emitted artifact in the dedicated
/// lihaaf target dir. The caller copies (or symlinks) this artifact to
/// `target/lihaaf/lib<crate>-current-<hash>.so` per the policy.
pub fn build(params: &BuildParams<'_>) -> Result<BuildOutput, Error> {
    std::fs::create_dir_all(params.target_dir).map_err(|e| {
        Error::io(
            e,
            "creating lihaaf-build target dir",
            Some(params.target_dir.to_path_buf()),
        )
    })?;

    // Compose the cargo invocation. `cargo rustc` is the subcommand
    // because it's the only one whose `--crate-type=dylib` overrides
    // `[lib]` without modifying the consumer's Cargo.toml — confirmed
    // by the inventory-on-dylib spike (the policy).
    let mut cmd = Command::new("cargo");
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

    for f in params.features {
        cmd.arg("--features").arg(f);
    }

    // `-C prefer-dynamic` is required for compile-time-link consumers
    // (per the spike's findings). RUSTFLAGS is part of cargo's
    // fingerprint hash; a dedicated target dir avoids thrashing the
    // adopter's normal `cargo build` cache.
    let prior_rustflags = std::env::var("RUSTFLAGS").unwrap_or_default();
    let new_rustflags = if prior_rustflags.is_empty() {
        "-C prefer-dynamic".to_string()
    } else {
        format!("{prior_rustflags} -C prefer-dynamic")
    };
    cmd.env("RUSTFLAGS", &new_rustflags);

    // Format the invocation for diagnostics. The Command's
    // shape (program + args + RUSTFLAGS env) is mirrored so the adopter
    // can paste it into a shell verbatim.
    let invocation = format!(
        "RUSTFLAGS={:?} cargo rustc -p {} --lib --release --crate-type=dylib \
         --message-format=json-render-diagnostics --manifest-path {:?} --target-dir {:?}{}",
        new_rustflags,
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
        program: "cargo".into(),
        source: e,
    })?;

    if !output.status.success() {
        return Err(Error::Session(Outcome::DylibBuildFailed {
            invocation,
            stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
        }));
    }

    let _ = params.toolchain;
    parse_build_output(
        &String::from_utf8_lossy(&output.stdout),
        params.crate_name,
        invocation,
    )
}

/// One `compiler-artifact` JSON message line. Cargo emits one per
/// compilation unit in the graph, including units that were already
/// fresh. The primary is the one whose package identity matches the
/// dylib_crate AND whose target crate-types include `"dylib"`.
#[derive(Debug, Deserialize)]
struct CompilerArtifact {
    reason: String,
    #[serde(default)]
    package_id: Option<String>,
    target: ArtifactTarget,
    /// Kept as an opaque value: the field set (and the type of
    /// `debuginfo`) varies across Cargo releases, and lihaaf only ever
    /// compares two profiles for equality.
    #[serde(default)]
    profile: Option<serde_json::Value>,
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
/// other library in the graph.
///
/// Used by both the default dylib build and the staged suite-workspace
/// build. The last matching primary message wins. Messages for fresh
/// units are recorded like any other: rustc still needs those libraries.
/// The primary's own directory joins the search paths, which keeps
/// parity with the shared `deps/` layout (where the dylib sat beside its
/// dependencies) for dependencies that link the dylib crate in turn.
///
/// # Errors
///
/// [`Outcome::DylibNotFound`] when no `compiler-artifact` message names a
/// `dylib` artifact for `crate_name`.
pub fn parse_build_output(
    stdout: &str,
    crate_name: &str,
    invocation: String,
) -> Result<BuildOutput, Error> {
    let mut primary: Option<(PathBuf, CompilerArtifact)> = None;
    let mut dependencies = DependencyArtifacts::default();
    for line in stdout.lines() {
        let Ok(artifact) = serde_json::from_str::<CompilerArtifact>(line) else {
            continue;
        };
        if artifact.reason != "compiler-artifact" {
            continue;
        }
        if artifact_matches_crate(&artifact, crate_name) && artifact_is_dylib(&artifact.target) {
            let dylib = artifact.filenames.iter().find(|path| {
                path.extension()
                    .and_then(|s| s.to_str())
                    .is_some_and(|ext| dylib_extensions().contains(&ext))
            });
            if let Some(path) = dylib.cloned() {
                primary = Some((path, artifact));
            }
            continue;
        }
        dependencies.record_unit(artifact);
    }
    let Some((cargo_dylib_path, primary)) = primary else {
        return Err(Error::Session(Outcome::DylibNotFound {
            invocation,
            crate_name: crate_name.to_string(),
        }));
    };
    for file in &primary.filenames {
        if let Some(dir) = file.parent() {
            dependencies.search_dirs.insert(dir.to_path_buf());
        }
    }
    dependencies.primary_profile = primary.profile;
    Ok(BuildOutput {
        cargo_dylib_path,
        dependencies,
    })
}

fn artifact_matches_crate(artifact: &CompilerArtifact, crate_name: &str) -> bool {
    if let Some(package_id) = artifact.package_id.as_deref() {
        return package_id_matches_crate(package_id, crate_name);
    }

    artifact.target.name == crate_name
}

fn artifact_is_dylib(target: &ArtifactTarget) -> bool {
    if !target.crate_types.is_empty() {
        return target.crate_types.iter().any(|k| k == "dylib");
    }

    target.kind.iter().any(|k| k == "dylib")
}

fn package_id_matches_crate(package_id: &str, crate_name: &str) -> bool {
    let Some((source, suffix)) = package_id.rsplit_once('#') else {
        return false;
    };
    if package_fragment_matches_crate(suffix, crate_name) {
        return true;
    }

    let source_tail = source
        .trim_end_matches('/')
        .rsplit('/')
        .next()
        .unwrap_or_default();
    package_fragment_matches_crate(source_tail, crate_name)
}

fn package_fragment_matches_crate(fragment: &str, crate_name: &str) -> bool {
    fragment == crate_name
        || fragment.replace('-', "_") == crate_name
        || fragment
            .strip_prefix(crate_name)
            .is_some_and(|rest| rest.starts_with('@'))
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

/// Where the lihaaf-managed copy lives.
///
/// `target/lihaaf/lib<crate>-current-<hash>.so` per the policy, with
/// `<hash>` recovered from the cargo-emitted filename
/// (`lib<crate>-<hash>.so`). If the filename doesn't carry a hash
/// (synthetic test paths), `0` is substituted.
pub fn managed_dylib_path(workspace_target: &Path, cargo_dylib: &Path) -> PathBuf {
    let lihaaf_dir = workspace_target.join("lihaaf");
    let stem = cargo_dylib
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("lib");
    let ext = cargo_dylib
        .extension()
        .and_then(|s| s.to_str())
        .unwrap_or("so");
    // `lib<crate>-<hash>` → `<crate>` + `<hash>`.
    let (crate_part, hash_part) = match stem.strip_prefix("lib") {
        Some(rest) => match rest.rfind('-') {
            Some(idx) => (&rest[..idx], &rest[idx + 1..]),
            None => (rest, "0"),
        },
        None => (stem, "0"),
    };
    lihaaf_dir.join(format!("lib{crate_part}-current-{hash_part}.{ext}"))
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

/// True when the build params look usable. Cheap pre-flight check.
#[allow(dead_code)]
pub fn validate_params(_params: &BuildParams<'_>, _suite: &Suite) -> Result<(), Error> {
    // Reserved for future invariants (e.g., dylib_crate is in the
    // workspace's metadata). v0.1 leaves this as a no-op; cargo itself
    // rejects unknown -p targets clearly.
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// `profile` as Cargo reports it for units of a `--release` build that
    /// the dylib links.
    fn release_profile() -> serde_json::Value {
        json!({"opt_level": "3", "debuginfo": 0, "debug_assertions": false,
               "overflow_checks": false, "test": false})
    }

    /// `profile` for the copies Cargo builds for proc macros and build
    /// scripts (`build-override`, opt-level 0 by default).
    fn build_override_profile() -> serde_json::Value {
        json!({"opt_level": "0", "debuginfo": 0, "debug_assertions": false,
               "overflow_checks": false, "test": false})
    }

    /// One `compiler-artifact` line in Cargo's shape.
    fn artifact_line(
        package_id: &str,
        name: &str,
        crate_types: &[&str],
        profile: serde_json::Value,
        files: &[PathBuf],
    ) -> String {
        json!({
            "reason": "compiler-artifact",
            "package_id": package_id,
            "target": {"kind": crate_types, "crate_types": crate_types, "name": name},
            "profile": profile,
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
        }
    }

    fn config_invalid_message(err: Error) -> String {
        match err {
            Error::Session(Outcome::ConfigInvalid { message }) => message,
            other => panic!("expected CONFIG_INVALID, got {other:?}"),
        }
    }

    /// Files of the probe graph `consumer` (dylib) → `leaf` (lib) +
    /// `macros` (proc-macro) → `leaf`, which is the shape that makes
    /// Cargo build `leaf` twice: once for the dylib and once, with the
    /// `build-override` profile, for the proc macro.
    struct ProbeGraph {
        stream: String,
        target_leaf: PathBuf,
        host_leaf: PathBuf,
        macros: PathBuf,
        primary: PathBuf,
    }

    /// Lay the probe graph out the way a given Cargo release does.
    /// `unit_dir(package, hash)` names the directory a unit's outputs
    /// land in.
    fn probe_graph(root: &Path, unit_dir: impl Fn(&str, &str) -> PathBuf) -> ProbeGraph {
        let ext = dylib_extensions()[0];
        // Hashes chosen so the host copy's path sorts AFTER the target
        // copy's: a path-order tie-break would pick the wrong copy.
        let (target_hash, host_hash) = ("62a5dd789d0d96db", "d045c74b1e14c48f");
        let leaf_files = |hash: &str| {
            let dir = unit_dir("leaf", hash);
            vec![
                touch(dir.join(format!("libleaf-{hash}.rlib"))),
                touch(dir.join(format!("libleaf-{hash}.rmeta"))),
            ]
        };
        let host_files = leaf_files(host_hash);
        let target_files = leaf_files(target_hash);
        // The host copy is also NEWER: an mtime rule would pick it too.
        set_mtime(&target_files[0], 1_000);
        set_mtime(&host_files[0], 2_000);
        let macros = touch(
            unit_dir("macros", "55e0da91633a19d2")
                .join(format!("libmacros-55e0da91633a19d2.{ext}")),
        );
        let primary = touch(root.join("release").join(format!("libconsumer.{ext}")));
        let leaf_id = "path+file:///work/leaf#0.3.1";
        let stream = [
            artifact_line(
                leaf_id,
                "leaf",
                &["lib"],
                build_override_profile(),
                &host_files,
            ),
            artifact_line(leaf_id, "leaf", &["lib"], release_profile(), &target_files),
            artifact_line(
                "path+file:///work/macros#0.2.0",
                "macros",
                &["proc-macro"],
                build_override_profile(),
                std::slice::from_ref(&macros),
            ),
            artifact_line(
                "path+file:///work/consumer#0.1.0",
                "consumer",
                &["dylib"],
                release_profile(),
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
    fn assert_probe_resolution(graph: &ProbeGraph, expected_dirs: BTreeSet<PathBuf>) {
        let output = parse_build_output(&graph.stream, "consumer", String::new()).unwrap();
        assert_eq!(output.cargo_dylib_path, graph.primary);
        assert_eq!(output.dependencies.search_dirs, expected_dirs);

        let args = tempfile::tempdir().unwrap();
        let args_file = args.path().join("lihaaf/rustc-dependency-paths.args");
        let resolved = output
            .dependencies
            .fixture_dependencies(
                "consumer",
                &suite(&["consumer", "macros"], &["leaf"]),
                &args_file,
            )
            .unwrap();
        assert!(resolved.warnings.is_empty(), "{:?}", resolved.warnings);
        assert_eq!(
            resolved.fixture.externs,
            vec![
                ResolvedExtern {
                    name: "macros".into(),
                    path: graph.macros.canonicalize().unwrap(),
                },
                ResolvedExtern {
                    name: "leaf".into(),
                    path: graph.target_leaf.canonicalize().unwrap(),
                },
            ],
            "the dylib's own copy of `leaf` must win over the newer host copy at {}",
            graph.host_leaf.display()
        );
        assert!(resolved.fixture.loader_dirs.is_empty());
        assert_eq!(
            resolved.fixture.search_path_args_file.as_deref(),
            Some(args_file.as_path())
        );
        let expected_args: String = expected_dirs
            .iter()
            .map(|dir| format!("-L\ndependency={}\n", dir.display()))
            .collect();
        assert_eq!(std::fs::read_to_string(&args_file).unwrap(), expected_args);
    }

    #[test]
    fn per_unit_layout_resolves_from_artifact_messages() {
        // Cargo 1.100+: every unit gets `<profile>/build/<pkg>/<hash>/out/`.
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().to_path_buf();
        let unit_dir = |package: &str, hash: &str| {
            root.join("release/build")
                .join(package)
                .join(hash)
                .join("out")
        };
        let graph = probe_graph(&root, unit_dir);
        assert_probe_resolution(
            &graph,
            BTreeSet::from([
                root.join("release"),
                unit_dir("leaf", "62a5dd789d0d96db"),
                unit_dir("leaf", "d045c74b1e14c48f"),
                unit_dir("macros", "55e0da91633a19d2"),
            ]),
        );
    }

    #[test]
    fn shared_deps_layout_resolves_from_artifact_messages() {
        // Cargo before 1.100: every unit shares `<profile>/deps/`, and the
        // dylib is uplifted into `<profile>/`.
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().to_path_buf();
        let deps = root.join("release/deps");
        let graph = probe_graph(&root, |_, _| deps.clone());
        // A leftover from an earlier build (another feature set or
        // toolchain) shares the directory, is newer, and sorts last. It is
        // not in this build's messages, so it must never be chosen.
        let stale = touch(deps.join("libleaf-ffffffffffffffff.rlib"));
        set_mtime(&stale, 3_000);
        assert_probe_resolution(&graph, BTreeSet::from([root.join("release"), deps.clone()]));
    }

    #[test]
    fn relocated_build_dir_resolves_outside_the_target_dir() {
        // A configured `build-dir` puts units outside the target directory
        // while the dylib is still uplifted into it.
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("target");
        let build_dir = tmp.path().join("build cache");
        let unit_dir = |package: &str, hash: &str| {
            build_dir
                .join("release/build")
                .join(package)
                .join(hash)
                .join("out")
        };
        let graph = probe_graph(&root, unit_dir);
        assert_probe_resolution(
            &graph,
            BTreeSet::from([
                root.join("release"),
                unit_dir("leaf", "62a5dd789d0d96db"),
                unit_dir("leaf", "d045c74b1e14c48f"),
                unit_dir("macros", "55e0da91633a19d2"),
            ]),
        );
    }

    #[test]
    fn only_linkable_rust_libraries_are_recorded() {
        let tmp = tempfile::tempdir().unwrap();
        let ext = dylib_extensions()[0];
        let unit = |name: &str| tmp.path().join("build").join(name);
        let wasm_rlib = touch(unit("wasm").join("libwasm.rlib"));
        let wasm_cdylib = touch(unit("wasm").join(format!("libwasm.{ext}")));
        let rust_dylib = touch(unit("shared").join(format!("libshared.{ext}")));
        let build_script = touch(unit("script").join("build_script_build"));
        let rmeta_only = touch(unit("meta").join("libmeta.rmeta"));
        let primary = touch(tmp.path().join(format!("libconsumer.{ext}")));
        let stream = [
            artifact_line(
                "path+file:///w/wasm#0.1.0",
                "wasm",
                &["rlib", "cdylib"],
                release_profile(),
                &[wasm_rlib.clone(), wasm_cdylib],
            ),
            artifact_line(
                "path+file:///w/shared#0.1.0",
                "shared",
                &["dylib"],
                release_profile(),
                &[rust_dylib],
            ),
            artifact_line(
                "path+file:///w/script#0.1.0",
                "build-script-build",
                &["custom-build"],
                release_profile(),
                &[build_script],
            ),
            artifact_line(
                "path+file:///w/meta#0.1.0",
                "meta",
                &["lib"],
                release_profile(),
                &[rmeta_only],
            ),
            artifact_line(
                "path+file:///w/consumer#0.1.0",
                "consumer",
                &["dylib"],
                release_profile(),
                &[primary],
            ),
        ]
        .join("\n");
        let deps = parse_build_output(&stream, "consumer", String::new())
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
        // Only Rust dylib dependencies need the dynamic linker's help.
        assert_eq!(deps.loader_dirs, BTreeSet::from([unit("shared")]));
        assert_eq!(
            deps.search_dirs,
            BTreeSet::from([tmp.path().to_path_buf(), unit("wasm"), unit("shared")])
        );
    }

    #[test]
    fn missing_dev_dep_fails_loudly_with_fix_guidance() {
        let tmp = tempfile::tempdir().unwrap();
        let graph = probe_graph(tmp.path(), |package, hash| {
            tmp.path().join("build").join(package).join(hash)
        });
        let deps = parse_build_output(&graph.stream, "consumer", String::new())
            .unwrap()
            .dependencies;
        let args_file = tmp.path().join("args");
        let err = deps
            .fixture_dependencies(
                "consumer",
                &suite(&["consumer"], &["leaf", "absent"]),
                &args_file,
            )
            .unwrap_err();
        let message = config_invalid_message(err);
        assert!(
            message.contains("suite \"default\": dev_deps entry \"absent\""),
            "{message}"
        );
        assert!(message.contains("matches no library"), "{message}");
        assert!(message.contains("Why this matters:"), "{message}");
        assert!(message.contains("build_targets = [\"tests\"]"), "{message}");
        assert!(
            !args_file.exists(),
            "nothing is written for a failed resolution"
        );
    }

    #[test]
    fn missing_extern_crate_says_extern_crates_are_not_collected() {
        let tmp = tempfile::tempdir().unwrap();
        let graph = probe_graph(tmp.path(), |package, hash| {
            tmp.path().join("build").join(package).join(hash)
        });
        let deps = parse_build_output(&graph.stream, "consumer", String::new())
            .unwrap()
            .dependencies;
        let err = deps
            .fixture_dependencies(
                "consumer",
                &suite(&["consumer", "consumer-derive"], &[]),
                &tmp.path().join("args"),
            )
            .unwrap_err();
        let message = config_invalid_message(err);
        assert!(
            message.contains("extern_crates entry \"consumer-derive\""),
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
        let ext = dylib_extensions()[0];
        let md5 = touch(tmp.path().join("build/md5/libmd5-1.rlib"));
        let primary = touch(tmp.path().join(format!("libconsumer.{ext}")));
        let stream = [
            artifact_line(
                "registry+https://github.com/rust-lang/crates.io-index#md-5@0.10.6",
                "md5",
                &["lib"],
                release_profile(),
                &[md5],
            ),
            artifact_line(
                "path+file:///w/consumer#0.1.0",
                "consumer",
                &["dylib"],
                release_profile(),
                &[primary],
            ),
        ]
        .join("\n");
        let deps = parse_build_output(&stream, "consumer", String::new())
            .unwrap()
            .dependencies;
        let mut staged = suite(&["consumer"], &["md-5"]);
        staged.build_targets = crate::config::BuildTargets::try_from(vec!["tests".into()]).unwrap();
        let message = config_invalid_message(
            deps.fixture_dependencies("consumer", &staged, &tmp.path().join("args"))
                .unwrap_err(),
        );
        assert!(
            message.contains("package `md-5` provides the library `md5`"),
            "{message}"
        );
        assert!(message.contains("list the library name"), "{message}");
    }

    #[test]
    fn ambiguous_versions_pick_the_highest_semver_and_warn() {
        let tmp = tempfile::tempdir().unwrap();
        let ext = dylib_extensions()[0];
        let old = touch(tmp.path().join("build/rand_core-a/librand_core-a.rlib"));
        let new = touch(tmp.path().join("build/rand_core-b/librand_core-b.rlib"));
        let primary = touch(tmp.path().join(format!("libconsumer.{ext}")));
        let registry = "registry+https://github.com/rust-lang/crates.io-index";
        let stream = [
            // 0.10.1 sorts BELOW 0.6.4 as a string; semver order must win.
            artifact_line(
                &format!("{registry}#rand_core@0.10.1"),
                "rand_core",
                &["lib"],
                release_profile(),
                std::slice::from_ref(&new),
            ),
            artifact_line(
                &format!("{registry}#rand_core@0.6.4"),
                "rand_core",
                &["lib"],
                release_profile(),
                std::slice::from_ref(&old),
            ),
            artifact_line(
                "path+file:///w/consumer#0.1.0",
                "consumer",
                &["dylib"],
                release_profile(),
                &[primary],
            ),
        ]
        .join("\n");
        let deps = parse_build_output(&stream, "consumer", String::new())
            .unwrap()
            .dependencies;
        let resolved = deps
            .fixture_dependencies(
                "consumer",
                &suite(&["consumer"], &["rand_core"]),
                &tmp.path().join("args"),
            )
            .unwrap();
        assert_eq!(
            resolved.fixture.externs[0].path,
            new.canonicalize().unwrap()
        );
        assert_eq!(resolved.warnings.len(), 1, "{:?}", resolved.warnings);
        let warning = &resolved.warnings[0];
        assert!(
            warning.contains("dev_deps entry \"rand_core\" matches 2 libraries"),
            "{warning}"
        );
        assert!(warning.contains("passing rand_core@0.10.1"), "{warning}");
        assert!(warning.contains("not passing rand_core@0.6.4"), "{warning}");
    }

    #[test]
    fn dylib_crate_and_duplicate_entries_collapse() {
        let tmp = tempfile::tempdir().unwrap();
        let graph = probe_graph(tmp.path(), |package, hash| {
            tmp.path().join("build").join(package).join(hash)
        });
        let deps = parse_build_output(&graph.stream, "consumer", String::new())
            .unwrap()
            .dependencies;
        let resolved = deps
            .fixture_dependencies(
                "consumer",
                // `consumer` is always the managed dylib; `leaf` is
                // requested three times across both keys.
                &suite(&["consumer", "leaf"], &["consumer", "leaf", "leaf"]),
                &tmp.path().join("args"),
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
        let deps_dir = tmp.path().join("deps");
        let outside = touch(tmp.path().join("outside/libdemo-abc.rlib"));
        std::fs::create_dir(&deps_dir).unwrap();
        let linked = deps_dir.join("libdemo-abc.rlib");
        symlink(&outside, &linked).unwrap();
        let primary = touch(
            tmp.path()
                .join(format!("libconsumer.{}", dylib_extensions()[0])),
        );
        let stream = [
            artifact_line(
                "path+file:///w/demo#0.1.0",
                "demo",
                &["lib"],
                release_profile(),
                &[linked],
            ),
            artifact_line(
                "path+file:///w/consumer#0.1.0",
                "consumer",
                &["dylib"],
                release_profile(),
                &[primary],
            ),
        ]
        .join("\n");
        let deps = parse_build_output(&stream, "consumer", String::new())
            .unwrap()
            .dependencies;
        assert!(deps.libraries.is_empty());
        assert!(!deps.search_dirs.contains(&deps_dir));

        // Not requested: the run continues with a warning.
        let resolved = deps
            .fixture_dependencies(
                "consumer",
                &suite(&["consumer"], &[]),
                &tmp.path().join("args"),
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
            deps.fixture_dependencies(
                "consumer",
                &suite(&["consumer"], &["demo"]),
                &tmp.path().join("args"),
            )
            .unwrap_err(),
        );
        assert!(message.contains("could not use it"), "{message}");
        assert!(message.contains("symbolic link"), "{message}");
    }

    #[test]
    fn empty_graph_writes_no_argument_file() {
        let tmp = tempfile::tempdir().unwrap();
        let args_file = tmp.path().join("args");
        let resolved = DependencyArtifacts::default()
            .fixture_dependencies("consumer", &suite(&["consumer"], &[]), &args_file)
            .unwrap();
        assert!(resolved.fixture.search_path_args_file.is_none());
        assert!(resolved.fixture.externs.is_empty());
        assert!(!args_file.exists());
    }

    #[test]
    fn argument_file_rejects_paths_rustc_cannot_read_back() {
        let tmp = tempfile::tempdir().unwrap();
        let args_file = tmp.path().join("args");
        let dirs = BTreeSet::from([PathBuf::from("/tmp/line\nbreak")]);
        match write_search_path_args(&args_file, &dirs) {
            Err(Error::Io { context, .. }) => {
                assert!(context.contains("argument file"), "{context}")
            }
            other => panic!("expected an I/O error, got {other:?}"),
        }
        assert!(!args_file.exists());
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
            ("", None),
        ];
        for (id, expected) in cases {
            assert_eq!(package_name_and_version(id), expected, "{id}");
        }
    }

    #[test]
    fn version_keys_follow_semver_precedence() {
        assert!(version_key("0.10.1") > version_key("0.6.4"));
        assert!(version_key("1.0.0") > version_key("1.0.0-rc.1"));
        assert_eq!(version_key("1.2.3+build.5"), Some((1, 2, 3, true)));
        assert_eq!(version_key("1.2"), None);
        assert_eq!(version_key("1.2.3.4"), None);
        assert_eq!(version_key("x.y.z"), None);
    }

    #[test]
    fn dependency_args_paths_mirror_manifest_naming() {
        let target = Path::new("/p/target");
        assert_eq!(
            dependency_args_path_for_suite(target, crate::config::DEFAULT_SUITE_NAME),
            PathBuf::from("/p/target/lihaaf/rustc-dependency-paths.args")
        );
        assert_eq!(
            dependency_args_path_for_suite(target, "spatial"),
            PathBuf::from("/p/target/lihaaf/rustc-dependency-paths-spatial.args")
        );
    }

    fn parse_dylib_path(stdout: &str, crate_name: &str) -> Option<PathBuf> {
        parse_build_output(stdout, crate_name, String::new())
            .ok()
            .map(|out| out.cargo_dylib_path)
    }

    #[test]
    fn parse_dylib_path_picks_dylib_crate_type_and_extension() {
        // Linux: `.so`. The test bakes an artifact line; the parser must pick
        // the first `.so` listed in `filenames`.
        #[cfg(target_os = "linux")]
        let line = r#"{"reason":"compiler-artifact","package_id":"path+file:///p#consumer@0.1.0","target":{"name":"consumer","kind":["lib"],"crate_types":["rlib","dylib"]},"filenames":["/p/target/release/deps/libconsumer-abc.so"]}"#;
        #[cfg(target_os = "macos")]
        let line = r#"{"reason":"compiler-artifact","package_id":"path+file:///p#consumer@0.1.0","target":{"name":"consumer","kind":["lib"],"crate_types":["rlib","dylib"]},"filenames":["/p/target/release/deps/libconsumer-abc.dylib"]}"#;
        #[cfg(target_os = "windows")]
        let line = r#"{"reason":"compiler-artifact","package_id":"path+file:///p#consumer@0.1.0","target":{"name":"consumer","kind":["lib"],"crate_types":["rlib","dylib"]},"filenames":["C:/p/target/release/deps/consumer-abc.dll"]}"#;
        #[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "windows")))]
        let line = r#"{"reason":"compiler-artifact","package_id":"path+file:///p#consumer@0.1.0","target":{"name":"consumer","kind":["lib"],"crate_types":["rlib","dylib"]},"filenames":["/p/target/release/deps/libconsumer-abc.so"]}"#;

        let path = parse_dylib_path(line, "consumer").unwrap();
        assert!(path.to_string_lossy().contains("consumer-abc"));
    }

    #[test]
    fn parse_dylib_path_skips_unrelated_artifacts() {
        let stream = "\
{\"reason\":\"compiler-artifact\",\"target\":{\"name\":\"unrelated\",\"kind\":[\"lib\"]},\"filenames\":[\"/p/x.rlib\"]}
{\"reason\":\"compiler-artifact\",\"target\":{\"name\":\"consumer\",\"kind\":[\"lib\"]},\"filenames\":[\"/p/libconsumer.rlib\"]}
{\"reason\":\"compiler-artifact\",\"target\":{\"name\":\"consumer\",\"kind\":[\"dylib\"]},\"filenames\":[\"/p/libconsumer-abc.so\"]}
";
        // On non-Linux the test still expects the dylib kind to be picked
        // — the extension match guards platform-correctness in the real
        // path, but for parser unit tests `.so` is treated as accepted
        // because the test fixture string says so. Skip on Windows.
        #[cfg(target_os = "windows")]
        let _ = stream;
        #[cfg(not(target_os = "windows"))]
        {
            let p = parse_dylib_path(stream, "consumer").unwrap();
            assert!(p.to_string_lossy().ends_with(".so"));
        }
    }

    #[test]
    fn parse_dylib_path_can_match_package_id_when_lib_target_name_differs() {
        let stream = r#"{"reason":"compiler-artifact","package_id":"path+file:///p#consumer@0.1.0","target":{"name":"consumer_lib","kind":["lib"],"crate_types":["rlib","dylib"]},"filenames":["/p/libconsumer_lib-abc.so"]}"#;
        #[cfg(target_os = "windows")]
        let _ = stream;
        #[cfg(not(target_os = "windows"))]
        {
            let p = parse_dylib_path(stream, "consumer").unwrap();
            assert!(p.to_string_lossy().ends_with(".so"));
        }
    }

    #[test]
    fn parse_dylib_path_prefers_package_id_over_target_name_collision() {
        let ext = dylib_extensions()[0];
        let stream = format!(
            "\
{{\"reason\":\"compiler-artifact\",\"package_id\":\"path+file:///p#consumer@0.1.0\",\"target\":{{\"name\":\"consumer_lib\",\"kind\":[\"lib\"],\"crate_types\":[\"rlib\",\"dylib\"]}},\"filenames\":[\"/p/libconsumer_lib-right.{ext}\"]}}
{{\"reason\":\"compiler-artifact\",\"package_id\":\"path+file:///p#other@0.1.0\",\"target\":{{\"name\":\"consumer\",\"kind\":[\"lib\"],\"crate_types\":[\"rlib\",\"dylib\"]}},\"filenames\":[\"/p/libconsumer-wrong.{ext}\"]}}
"
        );

        let p = parse_dylib_path(&stream, "consumer").unwrap();
        assert!(p.to_string_lossy().contains("right"));
    }

    #[test]
    fn parse_dylib_path_uses_crate_types_when_cargo_provides_them() {
        let ext = dylib_extensions()[0];
        let stream = format!(
            r#"{{"reason":"compiler-artifact","package_id":"path+file:///p#consumer@0.1.0","target":{{"name":"consumer","kind":["dylib"],"crate_types":["rlib"]}},"filenames":["/p/libconsumer-not-dylib.{ext}"]}}"#
        );

        assert!(parse_dylib_path(&stream, "consumer").is_none());
    }

    #[test]
    fn parse_dylib_path_matches_path_package_id_source_tail() {
        let ext = dylib_extensions()[0];
        let stream = format!(
            r#"{{"reason":"compiler-artifact","package_id":"path+file:///workspace/consumer#0.1.0","target":{{"name":"consumer","kind":["dylib"],"crate_types":["dylib"]}},"filenames":["/p/libconsumer.{ext}"]}}"#
        );

        let p = parse_dylib_path(&stream, "consumer").unwrap();
        assert!(p.to_string_lossy().contains("libconsumer"));
    }

    #[test]
    fn managed_dylib_path_preserves_hash() {
        let p = managed_dylib_path(
            Path::new("/p/target"),
            Path::new("/p/target/release/deps/libconsumer-abc123.so"),
        );
        assert!(p.ends_with("libconsumer-current-abc123.so"));
        assert!(p.starts_with("/p/target/lihaaf"));
    }

    #[test]
    fn managed_dylib_path_handles_missing_hash() {
        let p = managed_dylib_path(
            Path::new("/p/target"),
            Path::new("/p/target/release/deps/libconsumer.so"),
        );
        assert!(p.ends_with("libconsumer-current-0.so"));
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
}
