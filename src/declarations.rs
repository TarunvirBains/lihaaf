//! Dependency declarations read with `cargo metadata`.
//!
//! The build graph (see [`crate::dylib::DependencyArtifacts`]) says which
//! libraries Cargo built; it does not say which of them a package
//! declares, under which name it refers to them, nor why an expected
//! dependency is absent. The declarations in the `Cargo.toml` of the
//! dylib package and of the package holding `[package.metadata.lihaaf]`
//! answer all three:
//!
//! - a declaration names exactly one built library: its package, from its
//!   source (the directory of a path dependency, the registry or git
//!   repository otherwise), at a version its requirement accepts — so a
//!   declared dependency is never confused with another version of the
//!   same crate elsewhere in the graph;
//! - a dependency key that renames a package (`alias = { package =
//!   "realpkg" }`) is the name fixtures use for it;
//! - an entry that resolves to nothing can be traced to an optional
//!   dependency the suite's features do not enable, a dependency declared
//!   only for another platform, a `[dev-dependencies]` or
//!   `[build-dependencies]` entry the suite build does not link, or no
//!   declaration at all — and the error can say which.
//!
//! `cargo metadata --no-deps` reports exactly these declarations with
//! workspace inheritance (`{ workspace = true }`) already resolved, needs
//! no dependency resolution, and never touches the network. lihaaf never
//! asks Cargo for the full resolve graph: that requires the sources of
//! every dependency, dev-dependencies included, which an offline build
//! that never compiles them does not have.
//!
//! Runs of the same kind, one per workspace reached, find the packages
//! outside the workspace that path dependencies name, transitively
//! ([`PathPackage`]): the session keeps every one of them out of the
//! directories it removes and recreates.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::Deserialize;

use crate::error::{Error, Outcome};
use crate::toolchain::Toolchain;

/// The declarations of the packages a suite's resolution consults.
#[derive(Debug, Clone, Default)]
pub(crate) struct Declarations {
    /// The `dylib_crate` package, when `cargo metadata` could see it.
    pub(crate) dylib: Option<PackageDeclarations>,
    /// The package whose `Cargo.toml` holds `[package.metadata.lihaaf]`,
    /// when it is not the dylib package.
    pub(crate) metadata: Option<PackageDeclarations>,
    /// For a `build_targets = ["tests"]` suite, the staged workspace's
    /// declarations — the ones Cargo actually built (see
    /// [`load_staged`]).
    pub(crate) staged: Option<StagedDeclarations>,
}

/// The two packages of a staged suite workspace whose declarations name
/// the libraries the suite build compiled. Their path dependencies point
/// at the staged copies Cargo built, not at the original directories.
#[derive(Debug, Clone)]
pub(crate) struct StagedDeclarations {
    /// The staged dylib package (same name and `[dependencies]` as the
    /// original, path dependencies rewritten).
    pub(crate) dylib: PackageDeclarations,
    /// The dev-dependency collector, whose `[dependencies]` are the
    /// `[dev-dependencies]` entries the suite's `dev_deps` names, under
    /// their original keys.
    pub(crate) collector: PackageDeclarations,
}

/// Which declarations of a suite build a [`LinkedDeclaration`] belongs
/// to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum LinkGroup {
    /// A `[dependencies]` entry of the dylib package.
    Dylib,
    /// A `[dev-dependencies]` entry a `build_targets = ["tests"]` suite
    /// collects.
    Collected,
}

/// A declaration whose package the suite build compiles, with what the
/// messages about it need.
#[derive(Debug, Clone, Copy)]
pub(crate) struct LinkedDeclaration<'a> {
    /// The declaration, with the source path Cargo built it from.
    pub(crate) dep: &'a DeclaredDependency,
    /// The package whose `Cargo.toml` declares it (the original one for a
    /// staged suite), for messages and its feature table.
    pub(crate) declarer: &'a PackageDeclarations,
    /// The package Cargo built with this declaration: the declarer, or for
    /// a staged suite the staged dylib package or the dev-dependency
    /// collector. Its entry in the build's lockfile lists the package the
    /// declaration resolved to (see [`crate::lockfile`]).
    pub(crate) built_by: &'a PackageDeclarations,
    /// Which part of the build it belongs to.
    pub(crate) group: LinkGroup,
}

impl LinkedDeclaration<'_> {
    /// Where it is declared, as written in the declarer's `Cargo.toml`.
    /// A collected entry is in `[dev-dependencies]`, even though the
    /// staged collector lists it under `[dependencies]`.
    pub(crate) fn table(&self) -> String {
        match self.group {
            LinkGroup::Dylib => self.dep.table(),
            LinkGroup::Collected => DependencyKind::Dev.table().to_string(),
        }
    }
}

/// One package's dependency declarations and feature table.
#[derive(Debug, Clone, Default)]
pub(crate) struct PackageDeclarations {
    /// The package name.
    pub(crate) name: String,
    /// The package version.
    pub(crate) version: String,
    /// `[features]`: feature name → what it enables.
    pub(crate) features: BTreeMap<String, Vec<String>>,
    /// Every `[dependencies]`, `[dev-dependencies]`, and
    /// `[build-dependencies]` entry, including target-specific ones.
    pub(crate) dependencies: Vec<DeclaredDependency>,
}

/// Which table a dependency is declared in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DependencyKind {
    /// `[dependencies]`.
    Normal,
    /// `[dev-dependencies]`.
    Dev,
    /// `[build-dependencies]`.
    Build,
}

impl DependencyKind {
    /// The table name, as written in `Cargo.toml`.
    pub(crate) fn table(self) -> &'static str {
        match self {
            Self::Normal => "[dependencies]",
            Self::Dev => "[dev-dependencies]",
            Self::Build => "[build-dependencies]",
        }
    }
}

/// One declared dependency.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DeclaredDependency {
    /// The package it names.
    pub(crate) package: String,
    /// The key it is declared under, when that differs from the package
    /// name (`alias = { package = "realpkg" }`).
    pub(crate) rename: Option<String>,
    /// Which table declares it.
    pub(crate) kind: DependencyKind,
    /// The platform it is restricted to (`cfg(windows)`, a triple), when
    /// declared under `[target.<platform>.*]`.
    pub(crate) target: Option<String>,
    /// `optional = true`.
    pub(crate) optional: bool,
    /// The version requirement (`*` when it names none).
    pub(crate) req: Requirement,
    /// The source a registry or git dependency names, in Cargo's spelling
    /// (`registry+https://github.com/rust-lang/crates.io-index`); `None`
    /// for a path dependency.
    pub(crate) source: Option<String>,
    /// The directory of a path dependency, absolute.
    pub(crate) path: Option<PathBuf>,
}

impl DeclaredDependency {
    /// The key it is declared under in `Cargo.toml`: the rename, or the
    /// package name.
    pub(crate) fn key(&self) -> &str {
        self.rename.as_deref().unwrap_or(&self.package)
    }

    /// True when `crate_name` (rustc spelling) is this dependency's key.
    pub(crate) fn has_key(&self, crate_name: &str) -> bool {
        self.key().replace('-', "_") == crate_name
    }

    /// True when this is a renamed dependency of the package `crate_name`
    /// (rustc spelling).
    pub(crate) fn renames_package(&self, crate_name: &str) -> bool {
        self.rename.is_some() && self.package.replace('-', "_") == crate_name
    }

    /// True when `crate_name` (rustc spelling) is this dependency's key or
    /// package name.
    pub(crate) fn mentions(&self, crate_name: &str) -> bool {
        self.has_key(crate_name) || self.package.replace('-', "_") == crate_name
    }

    /// Where it is declared, as written in `Cargo.toml`
    /// (`[target.'cfg(windows)'.dependencies]`).
    pub(crate) fn table(&self) -> String {
        match &self.target {
            Some(target) => format!(
                "[target.'{target}'.{}]",
                self.kind
                    .table()
                    .trim_start_matches('[')
                    .trim_end_matches(']')
            ),
            None => self.kind.table().to_string(),
        }
    }

    /// How it names its package, for messages: `` `key` (package `p`, path
    /// /x/p, version `*`) ``.
    pub(crate) fn describe(&self) -> String {
        let mut parts = Vec::new();
        if self.rename.is_some() {
            parts.push(format!("package `{}`", self.package));
        }
        match (&self.path, &self.source) {
            (Some(path), _) => parts.push(format!("path {}", path.display())),
            (None, Some(source)) => parts.push(format!("source {source}")),
            (None, None) => {}
        }
        parts.push(format!("version `{}`", self.req));
        format!("`{}` ({})", self.key(), parts.join(", "))
    }
}

/// A dependency's version requirement, matched the way Cargo matches it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Requirement {
    /// `*`: Cargo accepts any version, pre-releases included (a path or
    /// git dependency without a `version`).
    Any,
    /// Any other requirement, with semver's rules (a pre-release matches
    /// only a comparator that names the same `MAJOR.MINOR.PATCH`).
    Req(semver::VersionReq),
    /// A requirement lihaaf cannot read (Cargo writes requirements in the
    /// grammar `semver` parses, so this is unexpected). It narrows nothing:
    /// every version may match, so where it would decide between builds,
    /// the entry is ambiguous rather than resolved by a guess.
    Unreadable(String),
}

impl Requirement {
    /// Parse Cargo's spelling of a requirement. One that does not parse is
    /// kept as written ([`Requirement::Unreadable`]).
    pub(crate) fn parse(text: &str) -> Self {
        match text.trim() {
            "*" | "" => Self::Any,
            text => semver::VersionReq::parse(text)
                .map_or_else(|_| Self::Unreadable(text.to_string()), Self::Req),
        }
    }

    /// True when `version` (as in a Cargo package id) may satisfy the
    /// requirement. A version that does not parse satisfies only `*` and
    /// an unreadable requirement.
    pub(crate) fn matches(&self, version: &str) -> bool {
        match self {
            Self::Any | Self::Unreadable(_) => true,
            Self::Req(req) => semver::Version::parse(version).is_ok_and(|v| req.matches(&v)),
        }
    }
}

impl std::fmt::Display for Requirement {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Any => f.write_str("*"),
            Self::Req(req) => write!(f, "{req}"),
            Self::Unreadable(text) => f.write_str(text),
        }
    }
}

impl PackageDeclarations {
    /// Features of this package that enable the optional dependency
    /// declared under `key` directly: those listing `dep:<key>`, `<key>`,
    /// or `<key>/<feature>`, plus the implicit feature Cargo creates for an
    /// optional dependency no feature names with `dep:`. A weak
    /// `<key>?/<feature>` only adds a feature to the dependency if
    /// something else enables it, so it does not count.
    pub(crate) fn features_enabling(&self, key: &str) -> Vec<String> {
        let explicit = format!("dep:{key}");
        let mut enabling: Vec<String> = self
            .features
            .iter()
            .filter(|(_, enables)| {
                enables.iter().any(|item| {
                    item == &explicit
                        || item == key
                        || item.split_once('/').is_some_and(|(dep, _)| dep == key)
                })
            })
            .map(|(feature, _)| feature.clone())
            .collect();
        let named_with_dep = self
            .features
            .values()
            .flatten()
            .any(|item| item == &explicit);
        if !named_with_dep && !enabling.iter().any(|feature| feature == key) {
            enabling.push(key.to_string());
        }
        enabling.sort();
        enabling.dedup();
        enabling
    }
}

