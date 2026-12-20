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
//!
//! A listed package from another source than a declaration names can
//! only be that declaration's through a `[patch]` table, which the
//! lockfile does not record; [`Patches`] reads the ones Cargo applied
//! from the build's workspace root manifest.

use std::path::{Path, PathBuf};

use serde::Deserialize;

/// A registry or git source, by the parts Cargo tells sources apart by:
/// its kind, its URL in the canonical form Cargo compares (see
/// [`canonical_url`]), and for git the reference — the branch, tag, or
/// revision a declaration names — never the commit a lockfile pins.
///
/// Cargo spells one source three ways: `cargo metadata` writes a git
/// reference's value as written in `Cargo.toml` (`?branch=feature/x`),
/// package ids and version 4 lockfiles percent-encode it
/// (`?branch=feature%2Fx`), and earlier lockfiles write it as written.
/// [`SourceKey::parse`] reads each spelling with its own rule
/// ([`Spelling`]), so all three compare equal.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SourceKey {
    /// `registry`, `sparse`, `git`, or `path`, as the spelling's prefix
    /// names it.
    kind: String,
    /// The URL, canonical.
    url: String,
    /// The query a git source names its reference with
    /// (`branch=feature/x`), its value decoded; `None` for a git
    /// dependency on the default branch, and for registries.
    reference: Option<String>,
}

/// How a spelling of a source writes a git reference's value.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Spelling {
    /// As written in `Cargo.toml`: `cargo metadata`, `[patch]` tables, and
    /// lockfiles before version 4.
    Plain,
    /// Percent-encoded as in a URL query: package ids, and lockfiles of
    /// version 4 and later.
    Encoded,
}

/// crates.io's index, the source a `[patch.crates-io]` table patches.
const CRATES_IO_INDEX: &str = "https://github.com/rust-lang/crates.io-index";

impl SourceKey {
    /// The source `spelling` names (`<kind>+<url>[?<reference>][#<fragment>]`).
    /// The fragment — the commit a lockfile pins, a package id's name and
    /// version — is not part of the source. `None` when the spelling names
    /// no kind.
    pub(crate) fn parse(spelling: &str, form: Spelling) -> Option<Self> {
        let spelling = spelling
            .split_once('#')
            .map_or(spelling, |(source, _)| source);
        let (kind, rest) = spelling.split_once('+')?;
        if kind.is_empty() || rest.is_empty() {
            return None;
        }
        let (url, query) = match rest.split_once('?') {
            Some((url, query)) => (url, Some(query)),
            None => (rest, None),
        };
        let reference = query.map(|query| match (form, query.split_once('=')) {
            (Spelling::Encoded, Some((key, value))) => format!("{key}={}", decode_query(value)),
            _ => query.to_string(),
        });
        Some(Self {
            kind: kind.to_string(),
            url: canonical_url(url),
            reference,
        })
    }

    /// crates.io.
    fn crates_io() -> Self {
        Self {
            kind: "registry".to_string(),
            url: canonical_url(CRATES_IO_INDEX),
            reference: None,
        }
    }
}

/// A query value as a URL query encodes it (`application/x-www-form-urlencoded`,
/// which Cargo writes git references with): `+` is a space, `%XX` a byte.
/// A `%` that starts no escape stays as it is, and bytes that are not
/// UTF-8 are replaced, as Cargo reads them.
fn decode_query(value: &str) -> String {
    let bytes = value.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut at = 0;
    while at < bytes.len() {
        match bytes[at] {
            b'+' => decoded.push(b' '),
            b'%' if bytes.get(at + 1).is_some_and(u8::is_ascii_hexdigit)
                && bytes.get(at + 2).is_some_and(u8::is_ascii_hexdigit) =>
            {
                let hex = |byte: u8| match byte {
                    b'0'..=b'9' => byte - b'0',
                    b'a'..=b'f' => byte - b'a' + 10,
                    _ => byte - b'A' + 10,
                };
                decoded.push(hex(bytes[at + 1]) * 16 + hex(bytes[at + 2]));
                at += 2;
            }
            byte => decoded.push(byte),
        }
        at += 1;
    }
    String::from_utf8_lossy(&decoded).into_owned()
}

