//! Which package each dependency of a package resolved to, read from the
//! `Cargo.lock` a suite build wrote.
//!
//! A declaration such as `leaf = "1"` names a package, a source, and a
//! version requirement, but not the exact package Cargo resolved it to: a
//! `[patch]` or `[replace]` table can redirect it to another source, and a
//! graph can hold other builds of the same crate (another version from the
//! same registry, a fork from git, a path package of the same name). The
//! lockfile records each package's resolved dependencies, by name and,
//! when the name alone is ambiguous, version and source — written by the
//! very build lihaaf just ran (Cargo writes it whenever resolution changes
//! it), and readable without any dependency's sources, so offline too.
//!
//! The lockfile is resolved with every feature of every workspace member
//! and for every platform, so it also lists dependencies the suite build
//! does not compile (an optional dependency left off, one declared for
//! another platform). It tells which package a declaration names; the
//! build graph tells whether Cargo built it.

use std::path::{Path, PathBuf};

use serde::Deserialize;

/// One package of the lockfile: its name, version, and source. A path
/// package has no source.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct LockedPackage {
    /// The package name.
    pub(crate) name: String,
    /// Its version.
    pub(crate) version: String,
    /// Its source as the lockfile writes it (`registry+https://...`,
    /// `git+https://...?branch=main#<commit>`); `None` for a path package.
    pub(crate) source: Option<String>,
}

impl LockedPackage {
    /// Whether a unit Cargo reported with this package id source (see
    /// `crate::dylib::parse_package_id`) is this package's source: the
    /// same source, compared without the git revision the lockfile
    /// appends (`#<commit>`), which package ids leave out — within one
    /// build, a git source's URL and reference name one revision — or,
    /// for a path package, a `path+` source. The lockfile writes no path
    /// for a path package, so which directory is the caller's to check;
    /// Cargo writes one path package of a name and version per lockfile.
    pub(crate) fn has_source(&self, unit_source: &str) -> bool {
        match &self.source {
            None => unit_source.starts_with("path+"),
            Some(source) => {
                let source = source.split_once('#').map_or(source.as_str(), |(s, _)| s);
                source == unit_source
            }
        }
    }

    /// Whether this is a path package (the lockfile writes it no source).
    pub(crate) fn is_path(&self) -> bool {
        self.source.is_none()
    }
}

/// One dependency of a package as its lockfile entry lists it, and the
/// package it resolves to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct LockedDependency {
    /// The package the entry lists: what a declaration resolved to, a
    /// `[patch]` already applied.
    pub(crate) listed: LockedPackage,
    /// The package that is built for it: the listed one, or the package
    /// a `[replace]` table substitutes for it.
    pub(crate) resolved: LockedPackage,
}

/// A suite build's lockfile: where it is and what it holds, or why it
/// could not be read. Reading it never fails the session by itself; a
/// declaration that needs it then says why it cannot be resolved.
#[derive(Debug, Clone)]
pub(crate) struct BuildLock {
    /// The lockfile's path.
    path: PathBuf,
    /// Its packages, or why they could not be read.
    packages: Result<Vec<RawPackage>, String>,
}

/// The lockfile's top level, the parts lihaaf reads.
#[derive(Debug, Deserialize)]
struct RawLock {
    #[serde(default)]
    package: Vec<RawPackage>,
}

/// One `[[package]]` entry.
#[derive(Debug, Clone, Deserialize)]
struct RawPackage {
    name: String,
    version: String,
    #[serde(default)]
    source: Option<String>,
    /// `name`, `name version`, or `name version (source)`.
    #[serde(default)]
    dependencies: Vec<String>,
    /// The package that replaces this one (a `[replace]` table), in the
    /// same form as a dependency.
    #[serde(default)]
    replace: Option<String>,
}

impl BuildLock {
    /// Read the lockfile at `path` (a regular file, a symbolic link to one
    /// followed: the lockfile is the adopter's, or one Cargo wrote).
    pub(crate) fn read(path: PathBuf) -> Self {
        let packages = std::fs::read_to_string(&path)
            .map_err(|e| format!("it cannot be read ({e})"))
            .and_then(|text| parse(&text));
        Self { path, packages }
    }

    /// A lockfile with `text` at `path`, for tests.
    #[cfg(test)]
    pub(crate) fn from_text(path: &Path, text: &str) -> Self {
        Self {
            path: path.to_path_buf(),
            packages: parse(text),
        }
    }

    /// The lockfile's path.
    pub(crate) fn path(&self) -> &Path {
        &self.path
    }