impl PackageDeclarations {
    /// Whether this package's build turned on the optional dependency
    /// `key`, given `enabled` — the features Cargo enabled for the build
    /// (its `compiler-artifact` message lists them, each feature another
    /// one enables included) — and `requested`, the build's `--features`
    /// values.
    ///
    /// An enabled feature turns the dependency on when it lists
    /// `dep:<key>` or `<key>/<feature>` (a weak `<key>?/<feature>` does
    /// not), or is the implicit feature `<key>`, which exists unless some
    /// feature names `dep:<key>`. A requested `<key>/<feature>` turns it on
    /// as well. This explains why a declaration was not built; which
    /// package a declaration names never depends on it.
    pub(crate) fn optional_enabled(
        &self,
        enabled: &[String],
        requested: &[crate::config::Feature],
        key: &str,
    ) -> bool {
        use crate::config::FeatureTarget;

        let explicit = format!("dep:{key}");
        let implicit = !self
            .features
            .values()
            .flatten()
            .any(|item| item == &explicit);
        let by_request = requested.iter().any(|feature| {
            matches!(
                feature.target(&self.name),
                FeatureTarget::Dependency { key: dependency, weak: false, .. } if dependency == key
            )
        });
        by_request
            || enabled.iter().any(|feature| {
                (implicit && feature == key)
                    || self
                        .features
                        .get(feature)
                        .into_iter()
                        .flatten()
                        .any(|item| {
                            item == &explicit
                                || item
                                    .split_once('/')
                                    .is_some_and(|(dependency, _)| dependency == key)
                        })
            })
    }
}

impl Declarations {
    /// The declarations of each consulted package, without duplicates.
    pub(crate) fn packages(&self) -> impl Iterator<Item = &PackageDeclarations> {
        self.dylib.iter().chain(self.metadata.iter())
    }

    /// The package whose `Cargo.toml` holds `[package.metadata.lihaaf]`,
    /// when `cargo metadata` could see it: the dylib package unless the
    /// configuration lives elsewhere.
    pub(crate) fn configuration_package(&self) -> Option<&PackageDeclarations> {
        self.metadata.as_ref().or(self.dylib.as_ref())
    }

    /// The declarations whose packages the suite build compiles for
    /// fixtures: the dylib package's `[dependencies]` (every platform),
    /// and for a staged suite also the `[dev-dependencies]` entries its
    /// collector builds — both read from the staged workspace, so their
    /// path dependencies point at what Cargo built.
    pub(crate) fn linked(&self) -> Vec<LinkedDeclaration<'_>> {
        match &self.staged {
            None => self
                .dylib
                .iter()
                .flat_map(|package| {
                    package
                        .dependencies
                        .iter()
                        .filter(|dep| dep.kind == DependencyKind::Normal)
                        .map(move |dep| LinkedDeclaration {
                            dep,
                            declarer: package,
                            built_by: package,
                            group: LinkGroup::Dylib,
                        })
                })
                .collect(),
            Some(staged) => {
                let dylib_declarer = self.dylib.as_ref().unwrap_or(&staged.dylib);
                let collected_declarer = self.configuration_package().unwrap_or(&staged.collector);
                staged
                    .dylib
                    .dependencies
                    .iter()
                    .filter(|dep| dep.kind == DependencyKind::Normal)
                    .map(|dep| LinkedDeclaration {
                        dep,
                        declarer: dylib_declarer,
                        built_by: &staged.dylib,
                        group: LinkGroup::Dylib,
                    })
                    .chain(
                        staged
                            .collector
                            .dependencies
                            .iter()
                            .map(|dep| LinkedDeclaration {
                                dep,
                                declarer: collected_declarer,
                                built_by: &staged.collector,
                                group: LinkGroup::Collected,
                            }),
                    )
                    .collect()
            }
        }
    }

    /// Every declaration of the consulted packages that names
    /// `crate_name` (rustc spelling) by key or package name.
    pub(crate) fn mentioning(
        &self,
        crate_name: &str,
    ) -> Vec<(&PackageDeclarations, &DeclaredDependency)> {
        self.packages()
            .flat_map(|package| {
                package
                    .dependencies
                    .iter()
                    .filter(|dep| dep.mentions(crate_name))
                    .map(move |dep| (package, dep))
            })
            .collect()
    }
}

/// `cargo metadata --format-version 1` output, the parts lihaaf reads.
#[derive(Debug, Deserialize)]
struct Metadata {
    /// The command that printed it, for errors about what it says.
    #[serde(skip)]
    invocation: String,
    packages: Vec<MetadataPackage>,
    /// The root directory of the manifest's workspace, as Cargo resolves
    /// it (`package.workspace`, `[workspace] members` / `exclude`).
    workspace_root: PathBuf,
    /// The target directory Cargo uses for the workspace
    /// (`CARGO_TARGET_DIR`, `build.target-dir`, or `<root>/target`).
    target_directory: PathBuf,
}

/// Where Cargo puts a manifest's workspace: its root directory and the
/// manifests of its members, by package name. Cargo's answer — lihaaf
/// never guesses a workspace from ancestor directories, which would miss
/// `package.workspace`, `[workspace] exclude`, and a nested package that
/// is its own workspace.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct WorkspaceLayout {
    /// The workspace root directory (the package's own directory for a
    /// package outside any workspace).
    pub(crate) root: PathBuf,
    /// Every member's `Cargo.toml`, by package name (Cargo rejects two
    /// members with one name).
    pub(crate) members: BTreeMap<String, PathBuf>,
    /// The target directory Cargo uses for the workspace: `CARGO_TARGET_DIR`,
    /// `build.target-dir`, or `<root>/target`.
    pub(crate) target_directory: PathBuf,
    /// Every package outside the members that a path dependency names,
    /// transitively (see [`PathPackage`]), each package directory once, in
    /// the order they were reached.
    pub(crate) path_packages: Vec<PathPackage>,
    /// One warning per path package `cargo metadata` could not read, which
    /// lihaaf read from its own manifest instead (see [`path_packages`]);
    /// the session prints each as a `lihaaf: warning:` line.
    pub(crate) warnings: Vec<String>,
}

/// A package that a path dependency names and that is no member of the
/// workspace: one a member declares, or — in turn — one such a package
/// declares, in any dependency table (`[dependencies]`,
/// `[dev-dependencies]`, `[build-dependencies]`, and their
/// `[target.<platform>.*]` forms), optional or not.
///
/// Cargo resolves every member's dependencies, and every path package's
/// `[dependencies]` and `[build-dependencies]`, so a build anywhere in
/// the workspace loads those packages and compiles the ones it needs. A
/// non-member's `[dev-dependencies]` are never built, but they are the
/// adopter's sources too, and `--no-cache` would delete one in lihaaf's
/// directories just the same. The session keeps every such directory out
/// of the directories lihaaf removes and recreates.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PathPackage {
    /// The directory the path dependency names, absolute, as Cargo
    /// reports it.
    pub(crate) dir: PathBuf,
    /// The key of the declaration that reached the package first.
    pub(crate) key: String,
    /// The package declaring it.
    pub(crate) declarer: String,
}

impl std::fmt::Display for PathPackage {
    /// The declaration that names the package: `` `leaf`, a path
    /// dependency of `helper` ``.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "`{}`, a path dependency of `{}`",
            self.key, self.declarer
        )
    }
}

impl WorkspaceLayout {
    /// Require `dylib_crate` to name a member of this workspace — the
    /// configuration package itself, or another member (spec §3.4).
    ///
    /// lihaaf builds the dylib with `cargo rustc -p <dylib_crate>` in this
    /// workspace and reads the dependency declarations it resolves entries
    /// against from it; a name no member has would build something else,
    /// or nothing.
    ///
    /// # Errors
    ///
    /// [`Outcome::ConfigInvalid`] naming the workspace and its members.
    pub(crate) fn require_member(&self, dylib_crate: &str) -> Result<(), Error> {
        if self.members.contains_key(dylib_crate) {
            return Ok(());
        }
        let members = self
            .members
            .keys()
            .map(|name| format!("`{name}`"))
            .collect::<Vec<_>>()
            .join(", ");
        Err(crate::error::ConfigDiagnostic::new(
            format!(
                "dylib_crate `{dylib_crate}` names no member of the workspace at {} (its \
                 members: {members}).",
                self.root.display()
            ),
            "lihaaf builds the workspace member named dylib_crate as the dylib and reads the \
             declarations fixtures' crates are resolved against from it; a crate outside the \
             workspace, or a mistyped name, would build another crate or none.",
            "set dylib_crate to the package name of one of the members listed, or make the \
             crate a member of the workspace.",
        )
        .into_error())
    }
}

/// The [`WorkspaceLayout`] of `manifest`'s workspace alone, for tests
/// without a dylib crate (sessions use [`read_workspace`]), from
/// `cargo metadata --no-deps` runs (which read no dependency sources and
/// work offline): the workspace's, and one for each workspace of
/// [`path_packages`] not read yet.
///
/// # Errors
///
/// As [`read_workspace`]: [`Outcome::CargoMetadataFailed`] when Cargo cannot load
/// the workspace (the suite build would fail too), [`Error::JsonParse`]
/// when its output does not parse, and the errors of [`path_packages`].
#[cfg(test)]
pub(crate) fn workspace_layout(
    manifest: &Path,
    toolchain: &Toolchain,
) -> Result<WorkspaceLayout, Error> {
    let metadata = run_cargo_metadata(manifest, toolchain)?;
    let mut layout = layout_of(&metadata);
    let walk = path_packages(&metadata.packages, toolchain)?;
    layout.path_packages = walk.packages;
    layout.warnings = walk.warnings;
    Ok(layout)
}

/// The [`WorkspaceLayout`] `metadata` reports, before its
/// [`WorkspaceLayout::path_packages`] are walked (they are empty).
fn layout_of(metadata: &Metadata) -> WorkspaceLayout {
    WorkspaceLayout {
        root: metadata.workspace_root.clone(),
        target_directory: metadata.target_directory.clone(),
        members: metadata
            .packages
            .iter()
            .map(|package| (package.name.clone(), package.manifest_path.clone()))
            .collect(),
        path_packages: Vec::new(),
        warnings: Vec::new(),
    }
}

/// What [`path_packages`] found: the packages, and a warning for each one
/// `cargo metadata` could not read.
#[derive(Debug)]
struct PathWalk {
    packages: Vec<PathPackage>,
    warnings: Vec<String>,
}