/// `url` in the form Cargo compares source URLs in: scheme and host
/// lowercased (as URL parsing makes them), one trailing `/` and then a
/// trailing `.git` removed (a repository is reachable with or without
/// either), and a `github.com` URL taken as `https` with its path
/// lowercased, as GitHub serves it.
fn canonical_url(url: &str) -> String {
    let Some((scheme, rest)) = url.split_once("://") else {
        return url.to_string();
    };
    let (authority, path) = rest.find('/').map_or((rest, ""), |at| rest.split_at(at));
    let (userinfo, host_port) = match authority.rsplit_once('@') {
        Some((userinfo, host_port)) => (Some(userinfo), host_port),
        None => (None, authority),
    };
    let host_port = host_port.to_ascii_lowercase();
    let host = host_port.split(':').next().unwrap_or_default();
    let (scheme, mut path) = if host == "github.com" {
        ("https".to_string(), path.to_lowercase())
    } else {
        (scheme.to_ascii_lowercase(), path.to_string())
    };
    if path.ends_with('/') {
        path.pop();
    }
    if let Some(stripped) = path.strip_suffix(".git") {
        path.truncate(stripped.len());
    }
    match userinfo {
        Some(userinfo) => format!("{scheme}://{userinfo}@{host_port}{path}"),
        None => format!("{scheme}://{host_port}{path}"),
    }
}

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
    /// The source, read with the lockfile's spelling; `None` for a path
    /// package, or a source lihaaf cannot read (which then matches no
    /// unit and no declaration).
    key: Option<SourceKey>,
}

impl LockedPackage {
    /// A package as a lockfile spelled `form` lists it.
    fn new(name: &str, version: &str, source: Option<&str>, form: Spelling) -> Self {
        Self {
            name: name.to_string(),
            version: version.to_string(),
            source: source.map(str::to_string),
            key: source.and_then(|source| SourceKey::parse(source, form)),
        }
    }

    /// Whether a unit Cargo reported with this package id source (see
    /// `crate::dylib::parse_package_id`) is this package's source: the
    /// same source (see [`SourceKey`]) — or, for a path package, a
    /// `path+` source. The lockfile writes no path for a path package, so
    /// which directory is the caller's to check; Cargo writes one path
    /// package of a name and version per lockfile.
    pub(crate) fn has_source(&self, unit_source: &str) -> bool {
        match &self.source {
            None => unit_source.starts_with("path+"),
            Some(_) => self.key.as_ref().is_some_and(|key| {
                SourceKey::parse(unit_source, Spelling::Encoded).as_ref() == Some(key)
            }),
        }
    }

    /// Whether `source` (a declaration's, see [`SourceKey`]) is this
    /// package's source.
    pub(crate) fn is_from(&self, source: &SourceKey) -> bool {
        self.key.as_ref() == Some(source)
    }

    /// Whether this is a path package (the lockfile writes it no source).
    pub(crate) fn is_path(&self) -> bool {
        self.source.is_none()
    }
}

/// Where a `[patch]` table redirects a dependency to (see
/// [`Patches::redirect`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Redirect {
    /// A `[patch]` entry names the listed package's registry or git
    /// source.
    Source,
    /// `[patch]` entries name path packages in these directories
    /// (canonical): the listed path package is the one built from one of
    /// them.
    Path(Vec<PathBuf>),
}

/// What one `[patch]` entry builds instead.
#[derive(Debug, Clone, PartialEq, Eq)]
enum PatchTarget {
    /// The package in this directory (canonical).
    Path(PathBuf),
    /// The package from this registry or git source.
    Source(SourceKey),
    /// A source lihaaf cannot name: an alternate registry by name, which
    /// only Cargo configuration maps to a URL.
    Unknown,
}

/// One `[patch.<source>]` entry.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Patch {
    /// The canonical URL of the source it patches (crates.io's index for
    /// `crates-io`); `None` for a key that names an alternate registry,
    /// whose URL only Cargo configuration holds.
    patched: Option<String>,
    /// Whether the key names a sparse registry (`sparse+https://...`),
    /// whose sources Cargo keeps apart from a git or plain registry
    /// source at the same URL.
    sparse: bool,
    /// The package it patches: the entry's `package`, or its key.
    package: String,
    /// What it builds instead.
    target: PatchTarget,
}