    /// The dependencies of the path package `name@version` as its entry
    /// lists them, each with the package it resolves to (following a
    /// `replace`).
    ///
    /// # Errors
    ///
    /// Why that cannot be told: the lockfile could not be read, lists no
    /// such package (or several), or a dependency of it names no single
    /// package.
    pub(crate) fn dependencies_of(
        &self,
        name: &str,
        version: &str,
    ) -> Result<Vec<LockedDependency>, String> {
        let packages = self
            .packages
            .as_ref()
            .map_err(|why| format!("{} {why}", self.path.display()))?;
        let owners: Vec<&RawPackage> = packages
            .iter()
            .filter(|p| p.name == name && p.version == version && p.source.is_none())
            .collect();
        let owner = match owners.as_slice() {
            [owner] => *owner,
            [] => {
                return Err(format!(
                    "{} lists no path package `{name}` {version}",
                    self.path.display()
                ));
            }
            _ => {
                return Err(format!(
                    "{} lists several path packages `{name}` {version}",
                    self.path.display()
                ));
            }
        };
        owner
            .dependencies
            .iter()
            .map(|dependency| {
                let listed = self.find(packages, dependency)?;
                let resolved = self.resolve(packages, dependency, 0)?;
                Ok(LockedDependency {
                    listed: locked(listed),
                    resolved,
                })
            })
            .collect()
    }

    /// The one package `dependency` (a lockfile dependency string) names.
    fn find<'p>(
        &self,
        packages: &'p [RawPackage],
        dependency: &str,
    ) -> Result<&'p RawPackage, String> {
        let malformed = || {
            format!(
                "{} has a dependency `{dependency}` that names no single package",
                self.path.display()
            )
        };
        let (name, version, source) = split_dependency(dependency).ok_or_else(malformed)?;
        let mut matching: Vec<&RawPackage> = packages
            .iter()
            .filter(|p| {
                p.name == name
                    && version.is_none_or(|v| p.version == v)
                    && source.is_none_or(|s| p.source.as_deref() == Some(s))
            })
            .collect();
        // Cargo writes a source only when name and version are shared, and
        // a path package has none to write: among packages sharing both, a
        // dependency without a source is the path package.
        if matching.len() > 1 && version.is_some() && source.is_none() {
            matching.retain(|p| p.source.is_none());
        }
        match matching.as_slice() {
            [package] => Ok(package),
            _ => Err(malformed()),
        }
    }

    /// The one package `dependency` (a lockfile dependency string) is built
    /// as, following `replace` (at most a few steps: a cycle is malformed).
    fn resolve(
        &self,
        packages: &[RawPackage],
        dependency: &str,
        depth: usize,
    ) -> Result<LockedPackage, String> {
        let package = self.find(packages, dependency)?;
        match &package.replace {
            Some(replacement) if depth < 4 => self.resolve(packages, replacement, depth + 1),
            Some(_) => Err(format!(
                "{} has a dependency `{dependency}` whose replacements do not end",
                self.path.display()
            )),
            None => Ok(locked(package)),
        }
    }
}

/// `package` as a [`LockedPackage`].
fn locked(package: &RawPackage) -> LockedPackage {
    LockedPackage {
        name: package.name.clone(),
        version: package.version.clone(),
        source: package.source.clone(),
    }
}

/// The packages of a lockfile's text.
fn parse(text: &str) -> Result<Vec<RawPackage>, String> {
    toml::from_str::<RawLock>(text)
        .map(|lock| lock.package)
        .map_err(|e| format!("is not a lockfile lihaaf can read ({e})"))
}

/// `(name, version, source)` of a lockfile dependency string: `name`,
/// `name version`, or `name version (source)`.
fn split_dependency(dependency: &str) -> Option<(&str, Option<&str>, Option<&str>)> {
    let mut parts = dependency.splitn(3, ' ');
    let name = parts.next().filter(|name| !name.is_empty())?;
    let version = parts.next();
    let source = match parts.next() {
        Some(rest) => Some(rest.strip_prefix('(')?.strip_suffix(')')?),
        None => None,
    };
    Some((name, version, source))
}

#[cfg(test)]
mod tests {
    use super::*;

    const LOCK: &str = r#"version = 4

[[package]]
name = "consumer"
version = "0.1.0"
dependencies = [
 "extra",
 "leaf 1.1.5",
 "mid",
 "twin 0.1.0",
 "twin 0.2.0",
 "winonly",
]

[[package]]
name = "extra"
version = "0.1.0"

[[package]]
name = "leaf"
version = "0.9.0"
source = "registry+https://github.com/rust-lang/crates.io-index"

[[package]]
name = "leaf"
version = "1.1.5"

[[package]]
name = "mid"
version = "0.1.0"
dependencies = [
 "leaf 0.9.0",
]

[[package]]
name = "twin"
version = "0.1.0"

[[package]]
name = "twin"
version = "0.2.0"

[[package]]
name = "winonly"
version = "1.0.0"
source = "registry+https://github.com/rust-lang/crates.io-index"
"#;

    const CRATES_IO: &str = "registry+https://github.com/rust-lang/crates.io-index";

    fn locked(name: &str, version: &str, source: Option<&str>) -> LockedPackage {
        LockedPackage {
            name: name.into(),
            version: version.into(),
            source: source.map(str::to_string),
        }
    }

    /// The packages `dependencies` resolve to.
    fn resolved(dependencies: Vec<LockedDependency>) -> Vec<LockedPackage> {
        dependencies.into_iter().map(|d| d.resolved).collect()
    }