/// `relative` joined to `base` as Cargo resolves a path dependency
/// against the directory of the manifest declaring it: lexically, `.`
/// dropped and `..` removing the component before it (an absolute
/// `relative` stands for itself). `cargo metadata` reports path
/// dependencies this way.
fn join_like_cargo(base: &Path, relative: &Path) -> PathBuf {
    let mut joined = PathBuf::new();
    for component in base.join(relative).components() {
        match component {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                joined.pop();
            }
            other => joined.push(other.as_os_str()),
        }
    }
    joined
}

/// The dependency tables of a manifest, Cargo's older underscore
/// spellings included.
const DEPENDENCY_TABLES: [&str; 5] = [
    "dependencies",
    "dev-dependencies",
    "dev_dependencies",
    "build-dependencies",
    "build_dependencies",
];

/// What the walk over path dependencies reads of the package reached as
/// `reached` from its own manifest, `<reached.dir>/Cargo.toml`, when
/// `cargo metadata` cannot load it: its name (the key that reached it when
/// the manifest names none) and each dependency that names a `path`, in
/// every dependency table and `[target.<platform>.*]` table, resolved
/// against the package's directory as Cargo resolves it. A dependency the
/// package inherits from its workspace (`workspace = true`) names its path
/// only in the workspace's root manifest, which this read does not reach.
///
/// # Errors
///
/// What kept the manifest from being read or parsed as TOML.
fn read_own_manifest(reached: &PathPackage) -> Result<PathDeclarer, String> {
    let manifest = reached.dir.join("Cargo.toml");
    let text = std::fs::read_to_string(&manifest).map_err(|e| e.to_string())?;
    let value: toml::Value = toml::from_str(&text).map_err(|e| e.to_string())?;
    let name = value
        .get("package")
        .and_then(|package| package.get("name"))
        .and_then(toml::Value::as_str)
        .unwrap_or(&reached.key)
        .to_string();
    // The top level, then each `[target.<platform>]` table.
    let mut scopes: Vec<&toml::Value> = vec![&value];
    if let Some(targets) = value.get("target").and_then(toml::Value::as_table) {
        scopes.extend(targets.values());
    }
    let paths = scopes
        .into_iter()
        .flat_map(|scope| {
            DEPENDENCY_TABLES
                .iter()
                .filter_map(move |table| scope.get(*table))
        })
        .filter_map(toml::Value::as_table)
        .flat_map(|table| table.iter())
        .filter_map(|(key, declaration)| {
            let path = declaration.get("path")?.as_str()?;
            Some((key.clone(), join_like_cargo(&reached.dir, Path::new(path))))
        })
        .collect();
    Ok(PathDeclarer { name, paths })
}

/// The first line of Cargo's error output worth quoting: its first
/// `error:` line, else its first line that is not blank.
fn cargo_error_line(stderr: &str) -> &str {
    let mut lines = stderr
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty());
    let first = lines.clone().next().unwrap_or("no error output");
    lines
        .find(|line| line.starts_with("error"))
        .unwrap_or(first)
}

/// What the walk over path dependencies reads of one package (see
/// [`path_packages`]): its name, and each path dependency it declares.
struct PathDeclarer {
    /// The package name.
    name: String,
    /// Each path dependency, `(key, directory)`, in the order Cargo lists
    /// them.
    paths: Vec<(String, PathBuf)>,
}

impl PathDeclarer {
    /// `package`'s path dependencies, every table and platform.
    fn of(package: &MetadataPackage) -> Self {
        Self {
            name: package.name.clone(),
            paths: package
                .dependencies
                .iter()
                .filter_map(|dep| {
                    let key = dep.rename.as_ref().unwrap_or(&dep.name);
                    dep.path.as_ref().map(|dir| (key.clone(), dir.clone()))
                })
                .collect(),
        }
    }

    /// The packages its path dependencies name, as this package reaches
    /// them.
    fn reached(&self) -> impl Iterator<Item = PathPackage> + '_ {
        self.paths.iter().map(|(key, dir)| PathPackage {
            dir: dir.clone(),
            key: key.clone(),
            declarer: self.name.clone(),
        })
    }
}

/// Every package outside the workspace that a path dependency names,
/// from `members` — every member of the workspace, as one `cargo metadata
/// --no-deps` run reported them — outward: the packages their path
/// dependencies name, then the packages those packages' path dependencies
/// name, and so on (see [`PathPackage`]). Each package directory appears
/// once, under the first declaration that reached it.
///
/// lihaaf reads a package's declarations the way it reads the
/// workspace's: `cargo metadata --no-deps` on the package's manifest,
/// which resolves `{ workspace = true }` against the package's own
/// workspace and needs neither the network nor any registry or git
/// source — never the full resolve graph. One run reports every member of
/// that package's workspace, so another package of a workspace already
/// read costs no further run. A package is read at most once, by its
/// directory's canonical path, so the walk ends however packages refer to
/// each other (a dev-dependency back on the package that reached it, two
/// packages naming a third), after at most one run per package it finds.
/// The directory, not the manifest file, is the package: Cargo builds a
/// package from the directory a path dependency names, sources and
/// relative paths included, so two directories whose `Cargo.toml` is one
/// file (one a symbolic link to the other) are two packages, each read and
/// listed.
///
/// A path dependency whose manifest is not there (nor, perhaps, its
/// directory) is listed all the same, once, and nothing is read through
/// it: no package there can name others, and Cargo, if it needs one,
/// reports the missing manifest itself. Whether the directory exists is
/// the caller's to check.
///
/// A package `cargo metadata` cannot load on its own does not stop the
/// walk: Cargo loads the package's whole workspace to read it, and a
/// dependent build accepts packages that fails for — one in a sparse
/// checkout of its workspace, whose `members` names a directory that is not
/// there, or one inside another workspace's directory that the workspace
/// neither lists nor excludes. Such a package is listed, its own manifest
/// is read instead (see [`read_own_manifest`]: the path dependencies it
/// names itself are walked, those it inherits from its workspace are not),
/// and a warning says so. What the walk finds is a best-effort second
/// safeguard (lihaaf removes only directories that hold its marker, each
/// with everything in it; see [`crate::managed_fs`]), so what it cannot
/// read does not stop the session; a broken manifest the build needs fails
/// the build with Cargo's own error.
///
/// # Errors
///
/// [`Error::Io`] when a path dependency's manifest cannot be inspected (a
/// directory on its way may not be searched, say),
/// [`Outcome::ConfigInvalid`] when the manifest a path dependency names is
/// no package's (a virtual workspace manifest, which no build can depend
/// on), [`Error::SubprocessSpawn`] when Cargo cannot be run, and
/// [`Error::JsonParse`] when its output does not parse.
fn path_packages(members: &[MetadataPackage], toolchain: &Toolchain) -> Result<PathWalk, Error> {
    // A package's key: the canonical path of its directory, the parent of
    // the manifest Cargo reports for it.
    let package_key = |manifest: &Path| {
        let dir = manifest.parent().unwrap_or(manifest);
        std::fs::canonicalize(dir).map_err(|e| {
            Error::io(
                e,
                "resolving the directory of a manifest `cargo metadata` reports",
                Some(dir.to_path_buf()),
            )
        })
    };
    let absent = |error: &std::io::Error| {
        matches!(
            error.kind(),
            std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
        )
    };
    // Every package read so far, by its directory's canonical path.
    let mut read: BTreeMap<PathBuf, PathDeclarer> = BTreeMap::new();
    // The package directories reached so far: the members', then every
    // package found. A member's path dependencies are already pending.
    let mut reached: std::collections::BTreeSet<PathBuf> = std::collections::BTreeSet::new();
    let mut pending: std::collections::VecDeque<PathPackage> = std::collections::VecDeque::new();
    for member in members {
        reached.insert(package_key(&member.manifest_path)?);
        pending.extend(PathDeclarer::of(member).reached());
    }
    let mut found = Vec::new();
    let mut warnings = Vec::new();
    while let Some(package) = pending.pop_front() {
        let manifest = package.dir.join("Cargo.toml");
        let key = match std::fs::metadata(&manifest)
            .and_then(|_| std::fs::canonicalize(&package.dir))
        {
            Ok(key) => key,
            // Nothing there to read: listed once, under its directory as it
            // exists or as Cargo spells it.
            Err(error) if absent(&error) => {
                let key =
                    std::fs::canonicalize(&package.dir).unwrap_or_else(|_| package.dir.clone());
                if reached.insert(key) {
                    found.push(package);
                }
                continue;
            }
            Err(error) => {
                return Err(Error::io(
                    error,
                    format!(
                        "inspecting the manifest of {package} (lihaaf checks every input of a run \
                         before it removes or recreates its own directories)"
                    ),
                    Some(manifest),
                ));
            }
        };
        if !reached.insert(key.clone()) {
            continue;
        }
        if !read.contains_key(&key) {
            let reading = format!(
                "the path dependencies of {package} (lihaaf checks every input of a run — the \
                 packages path dependencies name, and the ones their own path dependencies name \
                 — before it removes or recreates its own directories)"
            );
            let metadata = match cargo_metadata(
                toolchain.cargo_command(),
                &toolchain.cargo,
                &manifest,
                &reading,
            ) {
                Ok(metadata) => metadata,
                Err(Error::Session(Outcome::CargoMetadataFailed { stderr, .. })) => {
                    let cargo_says = cargo_error_line(&stderr);
                    let declarer = match read_own_manifest(&package) {
                        Ok(declarer) => {
                            warnings.push(format!(
                                "`cargo metadata` could not read {package} ({cargo_says}), so \
                                 lihaaf read the path dependencies its manifest {} declares \
                                 itself; those it inherits from its workspace (`workspace = \
                                 true`) are not checked against lihaaf's directories.",
                                manifest.display()
                            ));
                            declarer
                        }
                        Err(reason) => {
                            warnings.push(format!(
                                "`cargo metadata` could not read {package} ({cargo_says}), and \
                                 lihaaf could not read its manifest {} either ({reason}): no \
                                 package it names is checked against lihaaf's directories.",
                                manifest.display()
                            ));
                            PathDeclarer {
                                name: package.key.clone(),
                                paths: Vec::new(),
                            }
                        }
                    };
                    read.insert(key.clone(), declarer);
                    pending.extend(read[&key].reached());
                    found.push(package);
                    continue;
                }
                Err(error) => return Err(error),
            };
            for listed in &metadata.packages {
                read.entry(package_key(&listed.manifest_path)?)
                    .or_insert_with(|| PathDeclarer::of(listed));
            }
            if !read.contains_key(&key) {
                return Err(crate::error::ConfigDiagnostic::new(
                    format!(
                        "{package}, names {}, whose manifest declares no package (Cargo lists \
                         none for it: a virtual workspace manifest, say).",
                        package.dir.display()
                    ),
                    "lihaaf reads the path dependencies of every package a path dependency \
                     names before it removes or recreates its own directories, and Cargo cannot \
                     build a dependency on a manifest that is no package's either.",
                    "point the dependency at the directory of a package.",
                )
                .into_error());
            }
        }
        // Read above, if it was not already.
        pending.extend(read[&key].reached());
        found.push(package);
    }
    Ok(PathWalk {
        packages: found,
        warnings,
    })
}