/// The `[patch]` tables of a suite build's workspace root manifest — the
/// only manifest Cargo reads `[patch]` from — which say where Cargo may
/// have redirected a registry or git dependency.
///
/// lihaaf follows a redirect only through these. A `[patch]` in Cargo
/// configuration (`.cargo/config.toml`, `--config`), or one keyed by an
/// alternate registry's name (which only Cargo configuration maps to a
/// URL), is not followed: a dependency it redirected matches no
/// declaration, and the entry that names it is reported rather than
/// resolved by a guess.
#[derive(Debug, Clone)]
pub(crate) struct Patches {
    /// The manifest the tables were read from.
    manifest: PathBuf,
    /// Its `[patch]` entries, or why they could not be read.
    entries: Result<Vec<Patch>, String>,
}

impl Patches {
    /// The `[patch]` tables of `root_manifest`, the build's workspace root
    /// manifest; relative `path` entries are read against its directory.
    pub(crate) fn read(root_manifest: &Path) -> Self {
        let entries = std::fs::read_to_string(root_manifest)
            .map_err(|e| format!("it cannot be read ({e})"))
            .and_then(|text| {
                toml::from_str::<toml::Table>(&text)
                    .map_err(|e| format!("it is not a manifest lihaaf can read ({e})"))
            })
            .map(|table| parse_patches(&table, root_manifest.parent().unwrap_or(Path::new(""))));
        Self {
            manifest: root_manifest.to_path_buf(),
            entries,
        }
    }

    /// The `[patch]` tables of `text`, as if read from `root_manifest`, for
    /// tests.
    #[cfg(test)]
    pub(crate) fn from_text(root_manifest: &Path, text: &str) -> Self {
        let table: toml::Table = toml::from_str(text).expect("a manifest");
        Self {
            manifest: root_manifest.to_path_buf(),
            entries: Ok(parse_patches(
                &table,
                root_manifest.parent().unwrap_or(Path::new("")),
            )),
        }
    }

    /// No `[patch]` tables, for tests.
    #[cfg(test)]
    pub(crate) fn none() -> Self {
        Self {
            manifest: PathBuf::from("/w/Cargo.toml"),
            entries: Ok(Vec::new()),
        }
    }

    /// The manifest the tables were read from.
    pub(crate) fn manifest(&self) -> &Path {
        &self.manifest
    }

    /// Why the tables could not be read, when they could not.
    pub(crate) fn problem(&self) -> Option<&str> {
        self.entries.as_ref().err().map(String::as_str)
    }

    /// How the tables let a dependency on `package` from `source` have
    /// resolved to `listed`, a package of another source: through an
    /// entry that patches `source` — the same URL Cargo compares a
    /// dependency's source with, whichever branch, tag, or revision the
    /// dependency names — and builds `listed`'s source, or a path package
    /// for a path `listed`. `None` when no entry does (including when
    /// the tables could not be read).
    pub(crate) fn redirect(
        &self,
        source: &SourceKey,
        package: &str,
        listed: &LockedPackage,
    ) -> Option<Redirect> {
        let entries = self.entries.as_ref().ok()?;
        let applying = entries.iter().filter(|patch| {
            patch.package == package
                && patch.patched.as_deref() == Some(source.url.as_str())
                && patch.sparse == (source.kind == "sparse")
        });
        let mut dirs: Vec<PathBuf> = Vec::new();
        for patch in applying {
            match &patch.target {
                PatchTarget::Source(target) if listed.is_from(target) => {
                    return Some(Redirect::Source);
                }
                PatchTarget::Path(dir) if listed.is_path() && !dirs.contains(dir) => {
                    dirs.push(dir.clone());
                }
                _ => {}
            }
        }
        (!dirs.is_empty()).then_some(Redirect::Path(dirs))
    }
}