    /// The shape Cargo writes for a patched dependency beside an unpatched
    /// version of the same crate: the dylib's `leaf` is the patch (a path
    /// package), `mid`'s the registry version.
    #[test]
    fn dependencies_resolve_by_name_then_version_and_source() {
        let lock = BuildLock::from_text(Path::new("/w/Cargo.lock"), LOCK);
        let deps = resolved(lock.dependencies_of("consumer", "0.1.0").unwrap());
        assert_eq!(
            deps,
            [
                locked("extra", "0.1.0", None),
                locked("leaf", "1.1.5", None),
                locked("mid", "0.1.0", None),
                locked("twin", "0.1.0", None),
                locked("twin", "0.2.0", None),
                locked("winonly", "1.0.0", Some(CRATES_IO)),
            ]
        );
        assert_eq!(
            resolved(lock.dependencies_of("mid", "0.1.0").unwrap()),
            [locked("leaf", "0.9.0", Some(CRATES_IO))]
        );
        let err = lock.dependencies_of("consumer", "9.9.9").unwrap_err();
        assert!(
            err.contains("/w/Cargo.lock lists no path package `consumer` 9.9.9"),
            "{err}"
        );
    }

    /// A path package and a registry package of one name and version:
    /// Cargo writes the registry one with its source, the path one without.
    #[test]
    fn a_dependency_without_a_source_among_equal_versions_is_the_path_package() {
        let text = format!(
            "[[package]]\nname = \"consumer\"\nversion = \"0.1.0\"\n\
             dependencies = [\"leaf 1.0.0\", \"leaf 1.0.0 ({CRATES_IO})\"]\n\n\
             [[package]]\nname = \"leaf\"\nversion = \"1.0.0\"\n\n\
             [[package]]\nname = \"leaf\"\nversion = \"1.0.0\"\nsource = \"{CRATES_IO}\"\n"
        );
        let lock = BuildLock::from_text(Path::new("/w/Cargo.lock"), &text);
        assert_eq!(
            resolved(lock.dependencies_of("consumer", "0.1.0").unwrap()),
            [
                locked("leaf", "1.0.0", None),
                locked("leaf", "1.0.0", Some(CRATES_IO))
            ]
        );
    }

    #[test]
    fn a_dependency_naming_no_single_package_is_an_error() {
        let ambiguous = "[[package]]\nname = \"consumer\"\nversion = \"0.1.0\"\n\
                         dependencies = [\"leaf\"]\n\n\
                         [[package]]\nname = \"leaf\"\nversion = \"0.1.0\"\n\n\
                         [[package]]\nname = \"leaf\"\nversion = \"0.2.0\"\n";
        let lock = BuildLock::from_text(Path::new("/w/Cargo.lock"), ambiguous);
        let err = lock.dependencies_of("consumer", "0.1.0").unwrap_err();
        assert!(
            err.contains("dependency `leaf` that names no single package"),
            "{err}"
        );
        let unreadable = BuildLock::from_text(Path::new("/w/Cargo.lock"), "not [ toml");
        let err = unreadable.dependencies_of("consumer", "0.1.0").unwrap_err();
        assert!(
            err.starts_with("/w/Cargo.lock is not a lockfile lihaaf can read"),
            "{err}"
        );
        let missing = BuildLock::read(PathBuf::from("/no/such/Cargo.lock"));
        let err = missing.dependencies_of("consumer", "0.1.0").unwrap_err();
        assert!(
            err.starts_with("/no/such/Cargo.lock it cannot be read"),
            "{err}"
        );
    }

    /// A `[replace]`d package resolves to its replacement.
    #[test]
    fn a_replaced_package_resolves_to_its_replacement() {
        let text = format!(
            "[[package]]\nname = \"consumer\"\nversion = \"0.1.0\"\n\
             dependencies = [\"leaf 0.1.0 ({CRATES_IO})\"]\n\n\
             [[package]]\nname = \"leaf\"\nversion = \"0.1.0\"\nsource = \"{CRATES_IO}\"\n\
             replace = \"leaf 0.1.0 (git+https://example.com/leaf#0123456789abcdef)\"\n\n\
             [[package]]\nname = \"leaf\"\nversion = \"0.1.0\"\n\
             source = \"git+https://example.com/leaf#0123456789abcdef\"\n"
        );
        let lock = BuildLock::from_text(Path::new("/w/Cargo.lock"), &text);
        let listed = lock.dependencies_of("consumer", "0.1.0").unwrap();
        assert_eq!(
            listed[0].listed,
            locked("leaf", "0.1.0", Some(CRATES_IO)),
            "the entry lists the package the declaration resolved to"
        );
        let deps = resolved(listed);
        assert_eq!(
            deps,
            [locked(
                "leaf",
                "0.1.0",
                Some("git+https://example.com/leaf#0123456789abcdef")
            )]
        );
        assert!(!deps[0].is_path() && locked("leaf", "1.0.0", None).is_path());
        // A unit's source carries no git revision.
        assert!(deps[0].has_source("git+https://example.com/leaf"));
        assert!(!deps[0].has_source(CRATES_IO));
        assert!(locked("twin", "0.1.0", None).has_source("path+file:///w/two1"));
        assert!(!locked("twin", "0.1.0", None).has_source(CRATES_IO));
    }
}
