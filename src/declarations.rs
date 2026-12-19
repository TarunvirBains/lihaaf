//! Dependency declarations read with `cargo metadata`.
//!
//! The build graph (see [`crate::dylib::DependencyArtifacts`]) says which
//! libraries Cargo built; it does not say under which name a package
//! refers to its dependencies, nor why an expected dependency is absent.
//! The declarations in the `Cargo.toml` of the dylib package and of the
//! package holding `[package.metadata.lihaaf]` answer both:
//!
//! - a dependency key that renames a package (`alias = { package =
//!   "realpkg" }`) is the name fixtures use for it, so an `extern_crates`
//!   / `dev_deps` entry may spell it that way;
//! - an entry that resolves to nothing can be traced to an optional
//!   dependency the suite's features do not enable, a dependency declared
//!   only for another platform, a `[dev-dependencies]` or
//!   `[build-dependencies]` entry the suite build does not link, or no
//!   declaration at all — and the error can say which.
//!
//! `cargo metadata --no-deps` reports exactly these declarations with
//! workspace inheritance (`{ workspace = true }`) already resolved, needs
//! no dependency resolution, and never touches the network.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Command;

use serde::Deserialize;

use crate::error::{Error, Outcome};

/// The declarations of the packages a suite's resolution consults.
#[derive(Debug, Clone, Default)]
pub(crate) struct Declarations {
    /// The `dylib_crate` package, when `cargo metadata` could see it.
    pub(crate) dylib: Option<PackageDeclarations>,
    /// The package whose `Cargo.toml` holds `[package.metadata.lihaaf]`,
    /// when it is not the dylib package.
    pub(crate) metadata: Option<PackageDeclarations>,
}

/// One package's dependency declarations and feature table.
#[derive(Debug, Clone, Default)]
pub(crate) struct PackageDeclarations {
    /// The package name.
    pub(crate) name: String,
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
}