/// One package of `cargo metadata`'s output. Every field lihaaf reads is
/// required: Cargo writes each of them for every package, so a missing
/// one means output lihaaf cannot read, never a default.
#[derive(Debug, Deserialize)]
struct MetadataPackage {
    name: String,
    version: String,
    manifest_path: PathBuf,
    dependencies: Vec<MetadataDependency>,
    features: BTreeMap<String, Vec<String>>,
}

/// One dependency declaration of a [`MetadataPackage`]. Cargo writes every
/// field but `path` (written for a path dependency only), `null` where
/// there is no value; a missing field is an error, not a default.
#[derive(Debug, Deserialize)]
struct MetadataDependency {
    name: String,
    #[serde(deserialize_with = "present_or_null")]
    rename: Option<String>,
    #[serde(deserialize_with = "present_or_null")]
    kind: Option<String>,
    #[serde(deserialize_with = "present_or_null")]
    target: Option<String>,
    optional: bool,
    req: String,
    #[serde(deserialize_with = "present_or_null")]
    source: Option<String>,
    #[serde(default)]
    path: Option<PathBuf>,
}

/// A field that must be present, `null` or a value. (Serde reads a missing
/// `Option` field as `None`; with this it is an error.)
fn present_or_null<'de, D, T>(deserializer: D) -> Result<Option<T>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Deserialize<'de>,
{
    Option::<T>::deserialize(deserializer)
}

impl TryFrom<MetadataPackage> for PackageDeclarations {
    type Error = String;

    /// The package's declarations.
    ///
    /// # Errors
    ///
    /// A dependency kind lihaaf does not know (Cargo writes `null` for
    /// `[dependencies]`, `"dev"`, and `"build"`): taking another for a
    /// `[dependencies]` entry could hand fixtures a dependency the build
    /// does not link.
    fn try_from(package: MetadataPackage) -> Result<Self, String> {
        let name = package.name;
        let dependencies = package
            .dependencies
            .into_iter()
            .map(|dep| {
                let kind = match dep.kind.as_deref() {
                    None => DependencyKind::Normal,
                    Some("dev") => DependencyKind::Dev,
                    Some("build") => DependencyKind::Build,
                    Some(other) => {
                        return Err(format!(
                            "the dependency `{}` of `{name}` has the kind `{other}`, which \
                             lihaaf does not know",
                            dep.name
                        ));
                    }
                };
                Ok(DeclaredDependency {
                    package: dep.name,
                    rename: dep.rename,
                    kind,
                    target: dep.target,
                    optional: dep.optional,
                    req: Requirement::parse(&dep.req),
                    source: dep.source,
                    path: dep.path,
                })
            })
            .collect::<Result<Vec<_>, String>>()?;
        Ok(Self {
            name,
            version: package.version,
            features: package.features,
            dependencies,
        })
    }
}

/// `package`'s declarations, for the `cargo metadata` run `context`.
///
/// # Errors
///
/// [`Error::JsonParse`] for a declaration lihaaf cannot read (see
/// [`PackageDeclarations::try_from`]).
fn declarations_of(package: MetadataPackage, context: &str) -> Result<PackageDeclarations, Error> {
    PackageDeclarations::try_from(package).map_err(|message| Error::JsonParse {
        context: context.to_string(),
        message,
    })
}

/// The workspace of `metadata_manifest` as Cargo reports it, and the
/// declarations of its dylib package and of the configuration package —
/// from one `cargo metadata --no-deps` run, before anything is built —
/// with the packages outside the workspace its path dependencies name
/// ([`WorkspaceLayout::path_packages`], read by further runs: see
/// [`path_packages`]).
///
/// `dylib_crate` must name a member of that workspace (see
/// [`WorkspaceLayout::require_member`]), so its declarations are always
/// there.
///
/// The configuration package is the member whose manifest is
/// `metadata_manifest` — the same file, compared by its canonical path,
/// never by spelling — and exactly one member must be it: a configuration
/// whose package Cargo does not list would leave its declarations out of
/// every decision that needs them.
///
/// # Errors
///
/// [`Outcome::CargoMetadataFailed`] carrying the `cargo metadata`
/// invocation and its stderr when it fails, [`Error::JsonParse`] when its
/// output does not parse, holds a declaration lihaaf cannot read, or lists
/// no package (or several) for the configuration manifest, [`Error::Io`]
/// when a manifest path cannot be resolved, [`Outcome::ConfigInvalid`]
/// when `dylib_crate` names no member, and the errors of
/// [`path_packages`].
pub(crate) fn read_workspace(
    metadata_manifest: &Path,
    dylib_crate: &str,
    toolchain: &Toolchain,
) -> Result<(WorkspaceLayout, Declarations), Error> {
    let metadata = run_cargo_metadata(metadata_manifest, toolchain)?;
    let mut layout = layout_of(&metadata);
    layout.require_member(dylib_crate)?;
    let walk = path_packages(&metadata.packages, toolchain)?;
    layout.path_packages = walk.packages;
    layout.warnings = walk.warnings;
    let resolve = |path: &Path| {
        std::fs::canonicalize(path).map_err(|e| {
            Error::io(
                e,
                "resolving a manifest `cargo metadata` reports",
                Some(path.to_path_buf()),
            )
        })
    };
    let metadata_key = resolve(metadata_manifest)?;
    let invocation = metadata.invocation;
    let mut configuration = None;
    let mut dylib = None;
    for package in metadata.packages {
        if resolve(&package.manifest_path)? == metadata_key {
            if configuration.is_some() {
                return Err(Error::JsonParse {
                    context: invocation,
                    message: format!(
                        "two packages have the configuration manifest {}",
                        metadata_manifest.display()
                    ),
                });
            }
            configuration = Some(declarations_of(package, &invocation)?);
        } else if package.name == dylib_crate {
            dylib = Some(declarations_of(package, &invocation)?);
        }
    }
    let Some(configuration) = configuration else {
        return Err(Error::JsonParse {
            context: invocation,
            message: format!(
                "the workspace lists no package whose manifest is {}",
                metadata_manifest.display()
            ),
        });
    };
    // The configuration usually lives in the dylib package itself.
    let declarations = match dylib {
        None => Declarations {
            dylib: Some(configuration),
            metadata: None,
            staged: None,
        },
        Some(dylib) => Declarations {
            dylib: Some(dylib),
            metadata: Some(configuration),
            staged: None,
        },
    };
    Ok((layout, declarations))
}

/// Load the declarations a staged suite workspace hands Cargo: its dylib
/// package `dylib_crate` and its dev-dependency collector
/// `collector_package`, from one `cargo metadata --no-deps` run over
/// `root_manifest`.
///
/// The staging rewrites path dependencies to staged copies, so only these
/// declarations name the directories Cargo built the libraries from; the
/// original manifests' declarations still serve the messages.
///
/// # Errors
///
/// The errors of [`read_workspace`], and [`Error::JsonParse`] when the metadata
/// lacks either package.
pub(crate) fn load_staged(
    root_manifest: &Path,
    dylib_crate: &str,
    collector_package: &str,
    toolchain: &Toolchain,
) -> Result<StagedDeclarations, Error> {
    let mut dylib = None;
    let mut collector = None;
    let metadata = run_cargo_metadata(root_manifest, toolchain)?;
    for package in metadata.packages {
        if package.name == dylib_crate {
            dylib = Some(declarations_of(package, &metadata.invocation)?);
        } else if package.name == collector_package {
            collector = Some(declarations_of(package, &metadata.invocation)?);
        }
    }
    match (dylib, collector) {
        (Some(dylib), Some(collector)) => Ok(StagedDeclarations { dylib, collector }),
        (dylib, _) => Err(Error::JsonParse {
            context: format!(
                "cargo metadata --color never --format-version 1 --no-deps --manifest-path \
                 {root_manifest:?}"
            ),
            message: format!(
                "the staged suite workspace lists no package named `{}`",
                if dylib.is_none() {
                    dylib_crate
                } else {
                    collector_package
                }
            ),
        }),
    }
}

/// The root of the workspace Cargo puts `manifest` in, as Cargo reports it
/// from a `cargo metadata --no-deps` run started in the configuration
/// package's directory `package_dir`, with the session's Cargo and
/// compiler ([`crate::toolchain::programs_from_env`]).
///
/// A normal session runs every Cargo and compiler command in this
/// directory (see [`crate::toolchain::Toolchain::cwd`]), so this run is
/// the one that cannot: it starts in the package's own directory, which
/// the manifest names, never in the directory lihaaf was started in.
///
/// # Errors
///
/// As [`read_workspace`]: [`Outcome::CargoMetadataFailed`] when Cargo
/// cannot load the workspace, [`Error::JsonParse`] when its output does
/// not parse, [`Error::SubprocessSpawn`] when Cargo cannot start, and
/// [`Outcome::ConfigInvalid`] for a `RUSTC` that is not valid Unicode.
pub(crate) fn workspace_root(manifest: &Path, package_dir: &Path) -> Result<PathBuf, Error> {
    let (rustc, cargo) = crate::toolchain::programs_from_env()?;
    let cmd = crate::toolchain::cargo_command_in(&cargo, &rustc, package_dir);
    Ok(cargo_metadata(cmd, &cargo, manifest, WORKSPACE_READING)?.workspace_root)
}

/// What lihaaf reads with `cargo metadata` of the configuration package's
/// workspace, or of a staged suite workspace — and so cannot read when the
/// run fails (see [`Outcome::CargoMetadataFailed`]).
const WORKSPACE_READING: &str = "the package's workspace (where Cargo builds it) or the dependency \
                                 declarations it resolves extern_crates / dev_deps entries against";

fn run_cargo_metadata(manifest: &Path, toolchain: &Toolchain) -> Result<Metadata, Error> {
    cargo_metadata(
        toolchain.cargo_command(),
        &toolchain.cargo,
        manifest,
        WORKSPACE_READING,
    )
}