/// The entries of the `[patch]` tables of a manifest whose directory is
/// `base`. Entries Cargo would reject (a table that is not one, a
/// dependency that is neither a string nor a table) are left out: Cargo
/// built with the manifest, so it has none.
fn parse_patches(manifest: &toml::Table, base: &Path) -> Vec<Patch> {
    let Some(tables) = manifest.get("patch").and_then(toml::Value::as_table) else {
        return Vec::new();
    };
    let mut patches = Vec::new();
    for (key, entries) in tables {
        let sparse = key.starts_with("sparse+");
        let patched = if key == "crates-io" {
            Some(canonical_url(CRATES_IO_INDEX))
        } else if key.contains("://") {
            Some(canonical_url(key.strip_prefix("sparse+").unwrap_or(key)))
        } else {
            None
        };
        let Some(entries) = entries.as_table() else {
            continue;
        };
        for (name, spec) in entries {
            let (package, target) = match spec {
                // `leaf = "1.0"`: a version from crates.io.
                toml::Value::String(_) => {
                    (name.as_str(), PatchTarget::Source(SourceKey::crates_io()))
                }
                toml::Value::Table(spec) => (
                    spec.get("package")
                        .and_then(toml::Value::as_str)
                        .unwrap_or(name),
                    patch_target(spec, base),
                ),
                _ => continue,
            };
            patches.push(Patch {
                patched: patched.clone(),
                sparse,
                package: package.to_string(),
                target,
            });
        }
    }
    patches
}

/// What a `[patch]` dependency table builds: a `path` (read against
/// `base`), a `git` repository at its `branch`, `tag`, or `rev`, a
/// version from crates.io, or — from an alternate registry named by
/// `registry` — a source lihaaf cannot name.
fn patch_target(spec: &toml::Table, base: &Path) -> PatchTarget {
    let text = |key: &str| spec.get(key).and_then(toml::Value::as_str);
    if let Some(path) = text("path") {
        return PatchTarget::Path(crate::declarations::canonical(&base.join(path)));
    }
    if let Some(git) = text("git") {
        let reference = ["branch", "tag", "rev"]
            .into_iter()
            .find_map(|key| text(key).map(|value| format!("?{key}={value}")))
            .unwrap_or_default();
        return SourceKey::parse(&format!("git+{git}{reference}"), Spelling::Plain)
            .map_or(PatchTarget::Unknown, PatchTarget::Source);
    }
    if spec.contains_key("registry") || spec.contains_key("registry-index") {
        return PatchTarget::Unknown;
    }
    PatchTarget::Source(SourceKey::crates_io())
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

/// A suite build's lockfile, with the `[patch]` tables of the build's
/// workspace root manifest: where they are and what they hold, or why
/// they could not be read. Reading them never fails the session by
/// itself; a declaration that needs them then says why it cannot be
/// resolved.
#[derive(Debug, Clone)]
pub(crate) struct BuildLock {
    /// The lockfile's path.
    path: PathBuf,
    /// Its spelling of git references, from its `version` (4 and later
    /// percent-encode them), and its packages — or why they could not be
    /// read.
    packages: Result<(Spelling, Vec<RawPackage>), String>,
    /// The `[patch]` tables Cargo applied to the build.
    patches: Patches,
}

/// The lockfile's top level, the parts lihaaf reads.
#[derive(Debug, Deserialize)]
struct RawLock {
    /// The lockfile format; absent before version 3.
    #[serde(default)]
    version: Option<u32>,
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
    /// `name`, `name version`, or `name version (source)`, the source
    /// without the commit a git source's own `source` pins.
    #[serde(default)]
    dependencies: Vec<String>,
    /// The package that replaces this one (a `[replace]` table), in the
    /// same form as a dependency.
    #[serde(default)]
    replace: Option<String>,
}

impl BuildLock {
    /// Read the lockfile at `path` (a regular file, a symbolic link to one
    /// followed: the lockfile is the adopter's, or one Cargo wrote) and
    /// the `[patch]` tables of `root_manifest`, the workspace root
    /// manifest of the build that wrote it.
    pub(crate) fn read(path: PathBuf, root_manifest: &Path) -> Self {
        let packages = std::fs::read_to_string(&path)
            .map_err(|e| format!("it cannot be read ({e})"))
            .and_then(|text| parse(&text));
        Self {
            path,
            packages,
            patches: Patches::read(root_manifest),
        }
    }

    /// A lockfile with `text` at `path`, built without `[patch]` tables,
    /// for tests.
    #[cfg(test)]
    pub(crate) fn from_text(path: &Path, text: &str) -> Self {
        Self {
            path: path.to_path_buf(),
            packages: parse(text),
            patches: Patches::none(),
        }
    }

    /// This lockfile, its build having applied `patches`, for tests.
    #[cfg(test)]
    pub(crate) fn with_patches(mut self, patches: Patches) -> Self {
        self.patches = patches;
        self
    }

    /// The lockfile's path.
    pub(crate) fn path(&self) -> &Path {
        &self.path
    }

    /// The `[patch]` tables Cargo applied to the build.
    pub(crate) fn patches(&self) -> &Patches {
        &self.patches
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
        let (form, packages) = match &self.packages {
            Ok((form, packages)) => (*form, packages.as_slice()),
            Err(why) => return Err(format!("{} {why}", self.path.display())),
        };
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
                let listed = self.find(packages, form, dependency)?;
                let resolved = self.resolve(packages, form, dependency, 0)?;
                Ok(LockedDependency {
                    listed: locked(listed, form),
                    resolved,
                })
            })
            .collect()
    }

    /// The one package `dependency` (a lockfile dependency string) names.
    /// Its source, when it has one, is compared as a source (see
    /// [`SourceKey`]): Cargo writes a dependency's source without the
    /// commit the package's own `source` pins.
    fn find<'p>(
        &self,
        packages: &'p [RawPackage],
        form: Spelling,
        dependency: &str,
    ) -> Result<&'p RawPackage, String> {
        let malformed = || {
            format!(
                "{} has a dependency `{dependency}` that names no single package",
                self.path.display()
            )
        };
        let (name, version, source) = split_dependency(dependency).ok_or_else(malformed)?;
        let source = match source {
            Some(source) => Some(SourceKey::parse(source, form).ok_or_else(malformed)?),
            None => None,
        };
        let mut matching: Vec<&RawPackage> = packages
            .iter()
            .filter(|p| {
                p.name == name
                    && version.is_none_or(|v| p.version == v)
                    && source.as_ref().is_none_or(|source| {
                        p.source
                            .as_deref()
                            .and_then(|own| SourceKey::parse(own, form))
                            .as_ref()
                            == Some(source)
                    })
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
        form: Spelling,
        dependency: &str,
        depth: usize,
    ) -> Result<LockedPackage, String> {
        let package = self.find(packages, form, dependency)?;
        match &package.replace {
            Some(replacement) if depth < 4 => self.resolve(packages, form, replacement, depth + 1),
            Some(_) => Err(format!(
                "{} has a dependency `{dependency}` whose replacements do not end",
                self.path.display()
            )),
            None => Ok(locked(package, form)),
        }
    }
}