impl PackageDeclarations {
    /// Features of this package that enable the optional dependency
    /// declared under `key` directly: those listing `dep:<key>`, `<key>`,
    /// `<key>/<feature>`, or `<key>?/<feature>`, plus the implicit feature
    /// Cargo creates for an optional dependency no feature names with
    /// `dep:`.
    pub(crate) fn features_enabling(&self, key: &str) -> Vec<String> {
        let explicit = format!("dep:{key}");
        let mut enabling: Vec<String> = self
            .features
            .iter()
            .filter(|(_, enables)| {
                enables.iter().any(|item| {
                    item == &explicit
                        || item == key
                        || item
                            .split_once('/')
                            .is_some_and(|(dep, _)| dep.trim_end_matches('?') == key)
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

impl Declarations {
    /// The declarations of each consulted package, without duplicates.
    pub(crate) fn packages(&self) -> impl Iterator<Item = &PackageDeclarations> {
        self.dylib.iter().chain(self.metadata.iter())
    }

    /// Declarations whose packages the suite build compiles for fixtures:
    /// the dylib package's `[dependencies]` (every platform), and for a
    /// `build_targets = ["tests"]` suite also the top-level
    /// `[dev-dependencies]` of the package holding the configuration,
    /// which the collector package builds. The declaring package comes
    /// along for messages.
    pub(crate) fn linked(
        &self,
        staged: bool,
    ) -> impl Iterator<Item = (&PackageDeclarations, &DeclaredDependency)> {
        let dylib = self.dylib.iter().flat_map(|package| {
            package
                .dependencies
                .iter()
                .filter(|dep| dep.kind == DependencyKind::Normal)
                .map(move |dep| (package, dep))
        });
        let collected = staged
            .then(|| self.metadata.as_ref().or(self.dylib.as_ref()))
            .flatten()
            .into_iter()
            .flat_map(|package| {
                package
                    .dependencies
                    .iter()
                    .filter(|dep| dep.kind == DependencyKind::Dev && dep.target.is_none())
                    .map(move |dep| (package, dep))
            });
        dylib.chain(collected)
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
    packages: Vec<MetadataPackage>,
}

#[derive(Debug, Deserialize)]
struct MetadataPackage {
    name: String,
    manifest_path: PathBuf,
    #[serde(default)]
    dependencies: Vec<MetadataDependency>,
    #[serde(default)]
    features: BTreeMap<String, Vec<String>>,
}

#[derive(Debug, Deserialize)]
struct MetadataDependency {
    name: String,
    #[serde(default)]
    rename: Option<String>,
    #[serde(default)]
    kind: Option<String>,
    #[serde(default)]
    target: Option<String>,
    #[serde(default)]
    optional: bool,
}

impl From<MetadataPackage> for PackageDeclarations {
    fn from(package: MetadataPackage) -> Self {
        Self {
            name: package.name,
            features: package.features,
            dependencies: package
                .dependencies
                .into_iter()
                .map(|dep| DeclaredDependency {
                    package: dep.name,
                    rename: dep.rename,
                    kind: match dep.kind.as_deref() {
                        Some("dev") => DependencyKind::Dev,
                        Some("build") => DependencyKind::Build,
                        _ => DependencyKind::Normal,
                    },
                    target: dep.target,
                    optional: dep.optional,
                })
                .collect(),
        }
    }
}

/// Load the declarations of the dylib package and of the package whose
/// manifest is `metadata_manifest`.
///
/// One `cargo metadata --no-deps` run over the workspace of
/// `metadata_manifest` covers both when the dylib package is a member of
/// that workspace. When it is not (a path dependency outside the
/// workspace), a second run over `dylib_manifest` — the manifest Cargo
/// reported for the dylib — fills it in.
///
/// # Errors
///
/// [`Outcome::DylibBuildFailed`] carrying the `cargo metadata`
/// invocation when it fails, and [`Error::JsonParse`] when its output
/// does not parse. Both mean Cargo cannot describe a workspace it just
/// built, so resolving entries without the declarations would guess.
pub(crate) fn load(
    metadata_manifest: &Path,
    dylib_crate: &str,
    dylib_manifest: Option<&Path>,
) -> Result<Declarations, Error> {
    let workspace = run_cargo_metadata(metadata_manifest)?;
    let metadata_key = canonical(metadata_manifest);
    let mut metadata = None;
    let mut dylib = None;
    for package in workspace.packages {
        if canonical(&package.manifest_path) == metadata_key {
            metadata = Some(PackageDeclarations::from(package));
        } else if package.name == dylib_crate {
            dylib = Some(PackageDeclarations::from(package));
        }
    }
    // The configuration usually lives in the dylib package itself.
    if dylib.is_none()
        && metadata
            .as_ref()
            .is_some_and(|package| package.name == dylib_crate)
    {
        return Ok(Declarations {
            dylib: metadata,
            metadata: None,
        });
    }
    if dylib.is_none()
        && let Some(manifest) = dylib_manifest
        && canonical(manifest) != metadata_key
    {
        dylib = run_cargo_metadata(manifest)?
            .packages
            .into_iter()
            .find(|package| package.name == dylib_crate)
            .map(PackageDeclarations::from);
    }
    Ok(Declarations { dylib, metadata })
}

fn run_cargo_metadata(manifest: &Path) -> Result<Metadata, Error> {
    let mut cmd = Command::new("cargo");
    cmd.arg("metadata")
        .arg("--format-version")
        .arg("1")
        .arg("--no-deps")
        .arg("--manifest-path")
        .arg(manifest);
    let invocation = format!(
        "cargo metadata --format-version 1 --no-deps --manifest-path {:?}",
        manifest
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
    serde_json::from_slice(&output.stdout).map_err(|e| Error::JsonParse {
        context: invocation,
        message: e.to_string(),
    })
}

/// `path` canonicalized when possible, for comparing manifest paths that
/// may differ only in symlinks or `..` components.
fn canonical(path: &Path) -> PathBuf {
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
        }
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
        };
        assert_eq!(package.features_enabling("extra"), ["with-extra"]);
        // No `dep:serde` anywhere, so the implicit `serde` feature exists.
        assert_eq!(package.features_enabling("serde"), ["serde", "serde-std"]);
        assert_eq!(package.features_enabling("legacy"), ["legacy", "old"]);
    }

    #[test]
    fn linked_declarations_depend_on_the_build_path() {
        let declarations = Declarations {
            dylib: Some(PackageDeclarations {
                name: "consumer".into(),
                features: BTreeMap::new(),
                dependencies: vec![
                    dep("leaf", None, DependencyKind::Normal),
                    dep("helper-for-dylib-tests", None, DependencyKind::Dev),
                    dep("cc", None, DependencyKind::Build),
                ],
            }),
            metadata: Some(PackageDeclarations {
                name: "consumer-tests".into(),
                features: BTreeMap::new(),
                dependencies: vec![dep("pkg-a", None, DependencyKind::Dev), {
                    let mut target_only = dep("winonly", None, DependencyKind::Dev);
                    target_only.target = Some("cfg(windows)".into());
                    target_only
                }],
            }),
        };
        let keys = |staged| {
            declarations
                .linked(staged)
                .map(|(_, dep)| dep.package.clone())
                .collect::<Vec<_>>()
        };
        assert_eq!(keys(false), ["leaf"]);
        assert_eq!(keys(true), ["leaf", "pkg-a"]);
        let mentions: Vec<_> = declarations
            .mentioning("cc")
            .into_iter()
            .map(|(package, dep)| (package.name.clone(), dep.kind))
            .collect();
        assert_eq!(mentions, [("consumer".to_string(), DependencyKind::Build)]);
    }

    /// Runs the real `cargo metadata` against a temporary workspace.
    #[test]
    fn load_reads_renames_kinds_targets_and_features() {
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
"#,
        );
        write("src/lib.rs", "");
        for name in ["realpkg", "extra", "winonly", "helper"] {
            write(
                &format!("{name}/Cargo.toml"),
                &format!("[package]\nname = \"{name}\"\nversion = \"0.1.0\"\nedition = \"2021\"\n"),
            );
            write(&format!("{name}/src/lib.rs"), "");
        }
        let declarations = load(&tmp.path().join("Cargo.toml"), "consumer", None).unwrap();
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
    }

    #[test]
    fn load_reports_a_cargo_metadata_failure() {
        let tmp = tempfile::tempdir().unwrap();
        let manifest = tmp.path().join("Cargo.toml");
        std::fs::write(&manifest, "this is not toml [").unwrap();
        match load(&manifest, "consumer", None) {
            Err(Error::Session(Outcome::DylibBuildFailed { invocation, .. })) => {
                assert!(invocation.contains("cargo metadata"), "{invocation}")
            }
            other => panic!("expected DylibBuildFailed, got {other:?}"),
        }
    }
}