/// Run `cargo metadata --color never --format-version 1 --no-deps
/// --manifest-path <manifest>` as `cmd` (the Cargo program `cargo`, in its directory, with
/// its environment) and parse what lihaaf reads of it. `reading` says what
/// lihaaf runs it to read, for the error when it fails.
fn cargo_metadata(
    mut cmd: std::process::Command,
    cargo: &std::ffi::OsStr,
    manifest: &Path,
    reading: &str,
) -> Result<Metadata, Error> {
    // Uncolored whatever the environment asks for (`CARGO_TERM_COLOR`):
    // lihaaf quotes Cargo's error inside its own messages.
    cmd.arg("metadata")
        .arg("--color")
        .arg("never")
        .arg("--format-version")
        .arg("1")
        .arg("--no-deps")
        .arg("--manifest-path")
        .arg(manifest);
    let invocation = crate::command_line::render(&cmd);
    let output = cmd.output().map_err(|e| Error::SubprocessSpawn {
        program: Path::new(cargo).display().to_string(),
        source: e,
    })?;
    if !output.status.success() {
        return Err(Error::Session(Outcome::CargoMetadataFailed {
            invocation,
            stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
            reading: reading.to_string(),
        }));
    }
    let mut metadata: Metadata =
        serde_json::from_slice(&output.stdout).map_err(|e| Error::JsonParse {
            context: invocation.clone(),
            message: e.to_string(),
        })?;
    metadata.invocation = invocation;
    Ok(metadata)
}