/// `package` as a [`LockedPackage`] of a lockfile spelled `form`.
fn locked(package: &RawPackage, form: Spelling) -> LockedPackage {
    LockedPackage::new(
        &package.name,
        &package.version,
        package.source.as_deref(),
        form,
    )
}

/// The spelling and packages of a lockfile's text.
fn parse(text: &str) -> Result<(Spelling, Vec<RawPackage>), String> {
    toml::from_str::<RawLock>(text)
        .map(|lock| {
            let form = if lock.version.is_some_and(|version| version >= 4) {
                Spelling::Encoded
            } else {
                Spelling::Plain
            };
            (form, lock.package)
        })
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
        LockedPackage::new(name, version, source, Spelling::Encoded)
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
        let missing = BuildLock::read(
            PathBuf::from("/no/such/Cargo.lock"),
            Path::new("/no/such/Cargo.toml"),
        );
        let err = missing.dependencies_of("consumer", "0.1.0").unwrap_err();
        assert!(
            err.starts_with("/no/such/Cargo.lock it cannot be read"),
            "{err}"
        );
    }

    /// A `[replace]`d package resolves to its replacement. Cargo writes the
    /// replacement, as every dependency, without the commit the
    /// replacement's own `source` pins — the shape this test used to
    /// write with the commit, which a real lockfile never has.
    #[test]
    fn a_replaced_package_resolves_to_its_replacement() {
        let text = format!(
            "version = 4\n\n[[package]]\nname = \"consumer\"\nversion = \"0.1.0\"\n\
             dependencies = [\"leaf 0.1.0 ({CRATES_IO})\"]\n\n\
             [[package]]\nname = \"leaf\"\nversion = \"0.1.0\"\nsource = \"{CRATES_IO}\"\n\
             replace = \"leaf 0.1.0 (git+https://example.com/leaf)\"\n\n\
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

    /// Two git builds of one name and version, as Cargo writes them: each
    /// dependency names its source without the pinned commit, and its
    /// reference percent-encoded in a version 4 lockfile.
    #[test]
    fn git_dependencies_sharing_a_version_resolve_by_their_sources() {
        let fork = "git+file:///g/fork";
        let branch = "git+file:///g/fork.git/?branch=feature%2Fx";
        let text = format!(
            "version = 4\n\n[[package]]\nname = \"consumer\"\nversion = \"0.1.0\"\n\
             dependencies = [\"leaf 1.7.0 ({branch})\", \"leaf 1.7.0 ({fork})\"]\n\n\
             [[package]]\nname = \"leaf\"\nversion = \"1.7.0\"\nsource = \"{branch}#3812da9a\"\n\n\
             [[package]]\nname = \"leaf\"\nversion = \"1.7.0\"\nsource = \"{fork}#8c960829\"\n"
        );
        let lock = BuildLock::from_text(Path::new("/w/Cargo.lock"), &text);
        let deps = resolved(lock.dependencies_of("consumer", "0.1.0").unwrap());
        assert_eq!(
            deps.iter()
                .map(|d| d.source.as_deref().unwrap_or_default())
                .collect::<Vec<_>>(),
            [format!("{branch}#3812da9a"), format!("{fork}#8c960829")]
        );
        // Package ids encode the reference, and so does this lockfile;
        // `cargo metadata` writes it as written.
        assert!(deps[0].has_source(branch));
        assert!(!deps[0].has_source(fork));
        let declared =
            SourceKey::parse("git+file:///g/fork.git/?branch=feature/x", Spelling::Plain).unwrap();
        assert!(deps[0].is_from(&declared) && !deps[1].is_from(&declared));
        let default_branch = SourceKey::parse(fork, Spelling::Plain).unwrap();
        assert!(deps[1].is_from(&default_branch) && !deps[0].is_from(&default_branch));
    }

    /// A lockfile before version 4 writes a git reference as written, while
    /// package ids encode it: both name the same source.
    #[test]
    fn a_reference_written_plain_in_an_older_lockfile_is_the_encoded_one() {
        let text = "version = 3\n\n[[package]]\nname = \"consumer\"\nversion = \"0.1.0\"\n\
                    dependencies = [\"leaf\"]\n\n\
                    [[package]]\nname = \"leaf\"\nversion = \"1.7.0\"\n\
                    source = \"git+file:///g/fork?branch=feature/x+y#3812da9a\"\n";
        let lock = BuildLock::from_text(Path::new("/w/Cargo.lock"), text);
        let deps = resolved(lock.dependencies_of("consumer", "0.1.0").unwrap());
        assert!(deps[0].has_source("git+file:///g/fork?branch=feature%2Fx%2By"));
        assert!(!deps[0].has_source("git+file:///g/fork?branch=feature%2Fx+y"));
        assert!(deps[0].is_from(
            &SourceKey::parse("git+file:///g/fork?branch=feature/x+y", Spelling::Plain).unwrap()
        ));
    }

    /// Sources compare as Cargo compares them: the commit, a trailing `/`
    /// and `.git`, and the case of a GitHub path or of a host do not tell
    /// two apart; the reference, the kind, and any other path do.
    #[test]
    fn sources_compare_as_cargo_identifies_them() {
        let key = |spelling: &str| SourceKey::parse(spelling, Spelling::Plain).unwrap();
        assert_eq!(
            key("git+https://example.com/a/leaf.git/#0123"),
            key("git+https://Example.COM/a/leaf")
        );
        assert_eq!(
            key("git+ssh://git@github.com/Owner/Leaf.git"),
            key("git+https://git@github.com/owner/leaf")
        );
        assert_ne!(
            key("git+https://example.com/Leaf"),
            key("git+https://example.com/leaf")
        );
        assert_ne!(
            key("git+https://example.com/leaf?branch=main"),
            key("git+https://example.com/leaf")
        );
        assert_ne!(
            key("git+https://example.com/leaf"),
            key("registry+https://example.com/leaf")
        );
        assert_eq!(key(CRATES_IO), SourceKey::crates_io());
        assert_eq!(SourceKey::parse("no-kind", Spelling::Plain), None);
        assert_eq!(decode_query("a%2Fb+c%zz%4"), "a/b c%zz%4");
        assert_eq!(decode_query("%C3%BC"), "\u{fc}");
    }

    const ROOT: &str = "/w/Cargo.toml";

    /// What `[patch]` tables let a crates.io or git dependency of `leaf`
    /// have resolved to: the source or directory an entry for its source
    /// and package names — a git key patching every reference of the
    /// repository — and nothing else.
    #[test]
    fn patches_redirect_a_source_only_where_an_entry_says() {
        let patches = Patches::from_text(
            Path::new(ROOT),
            "[patch.crates-io]\n\
             leaf = { path = \"patched\" }\n\
             other = { git = \"https://example.com/other\", branch = \"feature/x\" }\n\
             renamed = { package = \"twin\", path = \"/t/twin\" }\n\
             [patch.\"https://github.com/Owner/Leaf.git\"]\n\
             leaf = \"1.2\"\n\
             [patch.my-registry]\n\
             leaf = { path = \"elsewhere\" }\n",
        );
        let crates_io = SourceKey::crates_io();
        let path_leaf = locked("leaf", "1.1.5", None);
        assert_eq!(
            patches.redirect(&crates_io, "leaf", &path_leaf),
            Some(Redirect::Path(vec![PathBuf::from("/w/patched")]))
        );
        assert_eq!(
            patches.redirect(&crates_io, "twin", &locked("twin", "1.0.0", None)),
            Some(Redirect::Path(vec![PathBuf::from("/t/twin")])),
            "an entry's `package` is the package it patches"
        );
        let other = locked(
            "other",
            "1.0.0",
            Some("git+https://example.com/other?branch=feature%2Fx#0123"),
        );
        assert_eq!(
            patches.redirect(&crates_io, "other", &other),
            Some(Redirect::Source)
        );
        assert_eq!(
            patches.redirect(
                &crates_io,
                "other",
                &locked("other", "1.0.0", Some("git+https://example.com/other#0123"))
            ),
            None,
            "another reference of the patch's repository is another source"
        );
        // The git key patches any reference of that repository, to a
        // crates.io version here; the alternate registry's name maps to no
        // URL lihaaf knows.
        let github = SourceKey::parse(
            "git+https://github.com/owner/leaf?branch=main",
            Spelling::Plain,
        )
        .unwrap();
        assert_eq!(
            patches.redirect(&github, "leaf", &locked("leaf", "1.2.0", Some(CRATES_IO))),
            Some(Redirect::Source)
        );
        assert_eq!(patches.redirect(&github, "leaf", &path_leaf), None);
        assert_eq!(patches.redirect(&crates_io, "mid", &path_leaf), None);
        assert_eq!(
            patches.redirect(
                &SourceKey::parse("registry+https://example.com/index", Spelling::Plain).unwrap(),
                "leaf",
                &path_leaf
            ),
            None
        );
        assert_eq!(
            Patches::none().redirect(&crates_io, "leaf", &path_leaf),
            None
        );
        assert_eq!(patches.problem(), None);
        let unreadable = Patches::read(Path::new("/no/such/Cargo.toml"));
        assert!(
            unreadable
                .problem()
                .is_some_and(|why| why.starts_with("it cannot be read")),
            "{:?}",
            unreadable.problem()
        );
        assert_eq!(unreadable.redirect(&crates_io, "leaf", &path_leaf), None);
    }

    /// A sparse registry's key patches only that sparse registry.
    #[test]
    fn a_sparse_registry_key_patches_only_its_sparse_source() {
        let patches = Patches::from_text(
            Path::new(ROOT),
            "[patch.\"sparse+https://index.example.com/\"]\nleaf = { path = \"/p/leaf\" }\n",
        );
        let path_leaf = locked("leaf", "1.0.0", None);
        let sparse =
            SourceKey::parse("sparse+https://index.example.com/", Spelling::Plain).unwrap();
        let plain =
            SourceKey::parse("registry+https://index.example.com", Spelling::Plain).unwrap();
        assert!(patches.redirect(&sparse, "leaf", &path_leaf).is_some());
        assert_eq!(patches.redirect(&plain, "leaf", &path_leaf), None);
    }
}