/// `path` canonicalized when possible, for comparing manifest paths that
/// may differ only in symlinks or `..` components.
pub(crate) fn canonical(path: &Path) -> PathBuf {
    path.canonicalize().unwrap_or_else(|_| path.to_path_buf())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dep(package: &str, rename: Option<&str>, kind: DependencyKind) -> DeclaredDependency {
        DeclaredDependency {
            package: package.into(),
            rename: rename.map(str::to_string),
            kind,
            target: None,
            optional: false,
            req: Requirement::Any,
            source: None,
            path: None,
        }
    }

    fn package(name: &str, dependencies: Vec<DeclaredDependency>) -> PackageDeclarations {
        PackageDeclarations {
            name: name.into(),
            features: BTreeMap::new(),
            dependencies,
            ..PackageDeclarations::default()
        }
    }

    /// `dylib_crate` must name a member of the workspace Cargo reports; any
    /// other name is CONFIG_INVALID listing the members.
    #[test]
    fn the_dylib_crate_must_be_a_workspace_member() {
        let layout = WorkspaceLayout {
            root: PathBuf::from("/w"),
            members: BTreeMap::from([
                ("consumer".to_string(), PathBuf::from("/w/Cargo.toml")),
                (
                    "consumer-macros".to_string(),
                    PathBuf::from("/w/macros/Cargo.toml"),
                ),
            ]),
            target_directory: PathBuf::from("/w/target"),
            path_packages: Vec::new(),
            warnings: Vec::new(),
        };
        layout.require_member("consumer").unwrap();
        layout.require_member("consumer-macros").unwrap();
        match layout.require_member("other") {
            Err(Error::Session(Outcome::ConfigInvalid { message })) => {
                assert!(
                    message.starts_with(
                        "dylib_crate `other` names no member of the workspace at /w (its \
                         members: `consumer`, `consumer-macros`)."
                    ),
                    "{message}"
                );
                assert!(message.contains("\nFix: set dylib_crate"), "{message}");
            }
            other => panic!("expected CONFIG_INVALID, got {other:?}"),
        }
    }

    #[test]
    fn requirements_match_like_cargo() {
        // `*` (a path or git dependency without `version`) accepts any
        // version, pre-releases included — `VersionReq::STAR` would not.
        assert!(Requirement::parse("*").matches("0.1.0-alpha.1"));
        assert!(Requirement::parse("*").matches("7.0.0"));
        let caret = Requirement::parse("^0.2");
        assert!(caret.matches("0.2.5"));
        assert!(!caret.matches("0.3.0"));
        assert!(!caret.matches("0.1.9"));
        let pre = Requirement::parse("^1.0.0-beta.3");
        assert!(pre.matches("1.0.0-beta.5"));
        assert!(pre.matches("1.2.0"));
        assert!(!pre.matches("1.1.0-beta.1"));
        let range = Requirement::parse(">=1, <2");
        assert!(range.matches("1.9.9"));
        assert!(!range.matches("2.0.0"));
        assert!(
            !caret.matches("not-a-version"),
            "an unparseable version only satisfies `*`"
        );
        // A requirement lihaaf cannot read is kept as written and narrows
        // nothing, rather than passing for `*`.
        let unreadable = Requirement::parse("not a requirement");
        assert_eq!(
            unreadable,
            Requirement::Unreadable("not a requirement".to_string())
        );
        assert!(unreadable.matches("0.1.0") && unreadable.matches("7.0.0-rc.1"));
        assert_eq!(unreadable.to_string(), "not a requirement");
        assert_eq!(caret.to_string(), "^0.2");
        assert_eq!(Requirement::Any.to_string(), "*");
    }

    #[test]
    fn descriptions_name_the_rename_source_and_requirement() {
        let mut renamed = dep("realpkg", Some("alias"), DependencyKind::Normal);
        renamed.path = Some(PathBuf::from("/w/realpkg"));
        assert_eq!(
            renamed.describe(),
            "`alias` (package `realpkg`, path /w/realpkg, version `*`)"
        );
        let mut registry = dep("serde", None, DependencyKind::Normal);
        registry.source = Some("registry+https://github.com/rust-lang/crates.io-index".into());
        registry.req = Requirement::parse("^1");
        assert_eq!(
            registry.describe(),
            "`serde` (source registry+https://github.com/rust-lang/crates.io-index, version `^1`)"
        );
        assert!(renamed.renames_package("realpkg"));
        assert!(!renamed.renames_package("alias"));
        assert!(!registry.renames_package("serde"));
    }

    #[test]
    fn keys_and_mentions_follow_renames_and_dash_spelling() {
        let renamed = dep("realpkg", Some("alias"), DependencyKind::Normal);
        assert_eq!(renamed.key(), "alias");
        assert!(renamed.has_key("alias"));
        assert!(!renamed.has_key("realpkg"));
        assert!(renamed.mentions("realpkg"));
        let dashed = dep("md-5", None, DependencyKind::Normal);
        assert!(dashed.has_key("md_5"));
    }

    #[test]
    fn tables_render_as_written_in_cargo_toml() {
        let mut d = dep("x", None, DependencyKind::Dev);
        assert_eq!(d.table(), "[dev-dependencies]");
        d.target = Some("cfg(windows)".into());
        assert_eq!(d.table(), "[target.'cfg(windows)'.dev-dependencies]");
    }

    /// Whether an optional dependency was on comes from the features Cargo
    /// enabled for the build (every feature another enabled one implies is
    /// in that list), not from the suite's `features` alone — `default`
    /// and features enabled through other features count without lihaaf
    /// following the table.
    #[test]
    fn optional_dependencies_are_enabled_by_the_features_cargo_enabled() {
        let package = PackageDeclarations {
            name: "consumer".into(),
            features: BTreeMap::from([
                ("with-extra".to_string(), vec!["dep:extra".to_string()]),
                ("full".to_string(), vec!["with-extra".to_string()]),
                ("weak".to_string(), vec!["extra?/std".to_string()]),
                ("strong".to_string(), vec!["other/std".to_string()]),
                ("other".to_string(), vec!["dep:other".to_string()]),
                ("default".to_string(), vec![]),
            ]),
            ..PackageDeclarations::default()
        };
        let features = |requested: &[&str]| -> Vec<crate::config::Feature> {
            requested.iter().map(|f| f.parse().unwrap()).collect()
        };
        let enabled = |list: &[&str], key: &str| {
            package.optional_enabled(
                &list.iter().map(|f| f.to_string()).collect::<Vec<_>>(),
                &[],
                key,
            )
        };
        // `full` enables `with-extra`; Cargo reports both.
        assert!(enabled(&["full", "with-extra"], "extra"));
        assert!(enabled(&["with-extra"], "extra"));
        assert!(
            !enabled(&["full"], "extra"),
            "only the listed features count"
        );
        assert!(
            !enabled(&["weak"], "extra"),
            "a weak feature does not enable it"
        );
        assert!(!enabled(&[], "extra"));
        assert!(enabled(&["strong"], "other"), "`other/std` enables `other`");
        // `dep:extra` exists, so `extra` is no implicit feature; `other`
        // is named by Cargo's own implicit entry (`other = ["dep:other"]`).
        assert!(!enabled(&["extra"], "extra"));
        assert!(enabled(&["other"], "other"));
        // A requested `<key>/<feature>` enables the dependency even when no
        // feature of the package names it; a weak one does not.
        assert!(package.optional_enabled(&[], &features(&["extra/std"]), "extra"));
        assert!(!package.optional_enabled(&[], &features(&["extra?/std"]), "extra"));
        assert!(!package.optional_enabled(&[], &features(&["other/std"]), "extra"));
    }

    #[test]
    fn features_enabling_an_optional_dependency() {
        let package = PackageDeclarations {
            name: "consumer".into(),
            features: BTreeMap::from([
                ("with-extra".to_string(), vec!["dep:extra".to_string()]),
                ("full".to_string(), vec!["with-extra".to_string()]),
                ("serde-std".to_string(), vec!["serde?/std".to_string()]),
                ("old".to_string(), vec!["legacy".to_string()]),
            ]),
            dependencies: vec![],
            ..PackageDeclarations::default()
        };
        assert_eq!(package.features_enabling("extra"), ["with-extra"]);
        // No `dep:serde` anywhere, so the implicit `serde` feature exists;
        // the weak `serde?/std` of `serde-std` does not enable it.
        assert_eq!(package.features_enabling("serde"), ["serde"]);
        assert_eq!(package.features_enabling("legacy"), ["legacy", "old"]);
        // `<key>/<feature>` enables the dependency.
        let strong = PackageDeclarations {
            name: "consumer".into(),
            features: BTreeMap::from([("fmt".to_string(), vec!["log/std".to_string()])]),
            dependencies: vec![],
            ..PackageDeclarations::default()
        };
        assert_eq!(strong.features_enabling("log"), ["fmt", "log"]);
    }

    #[test]
    fn linked_declarations_depend_on_the_build_path() {
        let mut declarations = Declarations {
            dylib: Some(package(
                "consumer",
                vec![
                    dep("leaf", None, DependencyKind::Normal),
                    dep("helper-for-dylib-tests", None, DependencyKind::Dev),
                    dep("cc", None, DependencyKind::Build),
                ],
            )),
            metadata: Some(package(
                "consumer-tests",
                vec![dep("pkg-a", None, DependencyKind::Dev), {
                    let mut target_only = dep("winonly", None, DependencyKind::Dev);
                    target_only.target = Some("cfg(windows)".into());
                    target_only
                }],
            )),
            staged: None,
        };
        let linked = |declarations: &Declarations| {
            declarations
                .linked()
                .iter()
                .map(|d| {
                    (
                        d.dep.package.clone(),
                        d.declarer.name.clone(),
                        d.table(),
                        d.group,
                    )
                })
                .collect::<Vec<_>>()
        };
        assert_eq!(
            linked(&declarations),
            [(
                "leaf".to_string(),
                "consumer".to_string(),
                "[dependencies]".to_string(),
                LinkGroup::Dylib
            )]
        );

        // A staged suite links what the staged workspace declares — the
        // staged dylib's `[dependencies]` and the collector's entries — but
        // names the original packages and tables.
        let mut staged_leaf = dep("leaf", None, DependencyKind::Normal);
        staged_leaf.path = Some(PathBuf::from("/t/staged-path-deps/leaf"));
        declarations.staged = Some(StagedDeclarations {
            dylib: package("consumer", vec![staged_leaf]),
            collector: package(
                "__lihaaf_dev_deps_collector",
                vec![dep("pkg-a", None, DependencyKind::Normal)],
            ),
        });
        assert_eq!(
            linked(&declarations),
            [
                (
                    "leaf".to_string(),
                    "consumer".to_string(),
                    "[dependencies]".to_string(),
                    LinkGroup::Dylib
                ),
                (
                    "pkg-a".to_string(),
                    "consumer-tests".to_string(),
                    "[dev-dependencies]".to_string(),
                    LinkGroup::Collected
                ),
            ]
        );
        assert_eq!(
            declarations.linked()[0].dep.path.as_deref(),
            Some(Path::new("/t/staged-path-deps/leaf")),
            "the staged path is the one Cargo built"
        );
        let mentions: Vec<_> = declarations
            .mentioning("cc")
            .into_iter()
            .map(|(package, dep)| (package.name.clone(), dep.kind))
            .collect();
        assert_eq!(mentions, [("consumer".to_string(), DependencyKind::Build)]);
    }

    /// Runs the real `cargo metadata` against a temporary workspace.
    #[test]
    fn read_workspace_reads_renames_kinds_targets_and_features() {
        let tmp = tempfile::tempdir().unwrap();
        let write = |rel: &str, text: &str| {
            let path = tmp.path().join(rel);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        };
        write(
            "Cargo.toml",
            r#"[package]
name = "consumer"
version = "0.1.0"
edition = "2021"

[features]
with-extra = ["dep:extra"]

[dependencies]
alias = { package = "realpkg", path = "realpkg" }
extra = { path = "extra", optional = true }

[target.'cfg(windows)'.dependencies]
winonly = { path = "winonly" }

[dev-dependencies]
helper = { path = "helper" }
versioned = { path = "versioned", version = "0.1" }
"#,
        );
        write("src/lib.rs", "");
        for name in ["realpkg", "extra", "winonly", "helper", "versioned"] {
            write(
                &format!("{name}/Cargo.toml"),
                &format!("[package]\nname = \"{name}\"\nversion = \"0.1.0\"\nedition = \"2021\"\n"),
            );
            write(&format!("{name}/src/lib.rs"), "");
        }
        let (layout, declarations) = read_workspace(
            &tmp.path().join("Cargo.toml"),
            "consumer",
            &Toolchain::for_tests(),
        )
        .unwrap();
        assert_eq!(layout.members.len(), 1, "{layout:?}");
        assert!(declarations.metadata.is_none(), "{declarations:?}");
        let consumer = declarations.dylib.expect("the dylib package");
        let find = |package: &str| {
            consumer
                .dependencies
                .iter()
                .find(|dep| dep.package == package)
                .unwrap_or_else(|| panic!("{package}: {consumer:?}"))
                .clone()
        };
        assert_eq!(find("realpkg").rename.as_deref(), Some("alias"));
        assert!(find("extra").optional);
        assert_eq!(find("winonly").target.as_deref(), Some("cfg(windows)"));
        assert_eq!(find("helper").kind, DependencyKind::Dev);
        assert_eq!(consumer.features_enabling("extra"), ["with-extra"]);
        // A path dependency carries its directory and no source; the
        // requirement is `*` without a `version`.
        assert_eq!(
            find("realpkg").path.map(|path| canonical(&path)),
            Some(canonical(&tmp.path().join("realpkg")))
        );
        assert_eq!(find("realpkg").source, None);
        assert_eq!(find("realpkg").req, Requirement::Any);
        assert_eq!(find("versioned").req, Requirement::parse("^0.1"));
    }

    /// Runs the real `cargo metadata` against a workspace shaped like a
    /// staged suite workspace.
    #[test]
    fn load_staged_reads_the_dylib_and_collector_members() {
        let tmp = tempfile::tempdir().unwrap();
        let write = |rel: &str, text: &str| {
            let path = tmp.path().join(rel);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        };
        write(
            "Cargo.toml",
            "[workspace]\nmembers = [\"dylib\", \"collector\", \"staged-path-deps/leaf\"]\n",
        );
        write(
            "dylib/Cargo.toml",
            "[package]\nname = \"consumer\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n\
             [dependencies]\nleaf = { path = \"../staged-path-deps/leaf\" }\n",
        );
        write(
            "collector/Cargo.toml",
            "[package]\nname = \"collector-pkg\"\nversion = \"0.0.0\"\nedition = \"2021\"\n\n\
             [dependencies]\nalias = { package = \"leaf\", path = \"../staged-path-deps/leaf\" }\n",
        );
        write(
            "staged-path-deps/leaf/Cargo.toml",
            "[package]\nname = \"leaf\"\nversion = \"0.2.0\"\nedition = \"2021\"\n",
        );
        for member in ["dylib", "collector", "staged-path-deps/leaf"] {
            write(&format!("{member}/src/lib.rs"), "");
        }
        let staged = load_staged(
            &tmp.path().join("Cargo.toml"),
            "consumer",
            "collector-pkg",
            &Toolchain::for_tests(),
        )
        .unwrap();
        assert_eq!(staged.dylib.name, "consumer");
        assert_eq!(staged.collector.dependencies[0].key(), "alias");
        assert_eq!(
            staged.dylib.dependencies[0].path.as_deref().map(canonical),
            Some(canonical(&tmp.path().join("staged-path-deps/leaf")))
        );
        match load_staged(
            &tmp.path().join("Cargo.toml"),
            "consumer",
            "missing",
            &Toolchain::for_tests(),
        ) {
            Err(Error::JsonParse { message, .. }) => {
                assert!(message.contains("`missing`"), "{message}");
            }
            other => panic!("expected JsonParse, got {other:?}"),
        }
    }

    #[test]
    fn read_workspace_reports_a_cargo_metadata_failure() {
        let tmp = tempfile::tempdir().unwrap();
        let manifest = tmp.path().join("Cargo.toml");
        std::fs::write(&manifest, "this is not toml [").unwrap();
        match read_workspace(&manifest, "consumer", &Toolchain::for_tests()) {
            Err(Error::Session(outcome @ Outcome::CargoMetadataFailed { .. })) => {
                assert_eq!(outcome.exit_code(), crate::exit::ExitCode::DylibBuildFailed);
                let rendered = outcome.to_string();
                assert!(
                    rendered.starts_with("lihaaf: `cargo metadata` failed"),
                    "{rendered}"
                );
                assert!(!rendered.contains("dylib build failed"), "{rendered}");
                // The invocation is the command that ran, ready to paste.
                assert!(rendered.contains("invocation: cd "), "{rendered}");
                assert!(
                    rendered.contains(&format!(
                        " && RUSTC=rustc cargo metadata --color never --format-version 1 --no-deps \
                         --manifest-path {}",
                        crate::command_line::quote(manifest.as_os_str())
                    )),
                    "{rendered}"
                );
            }
            other => panic!("expected CargoMetadataFailed, got {other:?}"),
        }
    }

    /// Write each `(relative path, contents)` of `files` under `root`, with
    /// an empty `src/lib.rs` beside every package manifest.
    fn write_files(root: &Path, files: &[(&str, &str)]) {
        for (rel, text) in files {
            let path = root.join(rel);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, text).unwrap();
            if text.contains("[package]") {
                let lib = path.with_file_name("src/lib.rs");
                std::fs::create_dir_all(lib.parent().unwrap()).unwrap();
                std::fs::write(lib, "").unwrap();
            }
        }
    }

    /// A package manifest named `name`, `rest` appended.
    fn manifest(name: &str, rest: &str) -> String {
        format!("[package]\nname = \"{name}\"\nversion = \"0.0.0\"\nedition = \"2021\"\n\n{rest}")
    }

    /// The packages outside the workspace that path dependencies name are
    /// found from every member outward, in every table and for every
    /// platform — a rename, a build-dependency, a dev-dependency, one for
    /// another platform, an optional one — each once: a dev-dependency back
    /// on a package already reached (a cycle) and two packages naming one
    /// package (a diamond) end the walk instead of repeating it. A member
    /// reached by a path is no path package. A path whose manifest is not
    /// there is listed once, however many declarations name it, and
    /// nothing is read through it. Cargo runs once for the workspace and
    /// once for each other workspace reached: `b` and `c` share one.
    #[cfg(unix)]
    #[test]
    fn path_packages_are_walked_once_through_cycles_and_diamonds() {
        let tmp = tempfile::tempdir().unwrap();
        // Canonical, so the paths Cargo reports start with it.
        let root = &tmp.path().canonicalize().unwrap();
        let app = manifest(
            "app",
            "[dependencies]\na = { path = \"../a\" }\n\n\
             [dev-dependencies]\ninner = { path = \"inner\" }\n\n[workspace]\n",
        );
        let inner = manifest("inner", "[dependencies]\ne = { path = \"../../e\" }\n");
        let a = manifest(
            "a",
            "[dependencies]\nbee = { package = \"b\", path = \"../w2/b\" }\n\n\
             [build-dependencies]\nc = { path = \"../w2/c\" }\n\n\
             [target.'cfg(windows)'.dependencies]\ngone = { path = \"../gone\" }\n",
        );
        let b = manifest(
            "b",
            "[target.'cfg(any())'.dependencies]\nd = { path = \"../../d\" }\n",
        );
        let c = manifest("c", "[dev-dependencies]\nd = { path = \"../../d\" }\n");
        let d = manifest(
            "d",
            "[dependencies]\nbare = { path = \"../bare\", optional = true }\n\n\
             [dev-dependencies]\na = { path = \"../a\" }\n",
        );
        let e = manifest("e", "[dependencies]\nagain = { path = \"../gone\" }\n");
        write_files(
            root,
            &[
                ("app/Cargo.toml", &app),
                ("app/inner/Cargo.toml", &inner),
                ("a/Cargo.toml", &a),
                ("w2/Cargo.toml", "[workspace]\nmembers = [\"b\", \"c\"]\n"),
                ("w2/b/Cargo.toml", &b),
                ("w2/c/Cargo.toml", &c),
                ("d/Cargo.toml", &d),
                ("e/Cargo.toml", &e),
            ],
        );
        std::fs::create_dir(root.join("bare")).unwrap();
        // A Cargo that logs every run beside itself.
        let cargo = root.join("bin/cargo");
        std::fs::create_dir_all(cargo.parent().unwrap()).unwrap();
        crate::util::test_support::write_executable(
            &cargo,
            "#!/bin/sh\nprintf '%s\\n' \"$*\" >> \"$(dirname \"$0\")/runs.log\"\n\
             exec cargo \"$@\"\n",
        );
        let toolchain = Toolchain {
            cargo: cargo.clone().into_os_string(),
            ..Toolchain::for_tests()
        };

        let metadata = run_cargo_metadata(&root.join("app/Cargo.toml"), &toolchain).unwrap();
        let walk = path_packages(&metadata.packages, &toolchain).unwrap();
        assert!(walk.warnings.is_empty(), "{:?}", walk.warnings);
        let found = walk.packages;
        let mut reached: Vec<(String, &str)> = found
            .iter()
            .map(|package| {
                let dir = package.dir.strip_prefix(root).unwrap();
                (dir.display().to_string(), package.key.as_str())
            })
            .collect();
        reached.sort();
        assert_eq!(
            reached,
            [
                ("a".to_string(), "a"),
                ("bare".to_string(), "bare"),
                ("d".to_string(), "d"),
                ("e".to_string(), "e"),
                ("gone".to_string(), "gone"),
                ("w2/b".to_string(), "bee"),
                ("w2/c".to_string(), "c"),
            ],
            "{found:?}"
        );
        let declarer = |key: &str| {
            found
                .iter()
                .find(|package| package.key == key)
                .map(|package| package.declarer.as_str())
        };
        assert_eq!(declarer("a"), Some("app"));
        assert_eq!(declarer("e"), Some("inner"));
        assert_eq!(declarer("bee"), Some("a"));
        assert_eq!(declarer("bare"), Some("d"));
        assert_eq!(declarer("gone"), Some("a"), "listed once: {found:?}");
        assert!(
            matches!(declarer("d"), Some("b" | "c")),
            "the first of the two packages naming it: {found:?}"
        );
        let runs = std::fs::read_to_string(root.join("bin/runs.log")).unwrap();
        let manifests: Vec<String> = runs
            .lines()
            .map(|line| {
                assert!(line.starts_with("metadata "), "{line}");
                let manifest = line.rsplit_once(' ').unwrap().1;
                Path::new(manifest)
                    .strip_prefix(root)
                    .unwrap()
                    .display()
                    .to_string()
            })
            .collect();
        assert_eq!(
            manifests,
            [
                "app/Cargo.toml",
                "a/Cargo.toml",
                "e/Cargo.toml",
                "w2/b/Cargo.toml",
                "d/Cargo.toml",
            ],
            "one run per workspace, each package read once"
        );
    }

    /// A package is its directory: `other/mirror`, whose `Cargo.toml` is a
    /// symbolic link to `helper`'s, is a package of its own — Cargo builds
    /// it from `other/mirror` and resolves its relative paths there — so it
    /// is listed and read although its manifest is a file already read,
    /// and its `../leaf` is `other/leaf`, not `helper`'s `leaf`. (The walk
    /// used to skip it as `helper`, already reached.)
    #[cfg(unix)]
    #[test]
    fn a_package_whose_manifest_links_to_another_is_read_from_its_own_directory() {
        let tmp = tempfile::tempdir().unwrap();
        let root = &tmp.path().canonicalize().unwrap();
        let app = manifest(
            "app",
            "[dependencies]\nhelper = { path = \"../helper\" }\n\n[workspace]\n",
        );
        let helper = manifest(
            "helper",
            "[dependencies]\nleaf = { path = \"../leaf\" }\n\n\
             [target.'cfg(any())'.dependencies]\n\
             mirror = { path = \"../other/mirror\", package = \"helper\" }\n",
        );
        let leaf = manifest("leaf", "");
        write_files(
            root,
            &[
                ("app/Cargo.toml", &app),
                ("helper/Cargo.toml", &helper),
                ("leaf/Cargo.toml", &leaf),
                ("other/leaf/Cargo.toml", &leaf),
            ],
        );
        std::fs::create_dir_all(root.join("other/mirror/src")).unwrap();
        std::fs::write(root.join("other/mirror/src/lib.rs"), "").unwrap();
        std::os::unix::fs::symlink(
            "../../helper/Cargo.toml",
            root.join("other/mirror/Cargo.toml"),
        )
        .unwrap();
        let toolchain = Toolchain::for_tests();
        let metadata = run_cargo_metadata(&root.join("app/Cargo.toml"), &toolchain).unwrap();
        let walk = path_packages(&metadata.packages, &toolchain).unwrap();
        assert!(walk.warnings.is_empty(), "{:?}", walk.warnings);
        let found = walk.packages;
        let reached: Vec<(String, &str, &str)> = found
            .iter()
            .map(|package| {
                let dir = package.dir.strip_prefix(root).unwrap();
                (
                    dir.display().to_string(),
                    package.key.as_str(),
                    package.declarer.as_str(),
                )
            })
            .collect();
        for expected in [
            ("helper".to_string(), "helper", "app"),
            ("leaf".to_string(), "leaf", "helper"),
            ("other/mirror".to_string(), "mirror", "helper"),
            ("other/leaf".to_string(), "leaf", "helper"),
        ] {
            assert!(reached.contains(&expected), "{expected:?}: {reached:?}");
        }
        let dirs: Vec<&String> = reached.iter().map(|(dir, _, _)| dir).collect();
        let mut unique = dirs.clone();
        unique.sort();
        unique.dedup();
        assert_eq!(unique.len(), dirs.len(), "each directory once: {reached:?}");
    }

    /// The packages `walk` found, as `(directory relative to root, key,
    /// declarer)`.
    fn found_in(walk: &PathWalk, root: &Path) -> Vec<(String, String, String)> {
        walk.packages
            .iter()
            .map(|package| {
                (
                    package
                        .dir
                        .strip_prefix(root)
                        .unwrap()
                        .display()
                        .to_string(),
                    package.key.clone(),
                    package.declarer.clone(),
                )
            })
            .collect()
    }

    /// A path package Cargo cannot load on its own — here one inside another
    /// workspace's directory that the workspace neither lists nor excludes,
    /// which a dependent build reads without complaint — does not stop the
    /// walk (it used to, with exit 65): it is listed, the path dependencies
    /// its own manifest declares are walked in every table and platform,
    /// those it inherits from its workspace are not, and one warning names
    /// the package, Cargo's error, and what was not read.
    #[test]
    fn a_path_package_cargo_cannot_load_is_read_from_its_own_manifest() {
        let tmp = tempfile::tempdir().unwrap();
        let root = &tmp.path().canonicalize().unwrap();
        let app = manifest(
            "app",
            "[dependencies]\nhelper = { path = \"../ws/helper\" }\n",
        );
        let member = manifest("member", "");
        let helper = manifest(
            "helper",
            "[dependencies]\nleaf = { path = \"../../leaf\" }\n\
             inherited = { workspace = true }\n\n\
             [dev-dependencies]\ndev-leaf = { path = \"./../../dev-leaf\" }\n\n\
             [target.'cfg(any())'.build-dependencies]\nbuild-leaf = { path = \"/abs/build-leaf\" }\n",
        );
        let leaf = manifest("leaf", "");
        write_files(
            root,
            &[
                ("app/Cargo.toml", &app),
                (
                    "ws/Cargo.toml",
                    "[workspace]\nmembers = [\"member\"]\n\n\
                     [workspace.dependencies]\ninherited = { path = \"inherited\" }\n",
                ),
                ("ws/member/Cargo.toml", &member),
                ("ws/helper/Cargo.toml", &helper),
                ("leaf/Cargo.toml", &leaf),
            ],
        );
        let toolchain = Toolchain::for_tests();
        let metadata = run_cargo_metadata(&root.join("app/Cargo.toml"), &toolchain).unwrap();
        let walk = path_packages(&metadata.packages, &toolchain).unwrap();
        let mut found = found_in(
            &PathWalk {
                packages: walk
                    .packages
                    .iter()
                    .filter(|package| package.dir.starts_with(root))
                    .cloned()
                    .collect(),
                warnings: Vec::new(),
            },
            root,
        );
        found.sort();
        let owned = |dir: &str, key: &str, declarer: &str| {
            (dir.to_string(), key.to_string(), declarer.to_string())
        };
        assert_eq!(
            found,
            [
                owned("dev-leaf", "dev-leaf", "helper"),
                owned("leaf", "leaf", "helper"),
                owned("ws/helper", "helper", "app"),
            ]
        );
        assert!(
            walk.packages
                .iter()
                .any(|package| package.dir == Path::new("/abs/build-leaf")),
            "{:?}",
            walk.packages
        );
        assert_eq!(walk.warnings.len(), 1, "{:?}", walk.warnings);
        let warning = &walk.warnings[0];
        assert!(!warning.contains('\u{1b}'), "{warning:?}");
        assert!(
            warning.starts_with(
                "`cargo metadata` could not read `helper`, a path dependency of `app` (error: "
            ),
            "{warning}"
        );
        assert!(
            warning.contains(&format!(
                "lihaaf read the path dependencies its manifest {} declares itself; those it \
                 inherits from its workspace (`workspace = true`) are not checked",
                root.join("ws/helper/Cargo.toml").display()
            )),
            "{warning}"
        );
    }

    /// A sparse checkout of a path package's workspace — its `members`
    /// names a directory that is not there — makes `cargo metadata` of the
    /// package fail, though a dependent build loads it, taking inherited
    /// values from the workspace root alone. The walk goes on with a
    /// warning; the package's own path dependencies are read.
    #[test]
    fn a_sparse_checkout_of_a_path_packages_workspace_does_not_stop_the_walk() {
        let tmp = tempfile::tempdir().unwrap();
        let root = &tmp.path().canonicalize().unwrap();
        let app = manifest(
            "app",
            "[dependencies]\nhelper = { path = \"../ws/helper\" }\n\n[workspace]\n",
        );
        let helper = manifest(
            "helper",
            "[dependencies]\nleaf = { path = \"../../leaf\" }\n",
        );
        let leaf = manifest("leaf", "");
        write_files(
            root,
            &[
                ("app/Cargo.toml", &app),
                (
                    "ws/Cargo.toml",
                    "[workspace]\nmembers = [\"helper\", \"not-checked-out\"]\n",
                ),
                ("ws/helper/Cargo.toml", &helper),
                ("leaf/Cargo.toml", &leaf),
            ],
        );
        let toolchain = Toolchain::for_tests();
        let metadata = run_cargo_metadata(&root.join("app/Cargo.toml"), &toolchain).unwrap();
        let walk = path_packages(&metadata.packages, &toolchain).unwrap();
        let mut found = found_in(&walk, root);
        found.sort();
        assert_eq!(
            found,
            [
                ("leaf".to_string(), "leaf".to_string(), "helper".to_string()),
                (
                    "ws/helper".to_string(),
                    "helper".to_string(),
                    "app".to_string()
                ),
            ]
        );
        assert_eq!(walk.warnings.len(), 1, "{:?}", walk.warnings);
        assert!(
            walk.warnings[0].contains("not-checked-out"),
            "Cargo's error names the missing member: {}",
            walk.warnings[0]
        );
    }

    /// A path package neither Cargo nor lihaaf can read — its manifest is
    /// not TOML — is listed with a warning saying so, and nothing is read
    /// through it; the walk goes on.
    #[test]
    fn a_path_package_whose_manifest_cannot_be_read_is_listed_with_a_warning() {
        let tmp = tempfile::tempdir().unwrap();
        let root = &tmp.path().canonicalize().unwrap();
        // No `[workspace]` of its own: a workspace root's `cargo metadata`
        // would load `broken` with its members, and fail first.
        let app = manifest(
            "app",
            "[dependencies]\nbroken = { path = \"../broken\" }\n\
             leaf = { path = \"../leaf\" }\n",
        );
        let leaf = manifest("leaf", "");
        write_files(
            root,
            &[
                ("app/Cargo.toml", &app),
                ("broken/Cargo.toml", "[package\nname = "),
                ("leaf/Cargo.toml", &leaf),
            ],
        );
        let toolchain = Toolchain::for_tests();
        let metadata = run_cargo_metadata(&root.join("app/Cargo.toml"), &toolchain).unwrap();
        let walk = path_packages(&metadata.packages, &toolchain).unwrap();
        let mut found = found_in(&walk, root);
        found.sort();
        assert_eq!(
            found,
            [
                (
                    "broken".to_string(),
                    "broken".to_string(),
                    "app".to_string()
                ),
                ("leaf".to_string(), "leaf".to_string(), "app".to_string()),
            ]
        );
        assert_eq!(walk.warnings.len(), 1, "{:?}", walk.warnings);
        assert!(
            walk.warnings[0].contains(&format!(
                "and lihaaf could not read its manifest {} either (",
                root.join("broken/Cargo.toml").display()
            )) && walk.warnings[0]
                .ends_with("): no package it names is checked against lihaaf's directories."),
            "{}",
            walk.warnings[0]
        );
    }

    /// Path dependencies join their declaring manifest's directory as Cargo
    /// joins them: lexically, `..` removing the component before it, and an
    /// absolute path standing for itself.
    #[test]
    fn path_dependencies_join_their_directory_as_cargo_joins_them() {
        let base = Path::new("/w/ws/helper");
        for (relative, joined) in [
            ("../../leaf", "/w/leaf"),
            ("./../x/./y", "/w/ws/x/y"),
            ("sub", "/w/ws/helper/sub"),
            ("/abs/elsewhere", "/abs/elsewhere"),
            ("../../../../../up", "/up"),
        ] {
            assert_eq!(
                join_like_cargo(base, Path::new(relative)),
                Path::new(joined),
                "{relative}"
            );
        }
    }

    /// The line of Cargo's output a warning quotes: its first `error:` line,
    /// else its first line that is not blank.
    #[test]
    fn the_quoted_cargo_line_is_its_first_error() {
        assert_eq!(
            cargo_error_line("warning: x\n\nerror: failed to load\n  caused by: y\n"),
            "error: failed to load"
        );
        assert_eq!(
            cargo_error_line("\n  something odd\nmore\n"),
            "something odd"
        );
        assert_eq!(cargo_error_line(""), "no error output");
    }

    /// A path dependency whose manifest lihaaf cannot inspect — a
    /// directory on its way it may not search — is an error naming it, not
    /// a package without dependencies: it could name packages inside the
    /// directories lihaaf removes.
    #[cfg(unix)]
    #[test]
    fn a_path_package_that_cannot_be_inspected_stops_the_walk() {
        use std::os::unix::fs::PermissionsExt;

        let tmp = tempfile::tempdir().unwrap();
        let root = &tmp.path().canonicalize().unwrap();
        let app = manifest(
            "app",
            "[dependencies]\nhelper = { path = \"../locked/helper\" }\n",
        );
        let helper = manifest("helper", "");
        write_files(
            root,
            &[
                ("app/Cargo.toml", &app),
                ("locked/helper/Cargo.toml", &helper),
            ],
        );
        let toolchain = Toolchain::for_tests();
        let metadata = run_cargo_metadata(&root.join("app/Cargo.toml"), &toolchain).unwrap();
        let locked = root.join("locked");
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).unwrap();
        let searchable = std::fs::read_dir(&locked).is_ok();
        let result = path_packages(&metadata.packages, &toolchain);
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o755)).unwrap();
        if searchable {
            // Permission bits do not stop this user (root): nothing to check.
            return;
        }
        match result {
            Err(Error::Io { context, path, .. }) => {
                assert!(
                    context.starts_with(
                        "inspecting the manifest of `helper`, a path dependency of `app`"
                    ),
                    "{context}"
                );
                assert_eq!(path, Some(root.join("locked/helper/Cargo.toml")));
            }
            other => panic!("expected an I/O error, got {other:?}"),
        }
    }

    /// A path dependency on a manifest that declares no package — a
    /// virtual workspace manifest, which Cargo lists no package for — is
    /// `CONFIG_INVALID` naming the dependency, not a package without
    /// dependencies (no build can depend on it either).
    #[test]
    fn a_path_dependency_on_no_package_is_config_invalid() {
        let tmp = tempfile::tempdir().unwrap();
        let root = &tmp.path().canonicalize().unwrap();
        let app = manifest("app", "[dependencies]\nv = { path = \"../virtual\" }\n");
        let member = manifest("member", "");
        write_files(
            root,
            &[
                ("app/Cargo.toml", &app),
                (
                    "virtual/Cargo.toml",
                    "[workspace]\nmembers = [\"member\"]\nresolver = \"2\"\n",
                ),
                ("virtual/member/Cargo.toml", &member),
            ],
        );
        let toolchain = Toolchain::for_tests();
        let metadata = run_cargo_metadata(&root.join("app/Cargo.toml"), &toolchain).unwrap();
        match path_packages(&metadata.packages, &toolchain) {
            Err(Error::Session(Outcome::ConfigInvalid { message })) => {
                crate::error::assert_config_diagnostic(&message);
                assert!(
                    message.starts_with(&format!(
                        "`v`, a path dependency of `app`, names {}, whose manifest declares no \
                         package",
                        root.join("virtual").display()
                    )),
                    "{message}"
                );
            }
            other => panic!("expected CONFIG_INVALID, got {other:?}"),
        }
    }

    /// The `cargo metadata` fields lihaaf decides with are read strictly:
    /// a dependency without `kind`, `req`, `optional`, `source`, `rename`,
    /// or `target` — `null` where Cargo has nothing to say — and a package
    /// without `version`, `dependencies`, or `features` are output lihaaf
    /// cannot read, and so is a dependency kind it does not know. They
    /// used to become a `[dependencies]` entry accepting any version, a
    /// version of `""`, and no declarations.
    #[test]
    fn metadata_declarations_are_read_strictly() {
        let dependency = serde_json::json!({
            "name": "leaf", "rename": null, "kind": null, "target": null,
            "optional": false, "req": "^1",
            "source": "registry+https://github.com/rust-lang/crates.io-index",
            "uses_default_features": true, "features": [], "registry": null,
        });
        let package = |dependency: serde_json::Value| {
            serde_json::json!({
                "name": "consumer", "version": "0.1.0",
                "manifest_path": "/w/Cargo.toml",
                "dependencies": [dependency], "features": {},
            })
        };
        let read = |package: serde_json::Value| -> Result<PackageDeclarations, String> {
            let package: MetadataPackage =
                serde_json::from_value(package).map_err(|e| e.to_string())?;
            PackageDeclarations::try_from(package)
        };
        let complete = read(package(dependency.clone())).unwrap();
        assert_eq!(complete.dependencies[0].kind, DependencyKind::Normal);
        assert_eq!(complete.dependencies[0].req, Requirement::parse("^1"));

        for field in ["kind", "req", "optional", "source", "rename", "target"] {
            let mut missing = dependency.clone();
            missing.as_object_mut().unwrap().remove(field);
            let error = read(package(missing)).unwrap_err();
            assert!(
                error.contains(&format!("missing field `{field}`")),
                "{field}: {error}"
            );
        }
        for field in ["version", "dependencies", "features"] {
            let mut missing = package(dependency.clone());
            missing.as_object_mut().unwrap().remove(field);
            let error = read(missing).unwrap_err();
            assert!(
                error.contains(&format!("missing field `{field}`")),
                "{field}: {error}"
            );
        }
        let mut unknown = dependency.clone();
        unknown["kind"] = serde_json::json!("artifact");
        let error = read(package(unknown)).unwrap_err();
        assert!(
            error.contains("the dependency `leaf` of `consumer` has the kind `artifact`"),
            "{error}"
        );
        // `path` is written for path dependencies only.
        let mut path = dependency;
        path["source"] = serde_json::Value::Null;
        path["path"] = serde_json::json!("/w/leaf");
        let read_path = read(package(path)).unwrap();
        assert_eq!(
            read_path.dependencies[0].path.as_deref(),
            Some(Path::new("/w/leaf"))
        );
    }

    /// The configuration package is the one whose manifest is the
    /// configuration's file — by file identity, so another spelling of it
    /// (through a symbolic link) finds it — and a manifest no package has
    /// is an error, where its declarations used to go missing silently.
    #[test]
    fn the_configuration_package_is_found_by_its_file_or_not_at_all() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("ws");
        let write = |rel: &str, text: &str| {
            let path = root.join(rel);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        };
        write(
            "Cargo.toml",
            "[workspace]\nmembers = [\"consumer\", \"tests-pkg\"]\n",
        );
        for name in ["consumer", "tests-pkg"] {
            write(
                &format!("{name}/Cargo.toml"),
                &format!("[package]\nname = \"{name}\"\nversion = \"0.1.0\"\nedition = \"2021\"\n"),
            );
            write(&format!("{name}/src/lib.rs"), "");
        }
        // The whole workspace seen through a link.
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&root, tmp.path().join("alias")).unwrap();
            let (_, declarations) = read_workspace(
                &tmp.path().join("alias/tests-pkg/Cargo.toml"),
                "consumer",
                &Toolchain::for_tests(),
            )
            .unwrap();
            assert_eq!(
                declarations.dylib.as_ref().map(|d| d.name.as_str()),
                Some("consumer")
            );
            assert_eq!(
                declarations.metadata.as_ref().map(|d| d.name.as_str()),
                Some("tests-pkg"),
                "found through the link"
            );
        }
        // The workspace root's manifest is no package's.
        match read_workspace(
            &root.join("Cargo.toml"),
            "consumer",
            &Toolchain::for_tests(),
        ) {
            Err(Error::JsonParse { message, .. }) => {
                assert!(
                    message.contains("the workspace lists no package whose manifest is"),
                    "{message}"
                );
            }
            other => panic!("expected JsonParse, got {other:?}"),
        }
    }
}
