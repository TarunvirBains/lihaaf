//! `[package.metadata.lihaaf]` parsing + validation.
//!
//! This module is the single point where raw TOML becomes the typed [`Config`]
//! used by the rest of the harness. If you add a new TOP-LEVEL key (one that
//! lives directly in `[package.metadata.lihaaf]`, such as `dylib_crate`,
//! `extern_crates`, or `features`), also add it in `manifest.rs` so snapshot
//! behavior stays aligned. Per-suite keys (those in `Suite` / `RawSuite`,
//! such as `dev_deps`, `edition`, and `allow_lints`) are preserved verbatim
//! via the `raw_metadata` round-trip and do NOT require a `manifest.rs` change.
//!
//! ## Why only TOML
//!
//! Env-vars and auto-discovery fallbacks are avoided so configuration is explicit.
//! If `[package.metadata.lihaaf]` is missing, the harness fails early with a direct
//! message instead of inferring behavior from ambient layout.
//!
//! ## Suites
//!
//! A *suite* is a named bundle of (features, fixture_dirs, edition,
//! dev_deps, extern_crates, compile_fail_marker, fixture_timeout_secs,
//! per_fixture_memory_mb, allow_lints). The top-level `[package.metadata.lihaaf]`
//! table is always the implicit default suite; each
//! `[[package.metadata.lihaaf.suite]]` array entry contributes one
//! additional named suite. Each suite triggers an independent dylib
//! build with that suite's `features`, and each suite's fixtures are
//! compiled with that same feature set propagated to per-fixture rustc.
//!
//! Suite-level keys mostly inherit from the top-level table when omitted.
//! Exceptions are `name` (always required on a named suite), `fixture_dirs`
//! (required and disjoint across suites), `features` (replacement),
//! `build_targets` (replacement; omitted named suites get `[]`), and
//! `keep_foreign_span_bodies` (replacement; omitted named suites get
//! `false`, not the default suite's value).

use std::collections::BTreeSet;
use std::path::{Component, Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::error::{ConfigDiagnostic, Error, Outcome};
/// The validated `extra_substitutions` entry type of [`Suite`]. Defined
/// beside the normalizer that applies it; re-exported here so the type of
/// the public [`Suite::extra_substitutions`] field is nameable.
pub use crate::normalize::Substitution;

/// Default value for `fixture_dirs` when omitted. Callers with custom
/// layouts should override this key.
pub const DEFAULT_FIXTURE_DIRS: &[&str] =
    &["tests/lihaaf/compile_fail", "tests/lihaaf/compile_pass"];

/// Default value for `compile_fail_marker` when omitted.
pub const DEFAULT_COMPILE_FAIL_MARKER: &str = "compile_fail";

/// Default value for `edition` when omitted.
pub const DEFAULT_EDITION: &str = "2021";

/// Default value for `fixture_timeout_secs` when omitted.
pub const DEFAULT_FIXTURE_TIMEOUT_SECS: u32 = 90;

/// Default value for `per_fixture_memory_mb` when omitted. Chosen to give
/// heavy proc-macro fixtures headroom while still tripping the OOM guard
/// before the OS does.
pub const DEFAULT_PER_FIXTURE_MEMORY_MB: u32 = 1024;

/// Allowed editions.
pub const ALLOWED_EDITIONS: &[&str] = &["2015", "2018", "2021", "2024"];

/// Reserved name for the implicit suite that comes from the top-level
/// `[package.metadata.lihaaf]` table. A named suite that tries to claim
/// this name is rejected at validation time so CLI selection
/// (`--suite default`) is never ambiguous.
pub const DEFAULT_SUITE_NAME: &str = "default";

/// Parsed and validated `[package.metadata.lihaaf]` table.
///
/// After validation, all per-suite fields are concrete values with
/// defaults filled in. The session iterates [`Self::suites`] in the
/// stored order; index 0 is always the implicit "default" suite built
/// from the top-level table, and indices 1.. are named
/// `[[package.metadata.lihaaf.suite]]` entries in source order.
///
/// Build one with [`parse`] or [`load`] (or deserialize one, which runs the
/// same validation). `#[non_exhaustive]` so keys can be added in a
/// compatible release.
#[derive(Debug, Clone, Serialize)]
#[non_exhaustive]
pub struct Config {
    /// Required workspace member crate to build as the dylib. One per
    /// session — `dylib_crate` is NOT overridable per-suite because the
    /// session-startup model assumes one consumer crate identity.
    pub dylib_crate: String,

    /// Verbatim copy of the raw `[package.metadata.lihaaf]` table for
    /// the manifest snapshot. Always populated by [`parse`]; `default`
    /// keeps serde round-tripping possible for tests that synthesize
    /// a `Config` without parsing text first.
    ///
    /// Crate-private so the public API does not expose a `toml` type: the
    /// typed fields are the interface, and the raw table only feeds the
    /// manifest's `metadata_snapshot`.
    #[serde(default = "empty_toml_table")]
    pub(crate) raw_metadata: toml::Value,

    /// All suites in declared run order. `suites[0]` is always the
    /// implicit "default" suite (built from the top-level table);
    /// `suites[1..]` are named suites in source order. Validation
    /// guarantees `suites` is non-empty and every `name` is unique.
    pub suites: Vec<Suite>,
}

#[derive(Deserialize)]
struct SerdeConfig {
    dylib_crate: String,
    #[serde(default = "empty_toml_table")]
    raw_metadata: toml::Value,
    suites: Vec<Suite>,
}

impl<'de> Deserialize<'de> for Config {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let raw = SerdeConfig::deserialize(deserializer)?;
        validate_dylib_crate_for_serde(&raw.dylib_crate).map_err(serde::de::Error::custom)?;
        if raw.suites.first().is_none_or(|first| !first.is_default()) {
            return Err(serde::de::Error::custom(
                "a configuration's first suite is the default suite (named \"default\"), built \
                 from the top-level [package.metadata.lihaaf] table.\nWhy this matters: every \
                 session runs it, and named suites inherit from it.\nFix: list the default suite \
                 first.",
            ));
        }
        for suite in &raw.suites {
            if suite.extern_crates[0] != raw.dylib_crate {
                return Err(serde::de::Error::custom(format!(
                    "suite \"{}\".extern_crates[0] (\"{}\") must equal dylib_crate (\"{}\").\n\
                     Why this matters: the dylib's `--extern` flag is the link the fixture takes \
                     back to the consumer crate.\nFix: start the list with \"{}\".",
                    suite.name, suite.extern_crates[0], raw.dylib_crate, raw.dylib_crate
                )));
            }
        }
        validate_unique_suite_names(&raw.suites).map_err(|error| match error {
            Error::Session(Outcome::ConfigInvalid { message }) => serde::de::Error::custom(message),
            other => serde::de::Error::custom(other.to_string()),
        })?;
        validate_build_targets_for_suites_for_serde(&raw.suites)
            .map_err(serde::de::Error::custom)?;
        validate_suite_destinations_for_serde(&raw.suites).map_err(serde::de::Error::custom)?;
        Ok(Config {
            dylib_crate: raw.dylib_crate,
            raw_metadata: raw.raw_metadata,
            suites: raw.suites,
        })
    }
}

/// One feature-subset suite. Each suite carries an independent
/// (features, fixture_dirs, …) bundle and triggers its own dylib build.
///
/// Most keys inherit from the top-level `[package.metadata.lihaaf]` table
/// when omitted from a named suite. Replacement keys such as `features` and
/// `build_targets` resolve to their own defaults instead. The resolved values
/// are baked in here so downstream modules never re-resolve inheritance.
///
/// Part of a [`Config`]; `#[non_exhaustive]` so keys can be added in a
/// compatible release.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(try_from = "SuiteFields")]
#[non_exhaustive]
pub struct Suite {
    /// Suite name. The default suite is named [`DEFAULT_SUITE_NAME`].
    /// Named-suite names must be non-empty,
    /// `[A-Za-z0-9_-]`-only, and not equal to [`DEFAULT_SUITE_NAME`].
    pub name: String,

    /// Required crate names fixtures may `use` from. One `--extern` flag
    /// is emitted per entry. `extern_crates[0]` must equal
    /// [`Config::dylib_crate`]. Inherits from the default suite if
    /// omitted on a named suite.
    pub extern_crates: Vec<String>,

    /// Directories scanned for `*.rs` fixtures (non-recursive within
    /// each). Across suites these MUST be disjoint so snapshot files
    /// cannot collide between suites with different feature sets.
    pub fixture_dirs: Vec<PathBuf>,

    /// Cargo features enabled for both this suite's dylib build and its
    /// per-fixture rustc invocations: each entry is one `--features`
    /// value for Cargo and, for a feature of the dylib package, one
    /// `--cfg feature="<name>"` for every fixture (see [`Feature`]).
    /// Empty by default. A named suite that omits `features` does NOT
    /// inherit the default suite's features — the explicit-replacement
    /// rule keeps a "spatial only" suite from accidentally pulling in a
    /// sibling testing feature.
    pub features: Vec<Feature>,

    /// Edition for the per-fixture rustc invocation. Inherits from the
    /// default suite if omitted on a named suite.
    pub edition: String,

    /// Extra crates beyond `extern_crates` that fixtures import directly
    /// (e.g., serde, serde_json). Each entry is resolved to a library in
    /// the dependency graph Cargo reports for the suite build and
    /// forwarded as an `--extern` flag; an entry the graph does not
    /// contain stops the session with `CONFIG_INVALID` instead of
    /// leaving fixtures to fail on an unresolved crate. Inherits from the
    /// default suite if omitted on a named suite.
    pub dev_deps: Vec<String>,

    /// Optional suite-level build targets that ask lihaaf to prebuild
    /// additional fixture support artifacts before per-fixture rustc
    /// runs. Empty by default. The only supported target is `"tests"`.
    ///
    /// **Per-suite REPLACE semantics.** A named suite that omits
    /// `build_targets` gets `[]`, even if the default suite opts in.
    #[serde(default)]
    pub build_targets: BuildTargets,

    /// Substring that classifies a fixture's enclosing directory as
    /// compile_fail. Inherits from the default suite if omitted on a
    /// named suite.
    pub compile_fail_marker: String,

    /// Per-fixture rustc wall-clock timeout in seconds. Inherits from
    /// the default suite if omitted on a named suite.
    pub fixture_timeout_secs: u32,

    /// Max RSS in MB any single rustc worker may consume before being
    /// killed. Inherits from the default suite if omitted on a named
    /// suite.
    pub per_fixture_memory_mb: u32,

    /// rustc lints forwarded as `-A <lint>` on every per-fixture
    /// invocation. Empty by default. Inherits from the default suite
    /// if omitted on a named suite (same precedent as `dev_deps`).
    ///
    /// Each entry is passed verbatim as a single argv token via
    /// `std::process::Command::arg` — no shell expansion occurs.
    /// Unknown lint names are NOT pre-validated; rustc surfaces
    /// `warning: unknown lint: X` on the per-fixture stderr.
    ///
    /// Validation rejects: empty strings, entries starting with `-`
    /// (caller must not supply the `-A` prefix; lihaaf supplies it),
    /// and entries containing whitespace, double quotes, single quotes,
    /// or backslashes (would break argv tokenization).
    pub allow_lints: Vec<String>,

    /// Adopter-defined extra substitutions applied to normalized stderr
    /// AFTER built-in path placeholders and BEFORE TypeId collapse
    /// (see `docs/spec/lihaaf.md` §6.6). Empty by default.
    ///
    /// **Per-suite REPLACE semantics.** A named suite that omits
    /// `extra_substitutions` does NOT inherit the default suite's
    /// substitutions; it gets `[]`. This matches the `features`
    /// precedent — see [`Self::features`].
    ///
    /// Validation runs at config-parse time:
    /// - Each entry's `from` must pass `is_path_like` (path-shaped:
    ///   contains `/`, `\`, or is a bare `$X` placeholder where `X`
    ///   starts with ASCII uppercase). This ensures substitutions
    ///   target path-shaped content only, not arbitrary diagnostic text.
    /// - Each entry's `to` must NOT contain a newline.
    pub extra_substitutions: Vec<Substitution>,

    /// Adopter-defined full-line exact-match drops applied to
    /// normalized stderr after trim-trailing-whitespace and BEFORE
    /// blank-line collapse. Empty by default.
    ///
    /// **Per-suite REPLACE semantics** — same as
    /// [`Self::extra_substitutions`]. Each entry must pass
    /// `is_path_like` OR `is_banner_shape` per config-parse validation
    /// (see `docs/spec/lihaaf.md` §6.6).
    ///
    /// The [`StripPattern`] wrapper guarantees this invariant holds on
    /// every construction path, including direct serde deserialization.
    pub strip_lines: Vec<StripPattern>,

    /// Adopter-defined prefix-match drops applied to normalized
    /// stderr after trim-trailing-whitespace and BEFORE blank-line
    /// collapse. Empty by default.
    ///
    /// **Per-suite REPLACE semantics** — same as
    /// [`Self::extra_substitutions`]. Each entry must pass
    /// `is_path_like` OR `is_banner_shape` per config-parse validation.
    ///
    /// The [`StripPattern`] wrapper guarantees this invariant holds on
    /// every construction path, including direct serde deserialization.
    pub strip_line_prefixes: Vec<StripPattern>,

    /// Adopter-defined foreign-span body-suppression opt-out. When `false`
    /// (the default), the source body of any `-->`/`:::` span whose pointer
    /// resolves to a non-fixture placeholder (`$RUST` / `$CARGO` /
    /// `$WORKSPACE`) collapses to a single kind-matched placeholder line. Set
    /// `true` to PRESERVE those bodies (upstream-regression detection).
    /// Governs body CONTENT only — the pointer's `:LINE:COL` tail is stripped
    /// regardless of this flag.
    ///
    /// **Per-suite REPLACE semantics.** A named suite that omits it gets the
    /// default `false`, NOT the default suite's value — same precedent as
    /// `features`.
    #[serde(default)]
    pub keep_foreign_span_bodies: bool,

    /// Which keys this suite did not set itself: inherited from the
    /// top-level table (named suites) or filled with lihaaf's default.
    /// Diagnostics use it to name the inheritance as the reason an entry
    /// is present, and discovery to tolerate absent default directories.
    /// Not serialized: it describes how the TOML was written, not the
    /// suite.
    #[serde(skip)]
    pub(crate) inherited: InheritedKeys,
}

/// The fields of a [`Suite`] as deserialization reads them, before the
/// checks [`parse`] applies to every suite (see `TryFrom<SuiteFields>`).
#[derive(Deserialize)]
struct SuiteFields {
    name: String,
    extern_crates: Vec<String>,
    fixture_dirs: Vec<PathBuf>,
    features: Vec<Feature>,
    edition: String,
    dev_deps: Vec<String>,
    #[serde(default)]
    build_targets: BuildTargets,
    compile_fail_marker: String,
    fixture_timeout_secs: u32,
    per_fixture_memory_mb: u32,
    allow_lints: Vec<String>,
    extra_substitutions: Vec<Substitution>,
    strip_lines: Vec<StripPattern>,
    strip_line_prefixes: Vec<StripPattern>,
    #[serde(default)]
    keep_foreign_span_bodies: bool,
}

impl TryFrom<SuiteFields> for Suite {
    type Error = String;

    /// Run the checks [`parse`] applies to one suite: its name, a
    /// non-empty `extern_crates` and the shape of every entry, the
    /// edition, positive timeout and memory ceiling, lint names, and the
    /// compile_fail marker. (`features`, the substitutions, the strip
    /// patterns, and `build_targets` validate themselves as they
    /// deserialize.) A deserialized suite is held to the same rules as a
    /// parsed one, so nothing built from it can reach rustc unchecked.
    ///
    /// # Errors
    ///
    /// The message [`parse`] gives for the first rule the suite breaks.
    fn try_from(fields: SuiteFields) -> Result<Self, Self::Error> {
        let message = |error: Error| match error {
            Error::Session(Outcome::ConfigInvalid { message }) => message,
            other => other.to_string(),
        };
        let name = fields.name;
        if name != DEFAULT_SUITE_NAME {
            validate_named_suite_name(0, &name).map_err(message)?;
        }
        if fields.extern_crates.is_empty() {
            return Err(format!(
                "suite \"{name}\".extern_crates is empty.\nWhy this matters: every fixture needs \
                 at least one --extern flag (the dylib_crate).\nFix: start the list with the \
                 dylib crate."
            ));
        }
        validate_crate_entries(&name, &fields.extern_crates, &fields.dev_deps).map_err(message)?;
        validate_edition(&name, &fields.edition).map_err(message)?;
        if fields.fixture_timeout_secs == 0 {
            return Err(format!(
                "suite \"{name}\".fixture_timeout_secs must be a positive integer.\nWhy this \
                 matters: a zero timeout would kill every fixture immediately.\nFix: set it to \
                 the seconds a fixture may take, or leave it out for the default."
            ));
        }
        if fields.per_fixture_memory_mb == 0 {
            return Err(format!(
                "suite \"{name}\".per_fixture_memory_mb must be a positive integer.\nWhy this \
                 matters: a zero ceiling would kill every fixture instantly.\nFix: set it to the \
                 megabytes a fixture's rustc may use, or leave it out for the default."
            ));
        }
        validate_allow_lints(&name, &fields.allow_lints).map_err(message)?;
        validate_compile_fail_marker_for_serde(
            &format!("suite \"{name}\".compile_fail_marker"),
            &fields.compile_fail_marker,
        )?;
        Ok(Self {
            name,
            extern_crates: fields.extern_crates,
            fixture_dirs: fields.fixture_dirs,
            features: fields.features,
            edition: fields.edition,
            dev_deps: fields.dev_deps,
            build_targets: fields.build_targets,
            compile_fail_marker: fields.compile_fail_marker,
            fixture_timeout_secs: fields.fixture_timeout_secs,
            per_fixture_memory_mb: fields.per_fixture_memory_mb,
            allow_lints: fields.allow_lints,
            extra_substitutions: fields.extra_substitutions,
            strip_lines: fields.strip_lines,
            strip_line_prefixes: fields.strip_line_prefixes,
            keep_foreign_span_bodies: fields.keep_foreign_span_bodies,
            inherited: InheritedKeys::default(),
        })
    }
}

/// Keys of a suite the TOML did not set (see [`Suite`]).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct InheritedKeys {
    /// `extern_crates` came from the top-level table.
    pub(crate) extern_crates: bool,
    /// `dev_deps` came from the top-level table.
    pub(crate) dev_deps: bool,
    /// `fixture_dirs` is [`DEFAULT_FIXTURE_DIRS`]: the default suite left
    /// it unset. Only then may a listed directory be absent; a directory
    /// the TOML names must exist.
    pub(crate) default_fixture_dirs: bool,
}

impl Suite {
    /// True for the implicit suite built from the top-level table.
    /// Used by session reporting + manifest naming to keep single-suite
    /// output byte-identical for adopters who never add a named suite.
    pub fn is_default(&self) -> bool {
        self.name == DEFAULT_SUITE_NAME
    }
}

/// A validated strip-pattern string. Wraps a `String` that has already
/// passed the `is_path_like(s) || is_banner_shape(s)` predicate.
///
/// Used for [`Suite::strip_lines`] and [`Suite::strip_line_prefixes`].
/// The `#[serde(try_from = "String")]` attribute ensures that ANY
/// deserialization path — TOML manifest, serde-JSON direct construction,
/// or any other format — routes through [`TryFrom<String>`], closing the
/// bypass that would otherwise let `serde_json::from_value::<Config>`
/// skip `validate_strip_patterns`.
///
/// # Invariant
///
/// Every `StripPattern` instance satisfies
/// `is_path_like(s) || is_banner_shape(s)` by construction.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct StripPattern(String);

impl StripPattern {
    /// Borrow the inner validated string.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl TryFrom<String> for StripPattern {
    type Error = String;

    /// Validate `s` against `is_path_like(s) || is_banner_shape(s)`.
    ///
    /// Called automatically by serde when deserializing `Suite.strip_lines`
    /// or `Suite.strip_line_prefixes` via any format (TOML, JSON, etc.).
    ///
    /// # Errors
    ///
    /// Returns an error string when `s` fails both predicates. The string
    /// is surfaced by serde as a deserialization error.
    fn try_from(s: String) -> Result<Self, Self::Error> {
        match strip_pattern_problem(&format!("\"{}\"", s.escape_debug()), &s) {
            Some(diagnostic) => Err(diagnostic.message()),
            None => Ok(StripPattern(s)),
        }
    }
}

impl From<StripPattern> for String {
    fn from(p: StripPattern) -> String {
        p.0
    }
}

/// Validated `build_targets` list. The only supported target is `"tests"`; it
/// rejects duplicate targets on every serde construction path.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "Vec<String>", into = "Vec<String>")]
pub struct BuildTargets(Vec<String>);

impl BuildTargets {
    /// True when the suite has no `build_targets` entries (uses the
    /// dylib-only build path).
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// Borrow the validated target list.
    pub fn as_slice(&self) -> &[String] {
        &self.0
    }
}

impl TryFrom<Vec<String>> for BuildTargets {
    type Error = String;

    /// Validate `build_targets` against the supported targets.
    ///
    /// # Errors
    ///
    /// Returns an error when an entry is not `"tests"` or when a target
    /// is duplicated. Serde surfaces this string as a deserialization
    /// error for direct JSON/TOML construction paths.
    fn try_from(targets: Vec<String>) -> Result<Self, Self::Error> {
        let mut seen = std::collections::BTreeSet::new();
        for target in &targets {
            if target != "tests" {
                return Err(ConfigDiagnostic::new(
                    format!(
                        "build_targets entry \"{}\" is not supported.",
                        target.escape_debug()
                    ),
                    "\"tests\" is the only target lihaaf builds fixture dependencies for.",
                    "write build_targets = [\"tests\"], or remove the key.",
                )
                .message());
            }
            if !seen.insert(target.as_str()) {
                return Err(ConfigDiagnostic::new(
                    format!("build_targets contains duplicate target \"{target}\"."),
                    "each target is built once; lihaaf rejects a repeated entry rather than \
                     guess what the list meant.",
                    "list each target once: build_targets = [\"tests\"].",
                )
                .message());
            }
        }
        Ok(BuildTargets(targets))
    }
}

impl From<BuildTargets> for Vec<String> {
    fn from(targets: BuildTargets) -> Vec<String> {
        targets.0
    }
}

/// One entry of a suite's [`features`](Suite::features): exactly one Cargo
/// feature, in one of the forms `cargo build --features` accepts.
///
/// - `name` — a feature of the dylib package. Its fixtures see it as
///   `#[cfg(feature = "name")]`, exactly as the dylib does.
/// - `<dylib_crate>/name` — the same feature, qualified with the dylib
///   package's name.
/// - `dependency/name` — a feature of one of the dylib package's
///   dependencies, which also enables that dependency when it is optional
///   (`serde/derive`). It configures the dependency, not the dylib
///   package, so it gives fixtures no `cfg`: to compile fixture code
///   behind one of the dylib's own features, list that feature too.
/// - `dependency?/name` — the weak form, which Cargo applies only when
///   something else enables the dependency.
///
/// Every construction path validates the entry, deserialization included
/// (the type deserializes from a string through [`TryFrom<String>`]), so a
/// `Feature` is always a single token Cargo reads as one feature and
/// fixtures read as one `cfg`. An entry like `"a,b"` or `"a b"` is
/// rejected: Cargo splits `--features` at commas and whitespace and would
/// enable two features, while fixtures would see one `cfg` that matches
/// neither.
///
/// ```
/// use lihaaf::config::Feature;
///
/// let feature: Feature = "testing".parse().unwrap();
/// assert_eq!(feature.as_str(), "testing");
/// assert!("serde/derive".parse::<Feature>().is_ok());
/// // One entry per feature: a list in one string is refused.
/// assert!("testing,spatial".parse::<Feature>().is_err());
/// ```
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct Feature(String);

/// What a [`Feature`] configures, relative to the package Cargo builds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum FeatureTarget<'a> {
    /// A feature of the package itself.
    Package(&'a str),
    /// `key/feature` (or, `weak`, `key?/feature`): a feature of the
    /// package's dependency declared under `key`.
    Dependency {
        /// The dependency's key in the package's manifest.
        key: &'a str,
        /// The dependency's feature.
        feature: &'a str,
        /// The `key?/feature` form, which does not enable the dependency.
        weak: bool,
    },
}

impl Feature {
    /// The entry as written (and as lihaaf passes it to Cargo).
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// What this entry configures when Cargo builds the package named
    /// `package`: `package/name` is the package's own feature `name`.
    pub(crate) fn target<'a>(&'a self, package: &str) -> FeatureTarget<'a> {
        match self.0.split_once('/') {
            None => FeatureTarget::Package(&self.0),
            Some((qualifier, feature)) => match qualifier.strip_suffix('?') {
                Some(key) => FeatureTarget::Dependency {
                    key,
                    feature,
                    weak: true,
                },
                None if qualifier == package => FeatureTarget::Package(feature),
                None => FeatureTarget::Dependency {
                    key: qualifier,
                    feature,
                    weak: false,
                },
            },
        }
    }

    /// The `--features` value for a build that selects several packages
    /// (the staged suite workspace builds the dylib package and its
    /// dev-dependency collector together): a feature of the dylib package
    /// is qualified with `package`, so Cargo applies it to that package
    /// only; a dependency feature is already qualified by its dependency.
    pub(crate) fn qualified_for(&self, package: &str) -> String {
        match self.target(package) {
            FeatureTarget::Package(name) => format!("{package}/{name}"),
            FeatureTarget::Dependency { .. } => self.0.clone(),
        }
    }

    /// The `feature="<name>"` cfg a fixture of the dylib package `package`
    /// receives for this entry, or `None` for a dependency's feature.
    pub(crate) fn fixture_cfg(&self, package: &str) -> Option<String> {
        match self.target(package) {
            FeatureTarget::Package(name) => Some(format!("feature=\"{name}\"")),
            FeatureTarget::Dependency { .. } => None,
        }
    }
}

impl std::str::FromStr for Feature {
    type Err = String;

    /// Parse one `features` entry.
    ///
    /// # Errors
    ///
    /// A message saying why `token` is not one Cargo feature and what to
    /// write instead.
    fn from_str(token: &str) -> Result<Self, Self::Err> {
        match feature_problem(token) {
            None => Ok(Feature(token.to_string())),
            Some((problem, why, fix)) => Err(ConfigDiagnostic::new(
                format!("features entry \"{}\" {problem}", token.escape_debug()),
                why,
                fix,
            )
            .message()),
        }
    }
}

impl TryFrom<String> for Feature {
    type Error = String;

    /// Validate `token` as one Cargo feature (see [`Feature`]).
    ///
    /// # Errors
    ///
    /// The message of [`Feature::from_str`](std::str::FromStr::from_str);
    /// serde surfaces it as a deserialization error.
    fn try_from(token: String) -> Result<Self, Self::Error> {
        token.parse()
    }
}

impl From<Feature> for String {
    fn from(feature: Feature) -> String {
        feature.0
    }
}

impl std::fmt::Display for Feature {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

/// Why `token` is not one Cargo feature — what is wrong with it (after
/// `features entry "<token>" `), why that matters, and the fix — or `None`
/// when it is one.
///
/// A feature name follows Cargo's rule: a letter, digit, or `_`, then
/// letters, digits, `_`, `-`, `+`, or `.` (Cargo checks the letters
/// against Unicode's identifier tables and reports a name it rejects when
/// it builds). A dependency key is ASCII letters, digits, `-`, and `_`.
fn feature_problem(token: &str) -> Option<(String, String, String)> {
    let separated: Vec<&str> = token
        .split(|c: char| c == ',' || c.is_whitespace())
        .filter(|part| !part.is_empty())
        .collect();
    if token.contains(|c: char| c == ',' || c.is_whitespace()) {
        let fix = if separated.is_empty() {
            "remove the entry.".to_string()
        } else {
            format!(
                "list each feature as its own entry: features = [{}].",
                separated
                    .iter()
                    .map(|part| format!("\"{}\"", part.escape_debug()))
                    .collect::<Vec<_>>()
                    .join(", ")
            )
        };
        return Some((
            "lists several features in one entry.".to_string(),
            "Cargo splits `--features` at commas and whitespace, so it would enable each of \
             them for the dylib, while fixtures would receive one `--cfg feature=\"...\"` that \
             matches none of them: fixture code behind `#[cfg(feature = \"...\")]` would \
             silently not compile."
                .to_string(),
            fix,
        ));
    }
    let problem = |problem: String| {
        Some((
            problem,
            "each entry becomes one `--features` value for Cargo and, for a feature of the \
             dylib package, one `--cfg feature=\"...\"` for every fixture, so it must name \
             exactly one Cargo feature."
                .to_string(),
            "write the name of one feature from the dylib package's `[features]` table \
             (`testing`), or `<dependency>/<feature>` for a feature of one of its dependencies \
             (`serde/derive`)."
                .to_string(),
        ))
    };
    if token.is_empty() {
        return problem("is empty.".to_string());
    }
    if token.starts_with("dep:") {
        return problem(
            "uses `dep:`, which only a `[features]` table may use to name an optional \
             dependency; Cargo rejects it in `--features`."
                .to_string(),
        );
    }
    let (feature, qualifier) = match token.split_once('/') {
        None => (token, None),
        Some((qualifier, feature)) => (feature, Some(qualifier)),
    };
    if let Some(qualifier) = qualifier {
        let key = qualifier.strip_suffix('?').unwrap_or(qualifier);
        if key.is_empty()
            || !key
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
        {
            return problem("does not start with a dependency name before its `/`.".to_string());
        }
        if feature.contains('/') {
            return problem("has more than one `/`.".to_string());
        }
    }
    let mut chars = feature.chars();
    match chars.next() {
        None => problem("names no feature after its `/`.".to_string()),
        Some(first) if !(first.is_alphanumeric() || first == '_') => problem(format!(
            "starts its feature name with `{}`, which no Cargo feature name starts with.",
            first.escape_debug()
        )),
        Some(_) => chars
            .find(|&c| !(c.is_alphanumeric() || matches!(c, '_' | '-' | '+' | '.')))
            .and_then(|c| {
                problem(format!(
                    "contains `{}`, which no Cargo feature name contains.",
                    c.escape_debug()
                ))
            }),
    }
}

fn empty_toml_table() -> toml::Value {
    toml::Value::Table(toml::map::Map::new())
}

/// The intermediate "as parsed before validation" shape for the
/// top-level table. `Option` fields allow defaults to be applied
/// uniformly. This struct never escapes [`parse`].
#[derive(Debug, Default, Deserialize)]
struct RawMetadata {
    dylib_crate: Option<String>,
    extern_crates: Option<Vec<String>>,
    fixture_dirs: Option<Vec<String>>,
    features: Option<Vec<String>>,
    edition: Option<String>,
    dev_deps: Option<Vec<String>>,
    build_targets: Option<Vec<String>>,
    compile_fail_marker: Option<String>,
    fixture_timeout_secs: Option<u32>,
    per_fixture_memory_mb: Option<u32>,
    allow_lints: Option<Vec<String>>,
    /// Adopter-defined extra substitutions.
    /// Per-suite REPLACE semantics; omission on a named suite gives `[]`.
    extra_substitutions: Option<Vec<RawSubstitution>>,
    /// Adopter-defined exact-match line drops.
    strip_lines: Option<Vec<String>>,
    /// Adopter-defined prefix-match line drops.
    strip_line_prefixes: Option<Vec<String>>,
    /// Adopter-defined foreign-span body-suppression opt-out.
    /// Per-suite REPLACE semantics; omission on a named suite gives `false`.
    keep_foreign_span_bodies: Option<bool>,
    /// `[[package.metadata.lihaaf.suite]]` array entries.
    #[serde(default)]
    suite: Vec<RawSuite>,
}

/// As-parsed shape for one named `[[package.metadata.lihaaf.suite]]`
/// entry. Inheritance from the top-level table is applied in
/// [`finalize_named_suite`].
#[derive(Debug, Default, Deserialize)]
struct RawSuite {
    name: Option<String>,
    extern_crates: Option<Vec<String>>,
    fixture_dirs: Option<Vec<String>>,
    features: Option<Vec<String>>,
    edition: Option<String>,
    dev_deps: Option<Vec<String>>,
    build_targets: Option<Vec<String>>,
    compile_fail_marker: Option<String>,
    fixture_timeout_secs: Option<u32>,
    per_fixture_memory_mb: Option<u32>,
    allow_lints: Option<Vec<String>>,
    /// Per-suite REPLACE semantics; omission on a named suite gives `[]`
    /// regardless of the default suite's value (same precedent as
    /// `features`).
    extra_substitutions: Option<Vec<RawSubstitution>>,
    /// Per-suite REPLACE semantics.
    strip_lines: Option<Vec<String>>,
    /// Per-suite REPLACE semantics.
    strip_line_prefixes: Option<Vec<String>>,
    /// Per-suite REPLACE semantics.
    keep_foreign_span_bodies: Option<bool>,
    /// `dylib_crate` is intentionally NOT a per-suite key. Reading any
    /// value here is rejected at validation time so a typo can't be
    /// silently dropped.
    dylib_crate: Option<String>,
}

/// As-parsed shape for one `extra_substitutions` entry. Promoted to
/// the validated [`Substitution`] in [`build_default_suite`] /
/// [`finalize_named_suite`] after [`validate_extra_substitutions`]
/// passes.
///
/// Exposed as `pub(crate)` so that [`crate::normalize::Substitution`]'s
/// `#[serde(try_from = "RawSubstitution")]` impl can reference this type
/// and route all external-format deserialization through the same
/// `is_path_like` + no-newline validation that the TOML parse path uses.
#[derive(Debug, Default, Deserialize, Clone)]
pub(crate) struct RawSubstitution {
    pub(crate) from: Option<String>,
    pub(crate) to: Option<String>,
}

impl TryFrom<RawSubstitution> for Substitution {
    type Error = String;

    /// Validate a raw deserialized `extra_substitutions` entry and
    /// promote it to the typed [`Substitution`] value.
    ///
    /// Enforces exactly the rules that `validate_extra_substitutions`
    /// applies on the TOML parse path, so every construction route —
    /// TOML manifest, direct serde JSON, or any other format — goes
    /// through the same guards.
    ///
    /// Validation order mirrors `finalize_substitutions` →
    /// `validate_extra_substitutions`: both presence checks fire first,
    /// then shape checks, so multiply-invalid inputs produce the same
    /// first-error message on both paths.
    ///
    /// - `from` must be present.
    /// - `to` must be present (may be empty string).
    /// - `from` must be non-empty.
    /// - `from` must be path-shaped (`is_path_like`, see the specification's
    ///   section 6.6).
    /// - `to` must not contain a newline character.
    ///
    /// # Errors
    ///
    /// Returns an error string when any of the above rules are violated.
    /// The string is surfaced by serde as a deserialization error so
    /// adopters who construct `Config` / `Suite` from JSON or other
    /// formats see an actionable message.
    fn try_from(raw: RawSubstitution) -> Result<Self, Self::Error> {
        // Ordering mirrors the TOML path (finalize_substitutions →
        // validate_extra_substitutions): both presence checks fire before
        // either shape check, so multiply-invalid inputs produce the same
        // first error regardless of which deserialization path is taken.
        let entry = "an extra_substitutions entry";
        let from = raw
            .from
            .ok_or_else(|| missing_substitution_key(entry, "from").message())?;
        let to = raw
            .to
            .ok_or_else(|| missing_substitution_key(entry, "to").message())?;
        match substitution_problem(entry, &from, &to) {
            Some(diagnostic) => Err(diagnostic.message()),
            None => Ok(Substitution { from, to }),
        }
    }
}

/// Load the consumer crate's `Cargo.toml`, extract
/// `[package.metadata.lihaaf]`, and validate it.
///
/// `manifest_path` should point at the consumer crate's `Cargo.toml`
/// (not a workspace root). Caller is responsible for resolving
/// `--manifest-path` overrides and the cargo "current dir + parent
/// walk" default.
pub fn load(manifest_path: &Path) -> Result<Config, Error> {
    let bytes = std::fs::read_to_string(manifest_path).map_err(|e| {
        Error::io(
            e,
            "reading consumer Cargo.toml",
            Some(manifest_path.to_path_buf()),
        )
    })?;
    parse(&bytes, manifest_path)
}

/// Same as [`load`] but reads from a string. Used by tests.
pub fn parse(toml_text: &str, manifest_path: &Path) -> Result<Config, Error> {
    // toml 1.x: `FromStr for Value` parses a single value (not a
    // document). `toml::from_str::<Value>` keeps the document-parse
    // path explicit and serde-routed.
    let value: toml::Value =
        toml::from_str(toml_text).map_err(|e: toml::de::Error| Error::TomlParse {
            path: manifest_path.to_path_buf(),
            message: e.to_string(),
        })?;

    // Walk to `package.metadata.lihaaf`. Missing at any step is a hard config
    // failure; keep the failure direct and actionable.
    let raw_metadata_value = value
        .get("package")
        .and_then(|v| v.get("metadata"))
        .and_then(|v| v.get("lihaaf"))
        .cloned()
        .ok_or_else(|| missing_metadata().into_error())?;

    let raw: RawMetadata =
        raw_metadata_value
            .clone()
            .try_into()
            .map_err(|e: toml::de::Error| {
                ConfigDiagnostic::new(
                    format!("[package.metadata.lihaaf] could not be parsed.\n  {e}"),
                    "the harness needs typed values to dispatch fixtures.",
                    "give the key the error names a value of the type the README's \
                     configuration reference lists for it.",
                )
                .into_error()
            })?;

    let dylib_crate = raw.dylib_crate.clone().unwrap_or_default();
    if dylib_crate.is_empty() {
        return Err(invalid_key(
            "dylib_crate",
            "a non-empty workspace-member crate name",
            "lihaaf needs to know which crate to build as the dylib",
            "set dylib_crate to the package name of the crate to build, such as \"consumer\".",
        ));
    }
    validate_dylib_crate(&dylib_crate)?;

    // Build the default suite from the top-level keys. The default suite
    // is always present in `Config::suites` even when no `[[suite]]`
    // entries are declared, so single-suite adopters see no behavior
    // change.
    let default_suite = build_default_suite(&dylib_crate, &raw)?;

    // Build named suites with inheritance from the default suite.
    let mut suites = Vec::with_capacity(1 + raw.suite.len());
    suites.push(default_suite);
    for (idx, raw_suite) in raw.suite.into_iter().enumerate() {
        // Borrow the default suite immutably for inheritance lookup.
        // suites[0] is the only entry at this point.
        let suite = {
            let default = &suites[0];
            finalize_named_suite(&dylib_crate, default, idx, raw_suite)?
        };
        suites.push(suite);
    }

    // Cross-suite invariants.
    validate_unique_suite_names(&suites)?;
    validate_suite_destinations(&suites)?;
    validate_disjoint_fixture_dirs(manifest_path, &suites)?;
    validate_build_targets_for_suites(&suites)?;

    Ok(Config {
        dylib_crate,
        raw_metadata: raw_metadata_value,
        suites,
    })
}

fn build_default_suite(dylib_crate: &str, raw: &RawMetadata) -> Result<Suite, Error> {
    let extern_crates = raw.extern_crates.clone().unwrap_or_default();
    if extern_crates.is_empty() {
        return Err(invalid_key(
            "extern_crates",
            "a non-empty array of crate names; the first must equal `dylib_crate`",
            "every fixture compiles with one --extern <name>=<path> per entry",
            &format!("start the list with \"{dylib_crate}\"."),
        ));
    }
    if extern_crates[0] != dylib_crate {
        return Err(Error::Session(Outcome::ConfigInvalid {
            message: format!(
                "extern_crates[0] (\"{}\") must equal dylib_crate (\"{}\").\nWhy this matters: the dylib's `--extern` flag is the link the fixture takes back to the consumer crate.\nFix: start the list with \"{dylib_crate}\".",
                extern_crates[0], dylib_crate
            ),
        }));
    }

    let dev_deps = raw.dev_deps.clone().unwrap_or_default();
    validate_crate_entries(DEFAULT_SUITE_NAME, &extern_crates, &dev_deps)?;

    let fixture_dirs: Vec<PathBuf> = raw
        .fixture_dirs
        .clone()
        .unwrap_or_else(|| DEFAULT_FIXTURE_DIRS.iter().map(|s| s.to_string()).collect())
        .into_iter()
        .map(PathBuf::from)
        .collect();

    let edition = raw
        .edition
        .clone()
        .unwrap_or_else(|| DEFAULT_EDITION.to_string());
    validate_edition(DEFAULT_SUITE_NAME, &edition)?;

    let fixture_timeout_secs = raw
        .fixture_timeout_secs
        .unwrap_or(DEFAULT_FIXTURE_TIMEOUT_SECS);
    if fixture_timeout_secs == 0 {
        return Err(invalid_key(
            "fixture_timeout_secs",
            "a positive integer (seconds of wall-clock per fixture)",
            "a zero timeout would kill every fixture immediately",
            &format!(
                "set it to the seconds a fixture may take, or remove the key for the default \
                 ({DEFAULT_FIXTURE_TIMEOUT_SECS})."
            ),
        ));
    }

    let per_fixture_memory_mb = raw
        .per_fixture_memory_mb
        .unwrap_or(DEFAULT_PER_FIXTURE_MEMORY_MB);
    if per_fixture_memory_mb == 0 {
        return Err(invalid_key(
            "per_fixture_memory_mb",
            "a positive integer (megabytes per fixture)",
            "a zero ceiling would kill every fixture instantly",
            &format!(
                "set it to the megabytes a fixture's rustc may use, or remove the key for the \
                 default ({DEFAULT_PER_FIXTURE_MEMORY_MB})."
            ),
        ));
    }

    let allow_lints = raw.allow_lints.clone().unwrap_or_default();
    validate_allow_lints(DEFAULT_SUITE_NAME, &allow_lints)?;

    let features = finalize_features(DEFAULT_SUITE_NAME, raw.features.clone().unwrap_or_default())?;

    let extra_substitutions = finalize_substitutions(
        DEFAULT_SUITE_NAME,
        raw.extra_substitutions.clone().unwrap_or_default(),
    )?;
    validate_extra_substitutions(DEFAULT_SUITE_NAME, &extra_substitutions)?;

    let strip_lines_raw = raw.strip_lines.clone().unwrap_or_default();
    validate_strip_patterns(DEFAULT_SUITE_NAME, "strip_lines", &strip_lines_raw)?;
    // SAFETY: validate_strip_patterns just confirmed every entry passes
    // `is_path_like || is_banner_shape`; construct StripPattern values
    // directly to avoid re-running the predicate.
    let strip_lines: Vec<StripPattern> = strip_lines_raw.into_iter().map(StripPattern).collect();

    let strip_line_prefixes_raw = raw.strip_line_prefixes.clone().unwrap_or_default();
    validate_strip_patterns(
        DEFAULT_SUITE_NAME,
        "strip_line_prefixes",
        &strip_line_prefixes_raw,
    )?;
    // SAFETY: same rationale as strip_lines above.
    let strip_line_prefixes: Vec<StripPattern> = strip_line_prefixes_raw
        .into_iter()
        .map(StripPattern)
        .collect();

    Ok(Suite {
        name: DEFAULT_SUITE_NAME.to_string(),
        extern_crates,
        fixture_dirs,
        features,
        edition,
        dev_deps,
        build_targets: raw
            .build_targets
            .clone()
            .unwrap_or_default()
            .try_into()
            .map_err(|message| Error::Session(Outcome::ConfigInvalid { message }))?,
        compile_fail_marker: {
            let marker = raw
                .compile_fail_marker
                .clone()
                .unwrap_or_else(|| DEFAULT_COMPILE_FAIL_MARKER.to_string());
            validate_compile_fail_marker("[package.metadata.lihaaf].compile_fail_marker", &marker)?;
            marker
        },
        fixture_timeout_secs,
        per_fixture_memory_mb,
        allow_lints,
        extra_substitutions,
        strip_lines,
        strip_line_prefixes,
        keep_foreign_span_bodies: raw.keep_foreign_span_bodies.unwrap_or(false),
        inherited: InheritedKeys {
            default_fixture_dirs: raw.fixture_dirs.is_none(),
            ..InheritedKeys::default()
        },
    })
}

fn finalize_named_suite(
    dylib_crate: &str,
    default_suite: &Suite,
    index: usize,
    raw: RawSuite,
) -> Result<Suite, Error> {
    if raw.dylib_crate.is_some() {
        return Err(ConfigDiagnostic::new(
            format!(
                "[[package.metadata.lihaaf.suite]] entry #{index} sets `dylib_crate`, which is \
                 not a per-suite key."
            ),
            "lihaaf builds one consumer crate per session; the suite system varies the \
             FEATURE SET passed to that crate, not the crate identity.",
            "remove dylib_crate from the suite; the top-level dylib_crate applies to every \
             suite.",
        )
        .into_error());
    }

    let name = raw.name.unwrap_or_default();
    validate_named_suite_name(index, &name)?;

    let inherited = InheritedKeys {
        extern_crates: raw.extern_crates.is_none(),
        dev_deps: raw.dev_deps.is_none(),
        // A named suite must set `fixture_dirs` (checked below).
        default_fixture_dirs: false,
    };
    let extern_crates = raw
        .extern_crates
        .unwrap_or_else(|| default_suite.extern_crates.clone());
    if extern_crates.is_empty() {
        return Err(Error::Session(Outcome::ConfigInvalid {
            message: format!(
                "suite \"{name}\".extern_crates is empty.\nWhy this matters: every fixture needs at least one --extern flag (the dylib_crate).\nFix: start the list with \"{dylib_crate}\"."
            ),
        }));
    }
    if extern_crates[0] != dylib_crate {
        return Err(Error::Session(Outcome::ConfigInvalid {
            message: format!(
                "suite \"{name}\".extern_crates[0] (\"{}\") must equal dylib_crate (\"{}\").\nWhy this matters: the dylib's `--extern` flag is the link the fixture takes back to the consumer crate.\nFix: start the list with \"{dylib_crate}\".",
                extern_crates[0], dylib_crate
            ),
        }));
    }

    let dev_deps = raw
        .dev_deps
        .unwrap_or_else(|| default_suite.dev_deps.clone());
    validate_crate_entries(&name, &extern_crates, &dev_deps)?;

    let raw_dirs = raw.fixture_dirs.ok_or_else(|| {
        Error::Session(Outcome::ConfigInvalid {
            message: format!(
                "suite \"{name}\".fixture_dirs is required.\nWhy this matters: a named suite must declare its own fixture directories so its snapshot files don't collide with another suite's.\nFix: list the suite's fixture directories, or remove the suite."
            ),
        })
    })?;
    if raw_dirs.is_empty() {
        return Err(Error::Session(Outcome::ConfigInvalid {
            message: format!(
                "suite \"{name}\".fixture_dirs is an empty array.\nWhy this matters: a named suite that runs zero fixtures contributes no signal.\nFix: list the suite's fixture directories, or remove the suite."
            ),
        }));
    }
    let fixture_dirs: Vec<PathBuf> = raw_dirs.into_iter().map(PathBuf::from).collect();

    let edition = raw.edition.unwrap_or_else(|| default_suite.edition.clone());
    validate_edition(&name, &edition)?;

    let fixture_timeout_secs = raw
        .fixture_timeout_secs
        .unwrap_or(default_suite.fixture_timeout_secs);
    if fixture_timeout_secs == 0 {
        return Err(ConfigDiagnostic::new(
            format!("suite \"{name}\".fixture_timeout_secs must be a positive integer."),
            "a zero timeout would kill every fixture immediately.",
            "set it to the seconds a fixture may take, or remove the key to inherit the \
             top-level value.",
        )
        .into_error());
    }

    let per_fixture_memory_mb = raw
        .per_fixture_memory_mb
        .unwrap_or(default_suite.per_fixture_memory_mb);
    if per_fixture_memory_mb == 0 {
        return Err(ConfigDiagnostic::new(
            format!("suite \"{name}\".per_fixture_memory_mb must be a positive integer."),
            "a zero ceiling would kill every fixture instantly.",
            "set it to the megabytes a fixture's rustc may use, or remove the key to inherit \
             the top-level value.",
        )
        .into_error());
    }

    let allow_lints = raw
        .allow_lints
        .unwrap_or_else(|| default_suite.allow_lints.clone());
    validate_allow_lints(&name, &allow_lints)?;

    // Features intentionally do NOT inherit: a "spatial only" suite
    // shouldn't accidentally pull in the default suite's `testing`
    // feature. Adopters who want shared features must list them in
    // both places.
    let features = finalize_features(&name, raw.features.unwrap_or_default())?;

    // Per-suite REPLACE semantics for the three custom normalizer keys
    // (extra_substitutions / strip_lines / strip_line_prefixes) —
    // matches the `features` precedent (see `Suite::features`
    // rustdoc). A named suite that omits the key gets `[]`, not the
    // default suite's value. This is documented in §3.6 of the spec
    // and pinned by regression tests
    // (`extra_substitutions_omitted_on_named_suite_is_empty`,
    // `strip_patterns_omitted_on_named_suite_is_empty`).
    let extra_substitutions =
        finalize_substitutions(&name, raw.extra_substitutions.unwrap_or_default())?;
    validate_extra_substitutions(&name, &extra_substitutions)?;

    let strip_lines_raw = raw.strip_lines.unwrap_or_default();
    validate_strip_patterns(&name, "strip_lines", &strip_lines_raw)?;
    // SAFETY: validate_strip_patterns just confirmed every entry passes
    // `is_path_like || is_banner_shape`; construct StripPattern values
    // directly to avoid re-running the predicate.
    let strip_lines: Vec<StripPattern> = strip_lines_raw.into_iter().map(StripPattern).collect();

    let strip_line_prefixes_raw = raw.strip_line_prefixes.unwrap_or_default();
    validate_strip_patterns(&name, "strip_line_prefixes", &strip_line_prefixes_raw)?;
    // SAFETY: same rationale as strip_lines above.
    let strip_line_prefixes: Vec<StripPattern> = strip_line_prefixes_raw
        .into_iter()
        .map(StripPattern)
        .collect();

    let compile_fail_marker = raw
        .compile_fail_marker
        .unwrap_or_else(|| default_suite.compile_fail_marker.clone());
    validate_compile_fail_marker(
        &format!("suite \"{name}\".compile_fail_marker"),
        &compile_fail_marker,
    )?;

    Ok(Suite {
        name,
        extern_crates,
        fixture_dirs,
        features,
        edition,
        dev_deps,
        build_targets: raw
            .build_targets
            .unwrap_or_default()
            .try_into()
            .map_err(|message| Error::Session(Outcome::ConfigInvalid { message }))?,
        compile_fail_marker,
        fixture_timeout_secs,
        per_fixture_memory_mb,
        allow_lints,
        extra_substitutions,
        strip_lines,
        strip_line_prefixes,
        keep_foreign_span_bodies: raw.keep_foreign_span_bodies.unwrap_or(false),
        inherited,
    })
}

fn validate_named_suite_name(index: usize, name: &str) -> Result<(), Error> {
    if name.is_empty() {
        return Err(ConfigDiagnostic::new(
            format!(
                "[[package.metadata.lihaaf.suite]] entry #{index} is missing the required `name` \
                 key."
            ),
            "lihaaf addresses suites by name on the CLI (`--suite NAME`) and in per-suite \
             manifest paths.",
            "add a name to the suite, such as name = \"spatial\".",
        )
        .into_error());
    }
    if name == DEFAULT_SUITE_NAME {
        return Err(ConfigDiagnostic::new(
            format!(
                "[[package.metadata.lihaaf.suite]] name \"{DEFAULT_SUITE_NAME}\" is reserved for \
                 the implicit suite built from the top-level [package.metadata.lihaaf] table."
            ),
            "a CLI invocation `--suite default` would be ambiguous if a named suite also \
             claimed the name.",
            "give the suite another name; the top-level table is the default suite.",
        )
        .into_error());
    }
    if !name
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    {
        return Err(ConfigDiagnostic::new(
            format!(
                "[[package.metadata.lihaaf.suite]] name \"{}\" must contain only ASCII \
                 alphanumeric characters, hyphens, or underscores.",
                name.escape_debug()
            ),
            "the suite name is used in filesystem paths \
             (`target/lihaaf/manifest-<name>.json`, `target/lihaaf-build-<name>/`) and on the \
             CLI.",
            "rename the suite using only ASCII letters, digits, `-`, and `_`.",
        )
        .into_error());
    }
    Ok(())
}

fn validate_edition(suite_label: &str, edition: &str) -> Result<(), Error> {
    if !ALLOWED_EDITIONS.contains(&edition) {
        let allowed = ALLOWED_EDITIONS.join(", ");
        return Err(ConfigDiagnostic::new(
            format!(
                "{suite_label}.edition \"{}\" is not in the allowed set ({allowed}).",
                edition.escape_debug()
            ),
            "rustc's `--edition` accepts only those values.",
            format!(
                "set edition to one of {allowed}, or remove the key for the default \
                 ({DEFAULT_EDITION})."
            ),
        )
        .into_error());
    }
    Ok(())
}

/// Require `marker` (configured as `key`) to be part of a directory name:
/// not empty, and without a path separator.
fn validate_compile_fail_marker(key: &str, marker: &str) -> Result<(), Error> {
    validate_compile_fail_marker_for_serde(key, marker)
        .map_err(|message| Error::Session(Outcome::ConfigInvalid { message }))
}

fn validate_compile_fail_marker_for_serde(key: &str, marker: &str) -> Result<(), String> {
    let problem = if marker.is_empty() {
        "must not be empty"
    } else if marker.contains(['/', '\\']) {
        "must not contain a path separator"
    } else {
        return Ok(());
    };
    Err(format!(
        "{key} \"{marker}\" {problem}.\n\
         Why this matters: lihaaf classifies a fixture directory as compile_fail when its name \
         contains the marker; an empty marker is part of every name, so every fixture would be \
         expected to fail, and a marker with a separator is part of no directory name, so every \
         fixture would be expected to pass.\n\
         Fix: set compile_fail_marker to part of a directory name, such as \"compile_fail\", or \
         remove it to use that default."
    ))
}

/// Reject suites whose directories and manifests under the target
/// directory would differ only in letter case.
fn validate_suite_destinations(suites: &[Suite]) -> Result<(), Error> {
    validate_suite_destinations_for_serde(suites)
        .map_err(|message| Error::Session(Outcome::ConfigInvalid { message }))
}

fn validate_suite_destinations_for_serde(suites: &[Suite]) -> Result<(), String> {
    let mut seen: Vec<(String, &str)> = Vec::new();
    for suite in suites {
        for destination in [
            crate::manifest::manifest_file_name(&suite.name),
            crate::dylib::build_dir_name(&suite.name),
            crate::dylib::fixture_dependency_dir_name(&suite.name),
        ] {
            let folded = destination.to_ascii_lowercase();
            if let Some((_, other)) = seen.iter().find(|(name, _)| *name == folded) {
                return Err(format!(
                    "suites \"{other}\" and \"{}\" differ only in letter case.\n\
                     Why this matters: each suite has its own build directory, manifest, and \
                     fixture dependency directory named after it (`{destination}`); on a \
                     case-insensitive filesystem the two suites would share them and overwrite \
                     each other's.\n\
                     Fix: rename one of the suites.",
                    suite.name
                ));
            }
            seen.push((folded, &suite.name));
        }
    }
    Ok(())
}

fn validate_build_targets_for_suites(suites: &[Suite]) -> Result<(), Error> {
    validate_build_targets_for_suites_for_serde(suites)
        .map_err(|message| Error::Session(Outcome::ConfigInvalid { message }))
}

fn validate_build_targets_for_suites_for_serde(suites: &[Suite]) -> Result<(), String> {
    for suite in suites {
        if !suite.build_targets.is_empty() && suite.dev_deps.is_empty() {
            return Err(format!(
                "suite \"{}\" sets build_targets = {:?} but has no final dev_deps.\n\
                     Why this matters: build_targets = [\"tests\"] asks lihaaf to collect \
                     fixture-only dependency artifacts, but there is no dependency graph to collect.\n\
                     Fix: list the [dev-dependencies] its fixtures use in dev_deps, or remove \
                     build_targets from the suite.",
                suite.name,
                suite.build_targets.as_slice()
            ));
        }
    }
    Ok(())
}

/// Validate every entry in `allow_lints` as a lint name: one or more
/// segments of ASCII letters, digits, `_`, and `-`, joined by `::` (a
/// tool's lint, `clippy::needless_collect`). That rules out an empty
/// entry, a NUL byte, a leading `-` (lihaaf supplies the `-A` itself), an
/// `@` (rustc reads an argument that starts with it as a file of further
/// arguments), and whitespace, quotes, or anything else that is not part
/// of a lint name.
///
/// Unknown lint names are NOT pre-validated; rustc surfaces
/// `warning: unknown lint: X` itself.
fn validate_allow_lints(suite_label: &str, lints: &[String]) -> Result<(), Error> {
    let fix = "Fix: write the lint's name as `#[allow(...)]` takes it, such as \"dead_code\" or \
               \"clippy::needless_collect\", or remove the entry.";
    for lint in lints {
        let shown = lint.escape_debug();
        let problem = if lint.is_empty() {
            "contains an empty string.\nWhy this matters: an empty string is not a lint name."
                .to_string()
        } else if lint.contains('\0') {
            "entry contains a NUL byte.\nWhy this matters: an interior NUL byte cannot appear in \
             a process argument; spawning rustc would fail for every fixture."
                .to_string()
        } else if lint.starts_with('-') {
            format!(
                "entry \"{shown}\" starts with `-`.\nWhy this matters: lihaaf supplies the `-A` \
                 itself; the entry is the lint's name alone."
            )
        } else if lint.starts_with('@') {
            format!(
                "entry \"{shown}\" starts with `@`.\nWhy this matters: rustc reads an argument \
                 that starts with `@` as a file of further compiler arguments, so the entry \
                 would not name a lint."
            )
        } else if lint
            .chars()
            .any(|c| c.is_whitespace() || c == '"' || c == '\'' || c == '\\')
        {
            format!(
                "entry \"{shown}\" contains whitespace, quotes, or a backslash.\nWhy this \
                 matters: an entry is one lint name, never several or a fragment of shell \
                 syntax."
            )
        } else if !lint.split("::").all(|segment| {
            !segment.is_empty()
                && segment
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
        }) {
            format!(
                "entry \"{shown}\" is not a lint name: a lint name is ASCII letters, digits, `_`, \
                 and `-`, with `::` between a tool and its lint.\nWhy this matters: rustc would \
                 only warn that it does not know the name, and the lint would stay on."
            )
        } else {
            continue;
        };
        return Err(Error::Session(Outcome::ConfigInvalid {
            message: format!("{suite_label}.allow_lints {problem}\n{fix}"),
        }));
    }
    Ok(())
}

/// Parse every entry of a suite's `features` into a [`Feature`]: one
/// Cargo feature per entry.
///
/// Each entry becomes one `--features` value for Cargo and, for a feature
/// of the dylib package, one `--cfg feature="<name>"` for every fixture.
/// Both readings must name the same features, so an entry Cargo would
/// split into several (`"a,b"`, `"a b"`) is rejected along with anything
/// that is not a feature name (`""`, `dep:x`, quotes).
///
/// # Errors
///
/// `CONFIG_INVALID` naming the suite and the first offending entry, with
/// the corrected list when the entry listed several features.
fn finalize_features(suite_label: &str, features: Vec<String>) -> Result<Vec<Feature>, Error> {
    features
        .into_iter()
        .map(|feature| {
            feature.parse().map_err(|message: String| {
                Error::Session(Outcome::ConfigInvalid {
                    message: format!("{suite_label}.{message}"),
                })
            })
        })
        .collect()
}

/// True iff `s` is path-shaped per `docs/spec/lihaaf.md` §6.6:
///
/// 1. `s.len() >= 2` (bytes).
/// 2. `s` contains no `\n` byte.
/// 3. **Leading-`$` guard**: if `s.as_bytes()[0] == b'$'`, then
///    `s.as_bytes()[1]` MUST be ASCII uppercase. Fires BEFORE the
///    disjunction below and is unconditional — a leading-`$` pattern
///    whose second byte is not ASCII uppercase is rejected even if
///    the string also contains `/` or `\`. Rule 1 already guarantees
///    `s.len() >= 2`, so accessing `s.as_bytes()[1]` is safe.
///
///    Rule 3 only fires on the LEADING `$` byte. Interior
///    `$lowercase` (e.g., `/path/$nix/sub`) is path text and passes
///    via rule 4(a) — see Class 9 in the test matrix.
/// 4. At least one of:
///    - (a) `s.contains('/')`, OR
///    - (b) `s.contains('\\')`, OR
///    - (c) `s` matches `^\$[A-Z][A-Za-z0-9_]*$` (full-string-anchored,
///      NOT a prefix match: `s` starts with `$`, second byte is
///      `[A-Z]`, every byte after that is in `[A-Za-z0-9_]`, AND no
///      extra bytes follow the placeholder tail). Admits `$DIR`,
///      `$WORKSPACE`, `$NIX_STORE`; rejects `$DIR-`, `$A!`.
///      (`$DIR/x` still passes via (4a) because it contains `/`.)
///
/// This predicate gates `extra_substitutions.from` and is one half
/// of the strip-key disjunction (`is_path_like || is_banner_shape`).
/// Diagnostic-text patterns (`error`, `error:`, `  |`,
/// `expected due to this`) fail every disjunction alternative, so
/// adopter substitutions cannot match diagnostic prose.
fn is_path_like(s: &str) -> bool {
    let bytes = s.as_bytes();
    if bytes.len() < 2 {
        return false;
    }
    if s.contains('\n') {
        return false;
    }
    // Rule 3: leading-`$` guard. Unconditional; fires before the
    // disjunction so a `$lowercase/path` shape is rejected even with
    // a path separator present.
    if bytes[0] == b'$' && !bytes[1].is_ascii_uppercase() {
        return false;
    }
    // Disjunction.
    if s.contains('/') || s.contains('\\') {
        return true;
    }
    is_complete_placeholder_token(s)
}

/// True iff `s` matches the rule (4c) "complete placeholder token"
/// shape: `^\$[A-Z][A-Za-z0-9_]*$` (full-string anchored).
///
/// Separate helper so tests can verify that `$DIR-`, `$A!`, `$RUST.`,
/// `$DIR ` (trailing space), `$WORKSPACE,`, and `$DIR/x` all fail
/// (4c) when isolated — proving rule (4c) is full-string anchored,
/// not a prefix match. (`$DIR/x` still passes `is_path_like` overall
/// because it contains `/` — see rule 4(a).)
fn is_complete_placeholder_token(s: &str) -> bool {
    let bytes = s.as_bytes();
    if bytes.len() < 2 {
        return false;
    }
    if bytes[0] != b'$' {
        return false;
    }
    if !bytes[1].is_ascii_uppercase() {
        return false;
    }
    // Every byte after `$<uppercase>` must be in [A-Za-z0-9_]. No
    // additional non-token characters allowed (`-`, `.`, ` `, `,`,
    // `!`, `/`, `\`, etc.).
    for &b in &bytes[2..] {
        if !(b.is_ascii_alphanumeric() || b == b'_') {
            return false;
        }
    }
    true
}

/// Anti-prefix list for [`is_banner_shape`]. REJECT if `s` starts
/// with any of these case-sensitive strings. Catches the
/// diagnostic-message-body shape family rustc commonly emits.
///
/// `error[` blocks `error[E0277]`-style code lines without
/// rejecting `error: aborting due to ...` (which uses a colon-space
/// separator and is handled in the banner-prefix list below).
const BANNER_ANTI_PREFIXES: &[&str] = &[
    "expected ",
    "found ",
    "the trait ",
    "the type ",
    "cannot find ",
    "mismatched types",
    "consider ",
    "help: ",
    "warning: ",
    "error[",
    "  ", // two spaces — span context (also caught by (A.3); defense-in-depth)
];

/// Enumerated banner-prefix list for [`is_banner_shape`] rule (C.1).
/// `s` is accepted via (C.1) when it starts with one of these
/// case-sensitive strings.
///
/// Covers the rustc-emitted banner trailers (#1–3) and the non-rustc
/// tool-version banner shape (`info:`, `linker version:`). The
/// shorter `"linker: "` prefix was removed because it admitted
/// strings below the 20-byte length floor (rule C.1).
///
/// This list is closed.
const BANNER_PREFIXES: &[&str] = &[
    "For more information about this error",
    "error: aborting due to ",
    "note: this error originates from ",
    "info: ",
    "linker version: ",
];

/// Structural-banner-shape marker set for [`is_banner_shape`] rule
/// (C.2). `s` matches (C.2) only when it satisfies the shared
/// preconditions, has uppercase first byte, is 40+ bytes long, has a
/// space, AND contains one of these markers (case-sensitive).
///
/// (C.2) admits CI-runner deprecation banners, proc-macro / code-gen
/// deprecation banners, and build-system migration banners. The
/// uppercase-first-byte requirement carves the (C.2) alternative out
/// from rustc's lowercase-first-byte convention (`error`, `warning`,
/// `note`, `help`).
const STRUCTURAL_BANNER_MARKERS: &[&str] = &[
    "deprecated",
    "deprecation",
    "Please update",
    "actions to use",
    "EOL",
    "end-of-life",
];

/// True iff `s` is banner-shaped per `docs/spec/lihaaf.md` §6.6:
///
/// **(A) Shared preconditions — ALL must hold.**
/// 1. `s.len() >= 20` (bytes).
/// 2. `!s.contains('\n')`.
/// 3. `s` does NOT start with whitespace (`' '` or `'\t'`).
/// 4. `s` does NOT start with `'^'`, `'='`, or `'|'`.
///
/// **(B) Anti-prefix list** — REJECT if `s` starts with any entry in
/// [`BANNER_ANTI_PREFIXES`].
///
/// **(C) Disjunction — at least ONE must hold:**
/// - (C.1) `s` starts with any entry in [`BANNER_PREFIXES`].
/// - (C.2) STRUCTURAL BANNER SHAPE — `s.len() >= 40` AND
///   `s.as_bytes()[0].is_ascii_uppercase()` AND `s.contains(' ')`
///   AND `s` contains at least one entry from
///   [`STRUCTURAL_BANNER_MARKERS`].
///
/// This predicate gates strip patterns alongside [`is_path_like`]
/// (the strip-key validator is the disjunction
/// `is_path_like || is_banner_shape`). Defense in depth:
/// `error: cannot find type` passes (A)
/// and (B) (no matching anti-prefix), then fails (C.1) (banner
/// prefixes are anchored to specific tails) and (C.2) (lowercase
/// first byte). Nothing resembling a rustc diagnostic message body
/// can pass.
fn is_banner_shape(s: &str) -> bool {
    let bytes = s.as_bytes();
    // (A) Shared preconditions.
    if bytes.len() < 20 {
        return false;
    }
    if s.contains('\n') {
        return false;
    }
    // (A.3) leading whitespace.
    if bytes[0] == b' ' || bytes[0] == b'\t' {
        return false;
    }
    // (A.4) span-context first byte.
    if bytes[0] == b'^' || bytes[0] == b'=' || bytes[0] == b'|' {
        return false;
    }
    // (B) Anti-prefix list — REJECT if any matches.
    if BANNER_ANTI_PREFIXES.iter().any(|p| s.starts_with(*p)) {
        return false;
    }
    // (C.1) ENUMERATED BANNER PREFIX.
    if BANNER_PREFIXES.iter().any(|p| s.starts_with(*p)) {
        return true;
    }
    // (C.2) STRUCTURAL BANNER SHAPE.
    if bytes.len() >= 40
        && bytes[0].is_ascii_uppercase()
        && s.contains(' ')
        && STRUCTURAL_BANNER_MARKERS.iter().any(|m| s.contains(*m))
    {
        return true;
    }
    false
}

/// Validate every entry in `extra_substitutions`:
///
/// - `from` is non-empty and `is_path_like`.
/// - `to` is present (may be empty) and contains no newline.
///
/// Error messages name the offending index and the failing value so
/// adopters can locate the offending entry in their `Cargo.toml`.
fn validate_extra_substitutions(suite_label: &str, subs: &[Substitution]) -> Result<(), Error> {
    for (i, sub) in subs.iter().enumerate() {
        let entry = format!("{suite_label}.extra_substitutions[{i}]");
        if let Some(diagnostic) = substitution_problem(&entry, &sub.from, &sub.to) {
            return Err(diagnostic.into_error());
        }
    }
    Ok(())
}

/// The diagnostic for an `extra_substitutions` entry (`entry` names it in
/// the message) that lacks its `from` or `to` key (`key`).
fn missing_substitution_key(entry: &str, key: &str) -> ConfigDiagnostic {
    let (why, fix) = if key == "from" {
        (
            "every entry names the path-shaped text it replaces.",
            "add from = \"...\" with the path-shaped text to replace, or remove the entry.",
        )
    } else {
        (
            "every entry names its replacement.",
            "add to = \"...\" with the replacement, or to = \"\" to remove the matched text.",
        )
    };
    ConfigDiagnostic::new(
        format!("{entry} is missing the required `{key}` key."),
        why,
        fix,
    )
}

/// Why `from` → `to` cannot be an `extra_substitutions` entry (`entry`
/// names it in the message), or `None` when it can be one. The serde and
/// TOML paths share it, so both apply the same rules in the same order.
fn substitution_problem(entry: &str, from: &str, to: &str) -> Option<ConfigDiagnostic> {
    if from.is_empty() {
        return Some(ConfigDiagnostic::new(
            format!("{entry}.from is empty."),
            "an empty `from` would match at every position and rewrite arbitrary content; \
             extra_substitutions replace path-shaped text only.",
            "set from to the path-shaped text to replace, or remove the entry.",
        ));
    }
    if !is_path_like(from) {
        return Some(
            ConfigDiagnostic::new(
                format!(
                    "{entry}.from = \"{}\" is not path-like.",
                    from.escape_debug()
                ),
                "extra_substitutions replace path-shaped text only, never arbitrary text, so \
                 they cannot rewrite a diagnostic itself.",
                "write a `from` that contains '/' or '\\', or is a bare $X placeholder token \
                 (X an ASCII uppercase letter, such as '$DIR'); or remove the entry.",
            )
            .note(
                "a pattern starting with '$' needs an ASCII uppercase letter right after it, \
                 whatever follows ('$lowercase/path' is rejected), and a bare placeholder \
                 pattern is the whole token: '$DIR-', '$RUST.', and '$A!' are rejected, while \
                 '$DIR/x' is accepted as a path.",
            ),
        );
    }
    if to.contains('\n') {
        return Some(ConfigDiagnostic::new(
            format!("{entry}.to contains a newline character; replacements must be single-line."),
            "a multi-line `to` would inject lines into normalized stderr and break snapshot \
             determinism.",
            "write the replacement on one line.",
        ));
    }
    None
}

/// Validate every entry in `strip_lines` / `strip_line_prefixes`:
/// each must pass `is_path_like(s) || is_banner_shape(s)`.
///
/// `key_label` is the literal config key name (`strip_lines` /
/// `strip_line_prefixes`) interpolated into the error message so
/// adopters know which key to edit.
fn validate_strip_patterns(
    suite_label: &str,
    key_label: &str,
    patterns: &[String],
) -> Result<(), Error> {
    for (i, pat) in patterns.iter().enumerate() {
        let subject = format!(
            "{suite_label}.{key_label}[{i}] = \"{}\"",
            pat.escape_debug()
        );
        if let Some(diagnostic) = strip_pattern_problem(&subject, pat) {
            return Err(diagnostic.into_error());
        }
    }
    Ok(())
}

/// Why `pattern` cannot be a `strip_lines` / `strip_line_prefixes` entry,
/// as a diagnostic about `subject` (how the message names the entry), or
/// `None` when it can be one.
fn strip_pattern_problem(subject: &str, pattern: &str) -> Option<ConfigDiagnostic> {
    if pattern.contains('\n') {
        return Some(ConfigDiagnostic::new(
            format!("{subject} contains a newline character; strip patterns must be single-line."),
            "lihaaf matches strip patterns against one line of rustc's output at a time, so a \
             pattern holding a newline never matches.",
            "split the pattern into one entry per line.",
        ));
    }
    if !is_path_like(pattern) && !is_banner_shape(pattern) {
        return Some(
            ConfigDiagnostic::new(
                format!("{subject} is neither path-shaped nor banner-shaped."),
                "strip patterns remove environment noise — paths and known banner lines — \
                 from rustc's output; a pattern of any other shape could remove a diagnostic \
                 line and hide a change from the snapshot.",
                "write a pattern that contains '/' or '\\', or starts with a $X placeholder \
                 token (X an ASCII uppercase letter, as in '$DIR/x'), or one of the banner \
                 shapes in section 6.6 of the specification; or remove the entry.",
            )
            .note(
                "a pattern starting with '$' needs an ASCII uppercase letter right after it, \
                 whatever follows ('$lowercase/path' is rejected), and a bare placeholder \
                 pattern is the whole token: '$DIR-', '$RUST.', and '$A!' are rejected, while \
                 '$DIR/x' is accepted as a path.",
            ),
        );
    }
    None
}

/// Promote raw substitution entries into validated [`Substitution`].
/// Returns a `ConfigInvalid` outcome if any entry is missing `from`
/// or `to`; otherwise passes the typed list through (validation of
/// `from` shape and `to` no-newline lives in
/// [`validate_extra_substitutions`]).
fn finalize_substitutions(
    suite_label: &str,
    raw: Vec<RawSubstitution>,
) -> Result<Vec<Substitution>, Error> {
    let mut out = Vec::with_capacity(raw.len());
    for (i, entry) in raw.into_iter().enumerate() {
        let label = || format!("{suite_label}.extra_substitutions[{i}]");
        let from = entry
            .from
            .ok_or_else(|| missing_substitution_key(&label(), "from").into_error())?;
        let to = entry
            .to
            .ok_or_else(|| missing_substitution_key(&label(), "to").into_error())?;
        out.push(Substitution { from, to });
    }
    Ok(out)
}

/// Validate the `dylib_crate` value after the empty-string check: it must
/// be one package name (see [`validate_dylib_crate_for_serde`]). Whether a
/// workspace member has that name is checked once Cargo describes the
/// workspace, before anything is built.
///
/// Factored out so it can be unit-tested directly — the TOML decoder already
/// rejects NUL bytes before `parse` sees them, but programmatic construction
/// paths can still reach this validator.
fn validate_dylib_crate(dylib_crate: &str) -> Result<(), Error> {
    validate_dylib_crate_for_serde(dylib_crate)
        .map_err(|message| Error::Session(Outcome::ConfigInvalid { message }))
}

/// [`validate_dylib_crate`]'s rule and message: `dylib_crate` is one
/// package name — ASCII letters, digits, `-`, and `_`, starting with a
/// letter or `_`, the names `extern_crates` entries use — and nothing
/// else: no `@<version>` (lihaaf builds the one workspace member of that
/// name, whose version is its own), no package id spec, nothing Cargo
/// could read as another `-p` argument.
fn validate_dylib_crate_for_serde(dylib_crate: &str) -> Result<(), String> {
    let shown = dylib_crate.escape_debug();
    let problem = if dylib_crate.contains('\0') {
        "contains a NUL byte".to_string()
    } else if dylib_crate.contains('@') {
        format!("\"{shown}\" carries a version")
    } else if let Err(reason) = CrateSpec::parse(dylib_crate) {
        format!("\"{shown}\" is not a package name: {reason}")
    } else {
        return Ok(());
    };
    Err(crate::error::ConfigDiagnostic::new(
        format!("[package.metadata.lihaaf].dylib_crate {problem}."),
        "lihaaf builds the workspace member with exactly this package name as the dylib \
         (`cargo rustc -p <dylib_crate>`), and fixtures receive that one build.",
        "set dylib_crate to the `name` in the [package] table of the crate to build, such as \
         \"consumer\" — the same name extern_crates starts with.",
    )
    .message())
}

/// One `extern_crates` / `dev_deps` entry, parsed: a crate name with an
/// optional `@<version>` selector (`"rand_core"`, `"rand_core@0.6"`).
///
/// The selector picks one of several versions of a crate in a suite's
/// build graph; without one, an entry that matches several versions is
/// rejected rather than resolved by a guess.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CrateSpec {
    /// The name as written (dashes kept).
    pub(crate) name: String,
    /// The `@<version>` part, if any.
    pub(crate) version: Option<VersionSelector>,
}

impl CrateSpec {
    /// Parse `name` or `name@version`.
    ///
    /// The name must be ASCII letters, digits, `-`, or `_`, starting with
    /// a letter or `_` — the characters Cargo package and library names
    /// use. The version is `MAJOR`, `MAJOR.MINOR`, `MAJOR.MINOR.PATCH`, or
    /// `MAJOR.MINOR.PATCH-PRE`, matched the way Cargo matches a partial
    /// version in a package id spec.
    ///
    /// # Errors
    ///
    /// A human-readable reason when `entry` has neither shape.
    pub(crate) fn parse(entry: &str) -> Result<Self, String> {
        let (name, version) = match entry.split_once('@') {
            Some((name, version)) => (name, Some(version)),
            None => (entry, None),
        };
        let Some(first) = name.bytes().next() else {
            return Err("the crate name is empty".to_string());
        };
        if !(first.is_ascii_alphabetic() || first == b'_') {
            return Err(format!(
                "the crate name `{name}` must start with an ASCII letter or `_`"
            ));
        }
        if !name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
        {
            return Err(format!(
                "the crate name `{name}` may contain only ASCII letters, digits, `-`, and `_`"
            ));
        }
        let version = version.map(VersionSelector::parse).transpose()?;
        Ok(Self {
            name: name.to_string(),
            version,
        })
    }

    /// The name in rustc's spelling (`-` replaced by `_`).
    pub(crate) fn crate_name(&self) -> String {
        self.name.replace('-', "_")
    }
}

/// A partial semantic version from a `name@version` entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct VersionSelector {
    major: u64,
    minor: Option<u64>,
    patch: Option<u64>,
    pre: Option<String>,
}

impl VersionSelector {
    fn parse(text: &str) -> Result<Self, String> {
        let shape = "the version after `@` must be MAJOR, MAJOR.MINOR, MAJOR.MINOR.PATCH, or \
                     MAJOR.MINOR.PATCH-PRE";
        let (core, pre) = match text.split_once('-') {
            Some((core, pre)) => (core, Some(pre)),
            None => (text, None),
        };
        let mut numbers = Vec::new();
        for part in core.split('.') {
            if part.is_empty() || !part.bytes().all(|b| b.is_ascii_digit()) {
                return Err(format!("{shape}; `{text}` is not"));
            }
            numbers.push(
                part.parse::<u64>()
                    .map_err(|_| format!("{shape}; `{part}` in `{text}` is too large"))?,
            );
        }
        if numbers.len() > 3 {
            return Err(format!("{shape}; `{text}` is not"));
        }
        if let Some(pre) = pre {
            let valid = numbers.len() == 3
                && !pre.is_empty()
                && pre
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'-');
            if !valid {
                return Err(format!("{shape}; `{text}` is not"));
            }
        }
        Ok(Self {
            major: numbers[0],
            minor: numbers.get(1).copied(),
            patch: numbers.get(2).copied(),
            pre: pre.map(str::to_string),
        })
    }

    /// True when `version` (a full `MAJOR.MINOR.PATCH[-PRE][+BUILD]`, as
    /// in a Cargo package id) matches this selector. Every component the
    /// selector names must be equal; build metadata is ignored; and, as
    /// in Cargo's package id specs, a pre-release version only matches a
    /// selector that names its pre-release.
    pub(crate) fn matches(&self, version: &str) -> bool {
        let version = version.split('+').next().unwrap_or(version);
        let (core, pre) = match version.split_once('-') {
            Some((core, pre)) => (core, Some(pre)),
            None => (version, None),
        };
        let mut parts = core.split('.').map(|part| part.parse::<u64>().ok());
        let (Some(Some(major)), Some(Some(minor)), Some(Some(patch)), None) =
            (parts.next(), parts.next(), parts.next(), parts.next())
        else {
            return false;
        };
        if pre.is_some() && self.pre.is_none() {
            return false;
        }
        self.major == major
            && self.minor.is_none_or(|m| m == minor)
            && self.patch.is_none_or(|p| p == patch)
            && self.pre.as_deref().is_none_or(|p| Some(p) == pre)
    }
}

impl std::fmt::Display for VersionSelector {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.major)?;
        if let Some(minor) = self.minor {
            write!(f, ".{minor}")?;
        }
        if let Some(patch) = self.patch {
            write!(f, ".{patch}")?;
        }
        if let Some(pre) = &self.pre {
            write!(f, "-{pre}")?;
        }
        Ok(())
    }
}

/// Validate the shape of every `extern_crates[1..]` and `dev_deps` entry.
/// `extern_crates[0]` is checked separately (it must equal `dylib_crate`).
fn validate_crate_entries(
    suite_label: &str,
    extern_crates: &[String],
    dev_deps: &[String],
) -> Result<(), Error> {
    let entries = extern_crates
        .iter()
        .skip(1)
        .map(|entry| ("extern_crates", entry))
        .chain(dev_deps.iter().map(|entry| ("dev_deps", entry)));
    for (key, entry) in entries {
        if let Err(reason) = CrateSpec::parse(entry) {
            return Err(crate::dylib::crate_entry_error(
                suite_label,
                key,
                entry,
                &reason,
            ));
        }
    }
    Ok(())
}

fn validate_unique_suite_names(suites: &[Suite]) -> Result<(), Error> {
    let mut seen: BTreeSet<&str> = BTreeSet::new();
    for s in suites {
        if !seen.insert(s.name.as_str()) {
            return Err(ConfigDiagnostic::new(
                format!("duplicate suite name \"{}\".", s.name),
                "suite names are how the CLI selects which suite to run.",
                "rename one of the suites; every suite needs its own name.",
            )
            .into_error());
        }
    }
    Ok(())
}

fn validate_disjoint_fixture_dirs(manifest_path: &Path, suites: &[Suite]) -> Result<(), Error> {
    // O(N²) in the number of (suite, dir) pairs; acceptable because
    // suites are small (single-digit) and fixture_dirs per suite are
    // also small. Compare lexical keys resolved against the manifest
    // root, not raw strings: `tests/foo`, `./tests/foo`, and
    // `/crate/tests/foo` all point at the same snapshot siblings and
    // must not be accepted in different suites. `..` is kept as written:
    // after a symbolic link it climbs from the link's target, so folding
    // it here could equate different directories. Directories that are
    // the same on disk — through `..`, a symbolic link, or another
    // spelling — are found when the session resolves them.
    let crate_root = derive_manifest_root(manifest_path);
    let mut seen: Vec<(&str, PathBuf, PathBuf)> = Vec::new();
    for suite in suites {
        for dir in &suite.fixture_dirs {
            let key = fixture_dir_key(&crate_root, dir);
            for (other_suite, other_dir, other_key) in &seen {
                if *other_key == key {
                    return Err(ConfigDiagnostic::new(
                        format!(
                            "fixture_dirs path \"{}\" in suite \"{}\" resolves to the same \
                             directory as \"{}\" in suite \"{other_suite}\".",
                            dir.display(),
                            suite.name,
                            other_dir.display()
                        ),
                        "snapshot files (.stderr) live next to the .rs fixtures; two suites \
                         sharing a directory would write conflicting snapshots.",
                        "give each suite its own fixture directories.",
                    )
                    .into_error());
                }
            }
            seen.push((suite.name.as_str(), dir.clone(), key));
        }
    }
    Ok(())
}

fn derive_manifest_root(manifest_path: &Path) -> PathBuf {
    match manifest_path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent.to_path_buf(),
        _ => PathBuf::from("."),
    }
}

fn fixture_dir_key(crate_root: &Path, dir: &Path) -> PathBuf {
    let joined = if dir.is_absolute() {
        dir.to_path_buf()
    } else {
        crate_root.join(dir)
    };
    lexical_normalize(&joined)
}

fn lexical_normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir
            | Component::Normal(_)
            | Component::RootDir
            | Component::Prefix(_) => {
                out.push(component.as_os_str());
            }
        }
    }
    if out.as_os_str().is_empty() {
        PathBuf::from(".")
    } else {
        out
    }
}

/// `CONFIG_INVALID` for a top-level key: `[package.metadata.lihaaf].<key>
/// must be <expected>.`, then why (`why`, without its final period) and
/// the fix.
fn invalid_key(key: &str, expected: &str, why: &str, fix: &str) -> Error {
    ConfigDiagnostic::new(
        format!("[package.metadata.lihaaf].{key} must be {expected}."),
        format!("{why}."),
        fix,
    )
    .into_error()
}

/// The diagnostic for a manifest without `[package.metadata.lihaaf]`.
fn missing_metadata() -> ConfigDiagnostic {
    ConfigDiagnostic::new(
        "lihaaf needs `[package.metadata.lihaaf]` to know what to build.",
        "the table names the crate lihaaf builds (`dylib_crate`) and the crates fixtures \
         receive (`extern_crates`).",
        "add the table to your Cargo.toml; the lihaaf README lists the minimum required keys.",
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse_str(toml_text: &str) -> Result<Config, Error> {
        parse(toml_text, Path::new("Cargo.toml"))
    }

    fn unwrap_invalid(err: Error) -> String {
        match err {
            Error::Session(Outcome::ConfigInvalid { message }) => message,
            other => panic!("expected ConfigInvalid, got {other:?}"),
        }
    }

    /// The entries of a suite's `features`, as written.
    fn feature_names(features: &[Feature]) -> Vec<&str> {
        features.iter().map(Feature::as_str).collect()
    }

    /// Parse `toml`, assert it produces a `ConfigInvalid` outcome, and
    /// assert the rendered error message contains every entry in
    /// `expected_substrings`. Used by the cluster of negative-path tests
    /// below that all assert "this invalid TOML produces an error message
    /// naming these specific identifiers".
    fn assert_parse_rejects_with(toml: &str, expected_substrings: &[&str]) {
        let err = parse_str(toml).unwrap_err();
        let msg = unwrap_invalid(err);
        for expected in expected_substrings {
            assert!(
                msg.contains(expected),
                "error message `{msg}` did not contain expected substring `{expected}`",
            );
        }
    }

    #[test]
    fn missing_table_is_session_outcome_with_exact_message() {
        assert_parse_rejects_with(
            r#"
            [package]
            name = "x"
            version = "0.1.0"
        "#,
            &["`[package.metadata.lihaaf]`", "minimum required keys"],
        );
    }

    #[test]
    fn missing_dylib_crate_is_invalid() {
        assert_parse_rejects_with(
            r#"
            [package.metadata.lihaaf]
            extern_crates = ["foo"]
        "#,
            &["dylib_crate"],
        );
    }

    #[test]
    fn extern_crates_first_must_equal_dylib() {
        assert_parse_rejects_with(
            r#"
            [package.metadata.lihaaf]
            dylib_crate = "consumer"
            extern_crates = ["other"]
        "#,
            &["extern_crates[0]"],
        );
    }

    #[test]
    fn defaults_apply_to_optional_keys_and_yield_one_default_suite() {
        let cfg = parse_str(
            r#"
            [package.metadata.lihaaf]
            dylib_crate = "consumer"
            extern_crates = ["consumer"]
        "#,
        )
        .unwrap();
        assert_eq!(cfg.dylib_crate, "consumer");
        assert_eq!(cfg.suites.len(), 1);
        let s = &cfg.suites[0];
        assert!(s.is_default());
        assert_eq!(s.name, DEFAULT_SUITE_NAME);
        assert_eq!(s.edition, "2021");
        assert_eq!(s.compile_fail_marker, "compile_fail");
        assert_eq!(s.fixture_timeout_secs, 90);
        assert_eq!(s.per_fixture_memory_mb, 1024);
        assert_eq!(s.fixture_dirs.len(), 2);
        assert!(s.features.is_empty());
        assert!(s.dev_deps.is_empty());
    }

    #[test]
    fn edition_must_be_in_allowed_set() {
        assert_parse_rejects_with(
            r#"
            [package.metadata.lihaaf]
            dylib_crate = "consumer"
            extern_crates = ["consumer"]
            edition = "2026"
        "#,
            &["edition", "2024"],
        );
    }

    #[test]
    fn zero_timeout_is_invalid() {
        assert_parse_rejects_with(
            r#"
            [package.metadata.lihaaf]
            dylib_crate = "consumer"
            extern_crates = ["consumer"]
            fixture_timeout_secs = 0
        "#,
            &["fixture_timeout_secs"],
        );
    }

    #[test]
    fn zero_memory_ceiling_is_invalid() {
        assert_parse_rejects_with(
            r#"
            [package.metadata.lihaaf]
            dylib_crate = "consumer"
            extern_crates = ["consumer"]
            per_fixture_memory_mb = 0
        "#,
            &["per_fixture_memory_mb"],
        );
    }

    #[test]
    fn raw_metadata_is_preserved_verbatim() {
        let cfg = parse_str(
            r#"
            [package.metadata.lihaaf]
            dylib_crate = "consumer"
            extern_crates = ["consumer", "consumer-macros"]
            features = ["testing"]
            dev_deps = ["serde", "serde_json"]
        "#,
        )
        .unwrap();
        // The raw metadata is what the manifest will snapshot. It must
        // include every key the user typed, even those also mapped into
        // typed fields above.
        let table = cfg.raw_metadata.as_table().unwrap();
        assert!(table.contains_key("dylib_crate"));
        assert!(table.contains_key("extern_crates"));
        assert!(table.contains_key("features"));
        assert!(table.contains_key("dev_deps"));
    }

    // ---- Multi-suite parsing ----

    #[test]
    fn named_suite_inherits_unspecified_keys_from_default() {
        let cfg = parse_str(
            r#"
            [package.metadata.lihaaf]
            dylib_crate = "consumer"
            extern_crates = ["consumer", "consumer-macros"]
            edition = "2024"
            dev_deps = ["serde"]
            compile_fail_marker = "compile_fail"
            fixture_timeout_secs = 120
            per_fixture_memory_mb = 2048
            allow_lints = ["dead_code"]

            [[package.metadata.lihaaf.suite]]
            name = "spatial"
            features = ["spatial"]
            fixture_dirs = ["tests/lihaaf/compile_pass_spatial"]
        "#,
        )
        .unwrap();
        assert_eq!(cfg.suites.len(), 2);
        let spatial = &cfg.suites[1];
        assert_eq!(spatial.name, "spatial");
        assert_eq!(feature_names(&spatial.features), ["spatial"]);
        assert_eq!(spatial.edition, "2024");
        assert_eq!(spatial.dev_deps, vec!["serde".to_string()]);
        assert_eq!(spatial.compile_fail_marker, "compile_fail");
        assert_eq!(spatial.fixture_timeout_secs, 120);
        assert_eq!(spatial.per_fixture_memory_mb, 2048);
        assert_eq!(
            spatial.extern_crates,
            vec!["consumer".to_string(), "consumer-macros".to_string()]
        );
        // allow_lints inherits from the default suite when omitted on a
        // named suite — same precedent as dev_deps (config.rs:461-463).
        assert_eq!(spatial.allow_lints, vec!["dead_code".to_string()]);
    }

    #[test]
    fn named_suite_features_do_not_inherit_from_default() {
        // Explicit-replacement rule: a named suite that omits `features`
        // gets `[]`, not the default suite's features. Documented in
        // `Suite::features` rustdoc.
        let cfg = parse_str(
            r#"
            [package.metadata.lihaaf]
            dylib_crate = "consumer"
            extern_crates = ["consumer"]
            features = ["testing"]

            [[package.metadata.lihaaf.suite]]
            name = "isolated"
            fixture_dirs = ["tests/lihaaf/iso"]
        "#,
        )
        .unwrap();
        assert_eq!(feature_names(&cfg.suites[0].features), ["testing"]);
        assert!(cfg.suites[1].features.is_empty());
    }

    #[test]
    fn config_keep_foreign_span_bodies_defaults_false() {
        let cfg = parse_str(
            r#"
            [package.metadata.lihaaf]
            dylib_crate = "consumer"
            extern_crates = ["consumer"]
        "#,
        )
        .unwrap();
        assert!(!cfg.suites[0].keep_foreign_span_bodies);
    }

    #[test]
    fn config_keep_foreign_span_bodies_parses_true() {
        let cfg = parse_str(
            r#"
            [package.metadata.lihaaf]
            dylib_crate = "consumer"
            extern_crates = ["consumer"]
            keep_foreign_span_bodies = true
        "#,
        )
        .unwrap();
        assert!(cfg.suites[0].keep_foreign_span_bodies);
    }

    #[test]
    fn config_keep_foreign_span_bodies_does_not_inherit_on_named_suite() {
        let cfg = parse_str(
            r#"
            [package.metadata.lihaaf]
            dylib_crate = "consumer"
            extern_crates = ["consumer"]
            keep_foreign_span_bodies = true

            [[package.metadata.lihaaf.suite]]
            name = "spatial"
            fixture_dirs = ["tests/lihaaf/spatial"]
        "#,
        )
        .unwrap();
        assert!(cfg.suites[0].keep_foreign_span_bodies);
        assert!(
            !cfg.suites[1].keep_foreign_span_bodies,
            "named suite must NOT inherit; REPLACE scope resolves to false",
        );
    }

    #[test]
    fn config_keep_foreign_span_bodies_non_boolean_is_invalid() {
        assert_parse_rejects_with(
            r#"
            [package.metadata.lihaaf]
            dylib_crate = "consumer"
            extern_crates = ["consumer"]
            keep_foreign_span_bodies = "yes"
        "#,
            &[],
        );
    }

    #[test]
    fn serde_deserialize_suite_defaults_keep_foreign_span_bodies_false() {
        let v = serde_json::json!({
            "dylib_crate": "consumer",
            "raw_metadata": {},
            "suites": [{
                "name": "default",
                "extern_crates": ["consumer"],
                "fixture_dirs": ["tests/lihaaf/compile_fail"],
                "features": [],
                "edition": "2021",
                "dev_deps": [],
                "compile_fail_marker": "compile_fail",
                "fixture_timeout_secs": 90,
                "per_fixture_memory_mb": 1024,
                "allow_lints": [],
                "extra_substitutions": [],
                "strip_lines": [],
                "strip_line_prefixes": []
            }]
        });
        let cfg: Config =
            serde_json::from_value(v).expect("Suite must deserialize with the key omitted");
        assert!(!cfg.suites[0].keep_foreign_span_bodies);
    }

    #[test]
    fn serde_deserialize_suite_rejects_non_boolean_keep_foreign_span_bodies() {
        let v = serde_json::json!({
            "dylib_crate": "consumer",
            "raw_metadata": {},
            "suites": [{
                "name": "default",
                "extern_crates": ["consumer"],
                "fixture_dirs": ["tests/lihaaf/compile_fail"],
                "features": [],
                "edition": "2021",
                "dev_deps": [],
                "compile_fail_marker": "compile_fail",
                "fixture_timeout_secs": 90,
                "per_fixture_memory_mb": 1024,
                "allow_lints": [],
                "extra_substitutions": [],
                "strip_lines": [],
                "strip_line_prefixes": [],
                "keep_foreign_span_bodies": "yes"
            }]
        });
        let result: Result<Config, _> = serde_json::from_value(v);
        assert!(
            result.is_err(),
            "present non-boolean must fail typed decode"
        );
    }

    #[test]
    fn named_suite_can_override_features() {
        let cfg = parse_str(
            r#"
            [package.metadata.lihaaf]
            dylib_crate = "consumer"
            extern_crates = ["consumer"]
            features = ["testing"]

            [[package.metadata.lihaaf.suite]]
            name = "spatial"
            features = ["spatial"]
            fixture_dirs = ["tests/lihaaf/compile_pass_spatial"]
        "#,
        )
        .unwrap();
        assert_eq!(feature_names(&cfg.suites[1].features), ["spatial"]);
    }

    #[test]
    fn named_suite_dylib_crate_is_rejected() {
        assert_parse_rejects_with(
            r#"
            [package.metadata.lihaaf]
            dylib_crate = "consumer"
            extern_crates = ["consumer"]

            [[package.metadata.lihaaf.suite]]
            name = "spatial"
            dylib_crate = "other"
            fixture_dirs = ["tests/lihaaf/spatial"]
        "#,
            &["dylib_crate", "not a per-suite key"],
        );
    }

    #[test]
    fn named_suite_default_is_reserved() {
        assert_parse_rejects_with(
            r#"
            [package.metadata.lihaaf]
            dylib_crate = "consumer"
            extern_crates = ["consumer"]

            [[package.metadata.lihaaf.suite]]
            name = "default"
            fixture_dirs = ["tests/lihaaf/default_extra"]
        "#,
            &["\"default\"", "reserved"],
        );
    }

    #[test]
    fn named_suite_missing_name_is_rejected() {
        assert_parse_rejects_with(
            r#"
            [package.metadata.lihaaf]
            dylib_crate = "consumer"
            extern_crates = ["consumer"]

            [[package.metadata.lihaaf.suite]]
            fixture_dirs = ["tests/lihaaf/x"]
        "#,
            &["entry #0", "name"],
        );
    }

    #[test]
    fn named_suite_invalid_chars_in_name_rejected() {
        assert_parse_rejects_with(
            r#"
            [package.metadata.lihaaf]
            dylib_crate = "consumer"
            extern_crates = ["consumer"]

            [[package.metadata.lihaaf.suite]]
            name = "with space"
            fixture_dirs = ["tests/lihaaf/space"]
        "#,
            &["ASCII alphanumeric"],
        );
    }

    /// Each configuration error with a fix: the message carries the `Fix:`
    /// line, and the configuration with that fix applied parses.
    #[test]
    fn configuration_fixes_validate_when_followed() {
        let table =
            |body: &str| format!("[package.metadata.lihaaf]\ndylib_crate = \"consumer\"\n{body}");
        let cases = [
            // (broken, fix line, the same configuration fixed)
            (
                "extern_crates = []\n",
                "Fix: start the list with \"consumer\".",
                "extern_crates = [\"consumer\"]\n",
            ),
            (
                "extern_crates = [\"other\"]\n",
                "Fix: start the list with \"consumer\".",
                "extern_crates = [\"consumer\", \"other\"]\n",
            ),
            (
                "extern_crates = [\"consumer\"]\n[[package.metadata.lihaaf.suite]]\nname = \"n\"\n\
                 fixture_dirs = [\"x\"]\nextern_crates = []\n",
                "Fix: start the list with \"consumer\".",
                "extern_crates = [\"consumer\"]\n[[package.metadata.lihaaf.suite]]\nname = \"n\"\n\
                 fixture_dirs = [\"x\"]\nextern_crates = [\"consumer\"]\n",
            ),
            (
                "extern_crates = [\"consumer\"]\n[[package.metadata.lihaaf.suite]]\nname = \"n\"\n\
                 fixture_dirs = [\"x\"]\nextern_crates = [\"other\"]\n",
                "Fix: start the list with \"consumer\".",
                "extern_crates = [\"consumer\"]\n[[package.metadata.lihaaf.suite]]\nname = \"n\"\n\
                 fixture_dirs = [\"x\"]\nextern_crates = [\"consumer\", \"other\"]\n",
            ),
            (
                "extern_crates = [\"consumer\"]\n[[package.metadata.lihaaf.suite]]\nname = \"n\"\n",
                "Fix: list the suite's fixture directories, or remove the suite.",
                "extern_crates = [\"consumer\"]\n[[package.metadata.lihaaf.suite]]\nname = \"n\"\n\
                 fixture_dirs = [\"x\"]\n",
            ),
            (
                "extern_crates = [\"consumer\"]\n[[package.metadata.lihaaf.suite]]\nname = \"n\"\n\
                 fixture_dirs = []\n",
                "Fix: list the suite's fixture directories, or remove the suite.",
                "extern_crates = [\"consumer\"]\n",
            ),
            (
                "extern_crates = [\"consumer\"]\nbuild_targets = [\"tests\"]\n",
                "Fix: list the [dev-dependencies] its fixtures use in dev_deps, or remove \
                 build_targets from the suite.",
                "extern_crates = [\"consumer\"]\nbuild_targets = [\"tests\"]\ndev_deps = [\"helper\"]\n",
            ),
            (
                "extern_crates = [\"consumer\"]\nbuild_targets = [\"tests\"]\n",
                "or remove build_targets from the suite",
                "extern_crates = [\"consumer\"]\n",
            ),
        ];
        for (broken, fix, fixed) in cases {
            let message = unwrap_invalid(parse_str(&table(broken)).unwrap_err());
            assert!(message.contains(fix), "{broken}\n{message}");
            parse_str(&table(fixed)).unwrap_or_else(|e| panic!("{fixed}: {e}"));
        }
    }

    #[test]
    fn named_suite_missing_fixture_dirs_is_rejected() {
        assert_parse_rejects_with(
            r#"
            [package.metadata.lihaaf]
            dylib_crate = "consumer"
            extern_crates = ["consumer"]

            [[package.metadata.lihaaf.suite]]
            name = "spatial"
            features = ["spatial"]
        "#,
            &["fixture_dirs", "required"],
        );
    }

    #[test]
    fn named_suite_empty_fixture_dirs_is_rejected() {
        assert_parse_rejects_with(
            r#"
            [package.metadata.lihaaf]
            dylib_crate = "consumer"
            extern_crates = ["consumer"]

            [[package.metadata.lihaaf.suite]]
            name = "spatial"
            fixture_dirs = []
        "#,
            &["empty array"],
        );
    }

    #[test]
    fn duplicate_suite_names_rejected() {
        assert_parse_rejects_with(
            r#"
            [package.metadata.lihaaf]
            dylib_crate = "consumer"
            extern_crates = ["consumer"]

            [[package.metadata.lihaaf.suite]]
            name = "spatial"
            fixture_dirs = ["tests/lihaaf/a"]

            [[package.metadata.lihaaf.suite]]
            name = "spatial"
            fixture_dirs = ["tests/lihaaf/b"]
        "#,
            &["duplicate suite name", "\"spatial\""],
        );
    }

    #[test]
    fn fixture_dirs_must_be_disjoint_across_suites() {
        assert_parse_rejects_with(
            r#"
            [package.metadata.lihaaf]
            dylib_crate = "consumer"
            extern_crates = ["consumer"]
            fixture_dirs = ["tests/lihaaf/shared"]

            [[package.metadata.lihaaf.suite]]
            name = "spatial"
            fixture_dirs = ["tests/lihaaf/shared"]
        "#,
            &["shared", "default", "spatial"],
        );
    }

    #[test]
    fn fixture_dirs_must_be_disjoint_after_dot_normalization() {
        assert_parse_rejects_with(
            r#"
            [package.metadata.lihaaf]
            dylib_crate = "consumer"
            extern_crates = ["consumer"]
            fixture_dirs = ["tests/lihaaf/shared"]

            [[package.metadata.lihaaf.suite]]
            name = "spatial"
            fixture_dirs = ["./tests/lihaaf/shared"]
        "#,
            &["resolves to the same directory", "default", "spatial"],
        );
    }

    /// An empty marker is a substring of every directory name, so every
    /// fixture silently became compile_fail; a marker holding a path
    /// separator matches no directory name, so every fixture silently
    /// became compile_pass.
    #[test]
    fn compile_fail_marker_must_be_a_nonempty_name_fragment() {
        for (marker, problem) in [
            ("", "must not be empty"),
            ("compile/fail", "path separator"),
            ("compile\\\\fail", "path separator"),
        ] {
            assert_parse_rejects_with(
                &format!(
                    r#"
            [package.metadata.lihaaf]
            dylib_crate = "consumer"
            extern_crates = ["consumer"]
            compile_fail_marker = "{marker}"
        "#
                ),
                &["compile_fail_marker", problem, "Fix:"],
            );
            assert_parse_rejects_with(
                &format!(
                    r#"
            [package.metadata.lihaaf]
            dylib_crate = "consumer"
            extern_crates = ["consumer"]

            [[package.metadata.lihaaf.suite]]
            name = "spatial"
            fixture_dirs = ["tests/spatial"]
            compile_fail_marker = "{marker}"
        "#
                ),
                &["suite \"spatial\"", "compile_fail_marker", problem],
            );
        }
        let ok = parse_str(
            r#"
            [package.metadata.lihaaf]
            dylib_crate = "consumer"
            extern_crates = ["consumer"]
            compile_fail_marker = "fail"
        "#,
        )
        .unwrap();
        assert_eq!(ok.suites[0].compile_fail_marker, "fail");
    }

    /// On a case-insensitive filesystem `target/lihaaf-build-Spatial` and
    /// `target/lihaaf-build-spatial` (and the manifests and dependency
    /// directories) are one path, so the two suites would share them.
    #[test]
    fn suite_names_must_differ_in_more_than_letter_case() {
        assert_parse_rejects_with(
            r#"
            [package.metadata.lihaaf]
            dylib_crate = "consumer"
            extern_crates = ["consumer"]

            [[package.metadata.lihaaf.suite]]
            name = "Spatial"
            fixture_dirs = ["tests/a"]

            [[package.metadata.lihaaf.suite]]
            name = "spatial"
            fixture_dirs = ["tests/b"]
        "#,
            &["\"Spatial\"", "\"spatial\"", "letter case", "Fix:"],
        );
        // `Default` does not share a directory with the default suite,
        // whose names carry no suffix.
        let config = parse_str(
            r#"
            [package.metadata.lihaaf]
            dylib_crate = "consumer"
            extern_crates = ["consumer"]

            [[package.metadata.lihaaf.suite]]
            name = "Default"
            fixture_dirs = ["tests/a"]

            [[package.metadata.lihaaf.suite]]
            name = "spatial2"
            fixture_dirs = ["tests/b"]
        "#,
        )
        .unwrap();
        assert_eq!(config.suites.len(), 3);
    }

    /// `..` after a symbolic link climbs from the link's target, so folding
    /// it lexically could equate two different directories; the session
    /// compares directories by what they resolve to instead.
    #[test]
    fn fixture_dirs_with_parent_components_are_not_equated_lexically() {
        let config = parse_str(
            r#"
            [package.metadata.lihaaf]
            dylib_crate = "consumer"
            extern_crates = ["consumer"]
            fixture_dirs = ["tests/shared"]

            [[package.metadata.lihaaf.suite]]
            name = "spatial"
            fixture_dirs = ["tests/link/../shared"]
        "#,
        )
        .unwrap();
        assert_eq!(config.suites.len(), 2);
    }

    #[test]
    fn fixture_dirs_must_be_disjoint_after_absolute_resolution() {
        let root = std::env::current_dir().unwrap();
        let abs = root.join("tests/lihaaf/shared");
        let toml = format!(
            r#"
            [package.metadata.lihaaf]
            dylib_crate = "consumer"
            extern_crates = ["consumer"]
            fixture_dirs = ["tests/lihaaf/shared"]

            [[package.metadata.lihaaf.suite]]
            name = "spatial"
            fixture_dirs = ['{}']
        "#,
            abs.display()
        );
        let err = parse(&toml, &root.join("Cargo.toml")).unwrap_err();
        let msg = unwrap_invalid(err);
        assert!(msg.contains("resolves to the same directory"));
        assert!(msg.contains("default"));
        assert!(msg.contains("spatial"));
    }

    #[test]
    fn fixture_dirs_must_be_disjoint_between_two_named_suites() {
        assert_parse_rejects_with(
            r#"
            [package.metadata.lihaaf]
            dylib_crate = "consumer"
            extern_crates = ["consumer"]

            [[package.metadata.lihaaf.suite]]
            name = "alpha"
            fixture_dirs = ["tests/lihaaf/x"]

            [[package.metadata.lihaaf.suite]]
            name = "beta"
            fixture_dirs = ["tests/lihaaf/x"]
        "#,
            &["alpha", "beta"],
        );
    }

    #[test]
    fn declared_suite_order_is_preserved() {
        let cfg = parse_str(
            r#"
            [package.metadata.lihaaf]
            dylib_crate = "consumer"
            extern_crates = ["consumer"]

            [[package.metadata.lihaaf.suite]]
            name = "second"
            fixture_dirs = ["tests/lihaaf/b"]

            [[package.metadata.lihaaf.suite]]
            name = "first"
            fixture_dirs = ["tests/lihaaf/a"]
        "#,
        )
        .unwrap();
        assert_eq!(cfg.suites[0].name, DEFAULT_SUITE_NAME);
        assert_eq!(cfg.suites[1].name, "second");
        assert_eq!(cfg.suites[2].name, "first");
    }

    // ---- allow_lints tests ----

    #[test]
    fn allow_lints_default_is_empty() {
        let cfg = parse_str(
            r#"
            [package.metadata.lihaaf]
            dylib_crate = "consumer"
            extern_crates = ["consumer"]
        "#,
        )
        .unwrap();
        assert!(
            cfg.suites[0].allow_lints.is_empty(),
            "allow_lints must default to an empty vec when the key is absent"
        );
    }

    #[test]
    fn allow_lints_accepts_simple_lint_names() {
        let cfg = parse_str(
            r#"
            [package.metadata.lihaaf]
            dylib_crate = "consumer"
            extern_crates = ["consumer"]
            allow_lints = ["unexpected_cfgs", "dead_code"]
        "#,
        )
        .unwrap();
        assert_eq!(
            cfg.suites[0].allow_lints,
            vec!["unexpected_cfgs".to_string(), "dead_code".to_string()]
        );
    }

    #[test]
    fn allow_lints_accepts_clippy_namespaced_lints() {
        // Confirms `::` is not rejected by structural validation — namespaced
        // lints are passed verbatim to rustc which accepts them when the
        // relevant tool is registered.
        let cfg = parse_str(
            r#"
            [package.metadata.lihaaf]
            dylib_crate = "consumer"
            extern_crates = ["consumer"]
            allow_lints = ["clippy::needless_collect"]
        "#,
        )
        .unwrap();
        assert_eq!(
            cfg.suites[0].allow_lints,
            vec!["clippy::needless_collect".to_string()]
        );
    }

    #[test]
    fn allow_lints_rejects_empty_string() {
        assert_parse_rejects_with(
            r#"
            [package.metadata.lihaaf]
            dylib_crate = "consumer"
            extern_crates = ["consumer"]
            allow_lints = [""]
        "#,
            &["allow_lints", "empty string"],
        );
    }

    #[test]
    fn allow_lints_rejects_leading_dash() {
        assert_parse_rejects_with(
            r#"
            [package.metadata.lihaaf]
            dylib_crate = "consumer"
            extern_crates = ["consumer"]
            allow_lints = ["-A unexpected_cfgs"]
        "#,
            &["allow_lints", "starts with `-`"],
        );
    }

    #[test]
    fn allow_lints_rejects_whitespace() {
        assert_parse_rejects_with(
            r#"
            [package.metadata.lihaaf]
            dylib_crate = "consumer"
            extern_crates = ["consumer"]
            allow_lints = ["dead code"]
        "#,
            &["allow_lints", "whitespace"],
        );
    }

    #[test]
    fn allow_lints_rejects_quote_and_backslash() {
        // Three parametric assertions: double-quote, single-quote, backslash.
        //
        // TOML encoding notes:
        //   - `'a"b'` is a TOML raw (single-quoted) string containing a
        //     literal double-quote → Rust string "a\"b".
        //   - `"a'b"` is a TOML basic (double-quoted) string containing a
        //     literal single-quote → Rust string "a'b".
        //   - `'a\b'` is a TOML raw string (no TOML escapes) containing a
        //     literal backslash → Rust string "a\\b".
        for (toml_value, bad_label) in &[
            (r#"'a"b'"#, r#"a"b"#), // double-quote via TOML raw string
            (r#""a'b""#, "a'b"),    // single-quote via TOML basic string
            (r#"'a\b'"#, r"a\b"),   // backslash via TOML raw string
        ] {
            let toml = format!(
                r#"
                [package.metadata.lihaaf]
                dylib_crate = "consumer"
                extern_crates = ["consumer"]
                allow_lints = [{toml_value}]
                "#,
            );
            let err = parse_str(&toml).unwrap_err();
            let msg = unwrap_invalid(err);
            assert!(
                msg.contains("allow_lints"),
                "error for entry `{bad_label}` did not mention `allow_lints`: {msg}"
            );
            assert!(
                msg.contains("whitespace"),
                "error for entry `{bad_label}` did not mention `whitespace`: {msg}"
            );
        }
    }

    /// rustc reads an argument starting with `@` as a file of further
    /// arguments; such an entry would pass flags instead of naming a lint.
    #[test]
    fn allow_lints_rejects_an_argument_file() {
        assert_parse_rejects_with(
            r#"
            [package.metadata.lihaaf]
            dylib_crate = "consumer"
            extern_crates = ["consumer"]
            allow_lints = ["@/tmp/flags"]
        "#,
            &[
                "default.allow_lints entry \"@/tmp/flags\" starts with `@`",
                "file of further compiler arguments",
                "Fix: ",
            ],
        );
    }

    /// Anything but a lint name is refused; unknown but well-formed names
    /// (rustc warns about those itself), tool lints, and hyphenated group
    /// names are kept.
    #[test]
    fn allow_lints_entries_must_be_lint_names() {
        for bad in [
            "dead_code=1",
            "a,b",
            "clippy:pedantic",
            "clippy::",
            "::x",
            "x/y",
            "d.c",
        ] {
            let err = validate_allow_lints("default", &[bad.to_string()]).unwrap_err();
            let msg = unwrap_invalid(err);
            assert!(msg.contains("is not a lint name"), "{bad:?}: {msg}");
            assert!(msg.contains("Fix: "), "{bad:?}: {msg}");
        }
        let good: Vec<String> = [
            "dead_code",
            "not_a_lint_rustc_knows",
            "clippy::needless_collect",
            "rustdoc::broken_intra_doc_links",
            "rust-2018-idioms",
            "UPPER",
        ]
        .iter()
        .map(|lint| lint.to_string())
        .collect();
        validate_allow_lints("default", &good).unwrap();
    }

    // ---- NUL-byte / argv-safety tests ----

    #[test]
    fn allow_lints_rejects_nul_byte() {
        // TOML's basic-string spec disallows control characters including NUL,
        // so the TOML decoder would reject a NUL in a TOML literal before the
        // validator sees it. We test the validator directly here — this covers
        // any programmatic path that constructs a Vec<String> without going
        // through TOML (e.g. tests that synthesise Config by hand).
        let lints = vec![format!("bad{}lint", '\u{0}')];
        let err = validate_allow_lints("default", &lints).unwrap_err();
        let msg = unwrap_invalid(err);
        assert!(
            msg.contains("allow_lints"),
            "error did not mention `allow_lints`: {msg}"
        );
        assert!(msg.contains("NUL"), "error did not mention `NUL`: {msg}");
    }

    #[test]
    fn features_rejects_nul_byte() {
        // Same TOML-bypass rationale as allow_lints_rejects_nul_byte above.
        let features = vec![format!("bad{}feat", '\u{0}')];
        let err = finalize_features("default", features).unwrap_err();
        let msg = unwrap_invalid(err);
        assert!(
            msg.starts_with("default.features entry \"bad\\0feat\" contains `\\0`"),
            "{msg}"
        );
        assert!(msg.contains("\nFix: "), "{msg}");
    }

    #[test]
    fn features_rejects_empty_string() {
        assert_parse_rejects_with(
            r#"
            [package.metadata.lihaaf]
            dylib_crate = "consumer"
            extern_crates = ["consumer"]
            features = [""]
        "#,
            &["default.features entry \"\" is empty", "Fix: "],
        );
    }

    /// Cargo splits `--features "a,b"` into two features, while fixtures
    /// used to get one `--cfg feature="a,b"` that matched neither: such an
    /// entry is refused, and the fix lists the entries to write instead.
    #[test]
    fn a_features_entry_listing_several_features_is_config_invalid() {
        for entry in ["a,b", "a b", "a, b", "a\tb", ",a,,b,"] {
            let err = finalize_features("default", vec![entry.to_string()]).unwrap_err();
            let msg = unwrap_invalid(err);
            assert!(msg.contains("lists several features"), "{entry:?}: {msg}");
            assert!(
                msg.contains("Fix: list each feature as its own entry: features = [\"a\", \"b\"]."),
                "{entry:?}: {msg}"
            );
        }
        // A named suite is named, and its entry is checked like the default
        // suite's.
        assert_parse_rejects_with(
            r#"
            [package.metadata.lihaaf]
            dylib_crate = "consumer"
            extern_crates = ["consumer"]

            [[package.metadata.lihaaf.suite]]
            name = "spatial"
            fixture_dirs = ["tests/spatial"]
            features = ["spatial,extra"]
        "#,
            &[
                "spatial.features entry \"spatial,extra\" lists several features",
                "features = [\"spatial\", \"extra\"]",
            ],
        );
    }

    /// Anything that is not one feature in a form `--features` accepts is
    /// refused with the reason.
    #[test]
    fn features_entries_must_be_cargo_feature_names() {
        for (entry, reason) in [
            ("dep:extra", "uses `dep:`"),
            ("a/b/c", "more than one `/`"),
            ("/x", "dependency name before its `/`"),
            ("?/x", "dependency name before its `/`"),
            ("x/", "names no feature after its `/`"),
            ("a\"b", "contains `\\\"`"),
            ("-a", "starts its feature name with `-`"),
            ("a@b", "contains `@`"),
            ("ser de/derive", "lists several features"),
        ] {
            let err = finalize_features("default", vec![entry.to_string()]).unwrap_err();
            let msg = unwrap_invalid(err);
            assert!(msg.contains(reason), "{entry:?}: {msg}");
            assert!(msg.contains("Fix: "), "{entry:?}: {msg}");
        }
    }

    /// Valid names and qualified forms are kept as written; what each one
    /// configures decides the fixture cfg and the staged build's argument.
    #[test]
    fn features_entries_keep_their_cargo_meaning() {
        let feature = |entry: &str| entry.parse::<Feature>().unwrap();
        for entry in ["testing", "a-b", "a+b", "v1.2", "_x", "1x", "ünï"] {
            let parsed = feature(entry);
            assert_eq!(parsed.as_str(), entry);
            assert_eq!(parsed.target("consumer"), FeatureTarget::Package(entry));
            assert_eq!(
                parsed.fixture_cfg("consumer"),
                Some(format!("feature=\"{entry}\""))
            );
            assert_eq!(
                parsed.qualified_for("consumer"),
                format!("consumer/{entry}")
            );
        }
        // The dylib package's own feature, qualified with its name.
        let own = feature("consumer/testing");
        assert_eq!(own.target("consumer"), FeatureTarget::Package("testing"));
        assert_eq!(
            own.fixture_cfg("consumer").as_deref(),
            Some("feature=\"testing\"")
        );
        assert_eq!(own.qualified_for("consumer"), "consumer/testing");
        // A dependency's feature: no fixture cfg, passed as written.
        let dependency = feature("serde/derive");
        assert_eq!(
            dependency.target("consumer"),
            FeatureTarget::Dependency {
                key: "serde",
                feature: "derive",
                weak: false
            }
        );
        assert_eq!(dependency.fixture_cfg("consumer"), None);
        assert_eq!(dependency.qualified_for("consumer"), "serde/derive");
        let weak = feature("serde?/std");
        assert_eq!(
            weak.target("consumer"),
            FeatureTarget::Dependency {
                key: "serde",
                feature: "std",
                weak: true
            }
        );
        assert_eq!(weak.fixture_cfg("consumer"), None);
        assert_eq!(weak.qualified_for("consumer"), "serde?/std");
        // `consumer?/x` is still a weak dependency form, never the
        // package's own feature.
        assert!(matches!(
            feature("consumer?/x").target("consumer"),
            FeatureTarget::Dependency { weak: true, .. }
        ));
    }

    /// Deserializing a suite validates its features like parsing does.
    #[test]
    fn features_are_validated_when_a_suite_is_deserialized() {
        let suite = |features: serde_json::Value| {
            serde_json::json!({
                "name": "default",
                "extern_crates": ["consumer"],
                "fixture_dirs": [],
                "features": features,
                "edition": "2021",
                "dev_deps": [],
                "compile_fail_marker": "compile_fail",
                "fixture_timeout_secs": 90,
                "per_fixture_memory_mb": 1024,
                "allow_lints": [],
                "extra_substitutions": [],
                "strip_lines": [],
                "strip_line_prefixes": []
            })
        };
        let error = serde_json::from_value::<Suite>(suite(serde_json::json!(["a,b"])))
            .unwrap_err()
            .to_string();
        assert!(error.contains("lists several features"), "{error}");
        let parsed =
            serde_json::from_value::<Suite>(suite(serde_json::json!(["serde/derive"]))).unwrap();
        assert_eq!(feature_names(&parsed.features), ["serde/derive"]);
        // And they serialize back as the strings they were written as.
        assert_eq!(
            serde_json::to_value(&parsed).unwrap()["features"],
            serde_json::json!(["serde/derive"])
        );
    }

    /// Every way `[package.metadata.lihaaf]` can be invalid is reported as
    /// `CONFIG_INVALID` with what is wrong, why it matters, and the fix.
    #[test]
    fn every_configuration_error_says_why_and_how_to_fix_it() {
        let manifest = |dylib: &str, externs: &str, extra: &str| {
            format!(
                "[package]\nname = \"consumer\"\nversion = \"0.1.0\"\n\n\
                 [package.metadata.lihaaf]\ndylib_crate = \"{dylib}\"\n\
                 extern_crates = {externs}\n{extra}"
            )
        };
        let top = |extra: &str| manifest("consumer", "[\"consumer\"]", extra);
        let suite = |body: &str| top(&format!("\n[[package.metadata.lihaaf.suite]]\n{body}"));
        let cases = [
            (
                "[package]\nname = \"consumer\"\n".to_string(),
                "needs `[package.metadata.lihaaf]`",
            ),
            (
                top("fixture_timeout_secs = \"soon\""),
                "could not be parsed",
            ),
            (manifest("", "[\"consumer\"]", ""), "dylib_crate must be"),
            (
                manifest("consumer@1", "[\"consumer@1\"]", ""),
                "carries a version",
            ),
            (manifest("consumer", "[]", ""), "extern_crates must be"),
            (
                manifest("consumer", "[\"other\"]", ""),
                "must equal dylib_crate",
            ),
            (top("dev_deps = [\"no pe\"]"), "is not a crate name"),
            (top("edition = \"2019\""), "is not in the allowed set"),
            (
                top("fixture_timeout_secs = 0"),
                "fixture_timeout_secs must be",
            ),
            (
                top("per_fixture_memory_mb = 0"),
                "per_fixture_memory_mb must be",
            ),
            (top("allow_lints = [\"@flags\"]"), "starts with `@`"),
            (top("features = [\"dep:serde\"]"), "uses `dep:`"),
            (top("features = [\"a,b\"]"), "lists several features"),
            (top("features = [\"\"]"), "is empty"),
            (top("compile_fail_marker = \"\""), "must not be empty"),
            (top("build_targets = [\"bench\"]"), "is not supported"),
            (
                top("build_targets = [\"tests\", \"tests\"]"),
                "duplicate target",
            ),
            (top("build_targets = [\"tests\"]"), "has no final dev_deps"),
            (
                top("extra_substitutions = [{ to = \"\" }]"),
                "required `from` key",
            ),
            (
                top("extra_substitutions = [{ from = \"/a\" }]"),
                "required `to` key",
            ),
            (
                top("extra_substitutions = [{ from = \"\", to = \"\" }]"),
                ".from is empty",
            ),
            (
                top("extra_substitutions = [{ from = \"plain\", to = \"\" }]"),
                "is not path-like",
            ),
            (
                top("extra_substitutions = [{ from = \"/a\", to = \"x\\ny\" }]"),
                "contains a newline character",
            ),
            (
                top("strip_lines = [\"/a\\nb\"]"),
                "contains a newline character",
            ),
            (top("strip_lines = [\"plain\"]"), "neither path-shaped"),
            (
                top("strip_line_prefixes = [\"plain\"]"),
                "neither path-shaped",
            ),
            (
                suite("name = \"x\"\ndylib_crate = \"consumer\""),
                "not a per-suite key",
            ),
            (suite("features = []"), "required `name` key"),
            (suite("name = \"default\""), "is reserved"),
            (suite("name = \"a b\""), "must contain only ASCII"),
            (
                suite("name = \"x\"\nfixture_dirs = [\"tests/x\"]\nfixture_timeout_secs = 0"),
                "fixture_timeout_secs must be",
            ),
            (
                suite("name = \"x\"\nfixture_dirs = [\"tests/x\"]\nper_fixture_memory_mb = 0"),
                "per_fixture_memory_mb must be",
            ),
            (
                suite("name = \"x\"\nfixture_dirs = [\"tests/x\"]\nedition = \"2019\""),
                "is not in the allowed set",
            ),
            (
                suite(
                    "name = \"x\"\nfixture_dirs = [\"tests/x\"]\n\n\
                     [[package.metadata.lihaaf.suite]]\nname = \"x\"\nfixture_dirs = [\"tests/y\"]",
                ),
                "duplicate suite name",
            ),
            (
                suite(
                    "name = \"x\"\nfixture_dirs = [\"tests/x\"]\n\n\
                     [[package.metadata.lihaaf.suite]]\nname = \"X\"\nfixture_dirs = [\"tests/y\"]",
                ),
                "differ only in letter case",
            ),
            (
                suite("name = \"x\"\nfixture_dirs = [\"tests/lihaaf/compile_fail\"]"),
                "resolves to the same directory",
            ),
        ];
        for (text, expected) in cases {
            let message = match parse_str(&text) {
                Err(Error::Session(Outcome::ConfigInvalid { message })) => message,
                other => panic!("{expected}: expected CONFIG_INVALID, got {other:?}\n{text}"),
            };
            assert!(message.contains(expected), "{expected}:\n{message}");
            crate::error::assert_config_diagnostic(&message);
        }
    }

    /// A deserialized suite is held to the rules a parsed one is: lint
    /// names, a positive memory ceiling and timeout, the edition, the
    /// entries' shape, and a non-empty `extern_crates`.
    #[test]
    fn a_deserialized_suite_runs_the_parse_checks() {
        let suite = |patch: serde_json::Value| {
            let mut value = serde_json::json!({
                "name": "default",
                "extern_crates": ["consumer"],
                "fixture_dirs": [],
                "features": [],
                "edition": "2021",
                "dev_deps": [],
                "compile_fail_marker": "compile_fail",
                "fixture_timeout_secs": 90,
                "per_fixture_memory_mb": 1024,
                "allow_lints": [],
                "extra_substitutions": [],
                "strip_lines": [],
                "strip_line_prefixes": []
            });
            for (key, field) in patch.as_object().unwrap() {
                value[key] = field.clone();
            }
            serde_json::from_value::<Suite>(value).map_err(|e| e.to_string())
        };
        suite(serde_json::json!({})).unwrap();
        for (patch, expected) in [
            (
                serde_json::json!({"allow_lints": ["@flags"]}),
                "starts with `@`",
            ),
            (
                serde_json::json!({"allow_lints": ["dead_code=1"]}),
                "is not a lint name",
            ),
            (
                serde_json::json!({"per_fixture_memory_mb": 0}),
                "per_fixture_memory_mb must be",
            ),
            (
                serde_json::json!({"fixture_timeout_secs": 0}),
                "fixture_timeout_secs must be",
            ),
            (
                serde_json::json!({"edition": "2019"}),
                "is not in the allowed set",
            ),
            (
                serde_json::json!({"dev_deps": ["no pe"]}),
                "is not a crate name",
            ),
            (
                serde_json::json!({"extern_crates": []}),
                "extern_crates is empty",
            ),
            (
                serde_json::json!({"name": "bad name"}),
                "must contain only ASCII",
            ),
            (
                serde_json::json!({"compile_fail_marker": ""}),
                "must not be empty",
            ),
            (serde_json::json!({"features": ["dep:x"]}), "uses `dep:`"),
            (
                serde_json::json!({"build_targets": ["bench"]}),
                "is not supported",
            ),
            (
                serde_json::json!({"strip_lines": ["plain"]}),
                "neither path-shaped",
            ),
            (
                serde_json::json!({"strip_line_prefixes": ["/a\nb"]}),
                "contains a newline",
            ),
            (
                serde_json::json!({"extra_substitutions": [{"to": ""}]}),
                "required `from` key",
            ),
            (
                serde_json::json!({"extra_substitutions": [{"from": "/a"}]}),
                "required `to` key",
            ),
            (
                serde_json::json!({"extra_substitutions": [{"from": "", "to": ""}]}),
                ".from is empty",
            ),
            (
                serde_json::json!({"extra_substitutions": [{"from": "plain", "to": ""}]}),
                "is not path-like",
            ),
            (
                serde_json::json!({"extra_substitutions": [{"from": "/a", "to": "x\ny"}]}),
                "contains a newline",
            ),
        ] {
            let error = suite(patch.clone()).unwrap_err();
            assert!(error.contains(expected), "{patch}: {error}");
            crate::error::assert_config_diagnostic(&error);
        }
    }

    /// A deserialized configuration needs a valid `dylib_crate`, the
    /// default suite first, every suite's `extern_crates` starting with the
    /// dylib crate, and distinct suite names.
    #[test]
    fn a_deserialized_config_runs_the_parse_checks() {
        let suite = |name: &str, first: &str| {
            serde_json::json!({
                "name": name, "extern_crates": [first], "fixture_dirs": [],
                "features": [], "edition": "2021", "dev_deps": [],
                "compile_fail_marker": "compile_fail", "fixture_timeout_secs": 90,
                "per_fixture_memory_mb": 1024, "allow_lints": [],
                "extra_substitutions": [], "strip_lines": [], "strip_line_prefixes": []
            })
        };
        let config = |dylib: &str, suites: Vec<serde_json::Value>| {
            serde_json::from_value::<Config>(serde_json::json!({
                "dylib_crate": dylib, "suites": suites
            }))
            .map_err(|e| e.to_string())
        };
        config("consumer", vec![suite("default", "consumer")]).unwrap();
        for (result, expected) in [
            (config("", vec![]), "is not a package name"),
            (
                config("consumer", vec![]),
                "first suite is the default suite",
            ),
            (
                config("consumer@1", vec![suite("default", "consumer@1")]),
                "carries a version",
            ),
            (
                config("consumer", vec![suite("spatial", "consumer")]),
                "first suite is the default suite",
            ),
            (
                config("consumer", vec![suite("default", "other")]),
                "must equal dylib_crate",
            ),
            (
                config(
                    "consumer",
                    vec![
                        suite("default", "consumer"),
                        suite("spatial", "consumer"),
                        suite("spatial", "consumer"),
                    ],
                ),
                "duplicate suite name",
            ),
        ] {
            let error = result.unwrap_err();
            assert!(error.contains(expected), "{expected}: {error}");
            crate::error::assert_config_diagnostic(&error);
        }
    }

    #[test]
    fn dylib_crate_rejects_nul_byte() {
        // Same TOML-bypass rationale as allow_lints_rejects_nul_byte above.
        let name = format!("con{}sumer", '\u{0}');
        let err = validate_dylib_crate(&name).unwrap_err();
        let msg = unwrap_invalid(err);
        assert!(
            msg.contains("dylib_crate"),
            "error did not mention `dylib_crate`: {msg}"
        );
        assert!(msg.contains("NUL"), "error did not mention `NUL`: {msg}");
    }

    /// `dylib_crate` is one package name: no version (lihaaf builds the one
    /// member of that name), nothing Cargo would read as another argument.
    #[test]
    fn dylib_crate_must_be_a_package_name() {
        for bad in ["consumer@1.0", "1consumer", "con sumer", "-p", "a/b", "c:d"] {
            let toml = format!(
                "[package]\nname = \"x\"\n[package.metadata.lihaaf]\n\
                 dylib_crate = \"{bad}\"\nextern_crates = [\"{bad}\"]\n"
            );
            let msg = unwrap_invalid(parse_str(&toml).unwrap_err());
            assert!(
                msg.starts_with("[package.metadata.lihaaf].dylib_crate "),
                "{bad}: {msg}"
            );
            assert!(msg.contains("\nWhy this matters: "), "{bad}: {msg}");
            assert!(
                msg.contains("\nFix: set dylib_crate to the `name`"),
                "{bad}: {msg}"
            );
        }
        for good in ["consumer", "consumer-macros", "_private", "Consumer2"] {
            let toml = format!(
                "[package]\nname = \"x\"\n[package.metadata.lihaaf]\n\
                 dylib_crate = \"{good}\"\nextern_crates = [\"{good}\"]\n"
            );
            parse_str(&toml).unwrap_or_else(|e| panic!("{good}: {e}"));
        }
    }

    #[test]
    fn allow_lints_named_suite_overrides_default() {
        let cfg = parse_str(
            r#"
            [package.metadata.lihaaf]
            dylib_crate = "consumer"
            extern_crates = ["consumer"]
            allow_lints = ["dead_code"]

            [[package.metadata.lihaaf.suite]]
            name = "extra"
            fixture_dirs = ["tests/lihaaf/extra"]
            allow_lints = ["unused"]
        "#,
        )
        .unwrap();
        // Named suite explicitly sets allow_lints: replacement, not merge.
        assert_eq!(
            cfg.suites[1].allow_lints,
            vec!["unused".to_string()],
            "named suite allow_lints must replace the default, not merge"
        );
        // Default suite value is unchanged.
        assert_eq!(cfg.suites[0].allow_lints, vec!["dead_code".to_string()]);
    }

    #[test]
    fn allow_lints_named_suite_empty_array_overrides_to_empty() {
        // An adopter who sets allow_lints = [] on a named suite must get [],
        // not the default suite's lints — this is the per-suite opt-out path.
        let cfg = parse_str(
            r#"
            [package.metadata.lihaaf]
            dylib_crate = "consumer"
            extern_crates = ["consumer"]
            allow_lints = ["dead_code"]

            [[package.metadata.lihaaf.suite]]
            name = "strict"
            fixture_dirs = ["tests/lihaaf/strict"]
            allow_lints = []
        "#,
        )
        .unwrap();
        assert!(
            cfg.suites[1].allow_lints.is_empty(),
            "explicit empty allow_lints on named suite must override to empty"
        );
    }

    #[test]
    fn raw_metadata_preserves_allow_lints() {
        let cfg = parse_str(
            r#"
            [package.metadata.lihaaf]
            dylib_crate = "consumer"
            extern_crates = ["consumer"]
            allow_lints = ["unused_imports", "dead_code"]
        "#,
        )
        .unwrap();
        let table = cfg.raw_metadata.as_table().unwrap();
        assert!(
            table.contains_key("allow_lints"),
            "raw_metadata must preserve the allow_lints key verbatim for the manifest snapshot"
        );
        let lints = table["allow_lints"].as_array().unwrap();
        let lint_strs: Vec<&str> = lints.iter().filter_map(|v| v.as_str()).collect();
        assert_eq!(lint_strs, vec!["unused_imports", "dead_code"]);
    }

    // ====================================================================
    // `extra_substitutions`, `strip_lines`, `strip_line_prefixes` tests
    // ====================================================================

    // ---- Config parse + per-suite REPLACE semantics ----

    #[test]
    fn build_targets_default_and_named_omission_parse_as_empty() {
        let cfg = parse_str(
            r#"
            [package.metadata.lihaaf]
            dylib_crate = "consumer"
            extern_crates = ["consumer"]

            [[package.metadata.lihaaf.suite]]
            name = "named"
            fixture_dirs = ["tests/lihaaf/named"]
        "#,
        )
        .unwrap();

        assert!(cfg.suites[0].build_targets.is_empty());
        assert!(cfg.suites[1].build_targets.is_empty());
    }

    #[test]
    fn build_targets_uses_replacement_semantics_while_dev_deps_inherit() {
        let cfg = parse_str(
            r#"
            [package.metadata.lihaaf]
            dylib_crate = "consumer"
            extern_crates = ["consumer"]
            dev_deps = ["serde"]
            build_targets = ["tests"]

            [[package.metadata.lihaaf.suite]]
            name = "named"
            fixture_dirs = ["tests/lihaaf/named"]
        "#,
        )
        .unwrap();

        assert_eq!(cfg.suites[0].build_targets.as_slice(), ["tests"]);
        assert!(cfg.suites[1].build_targets.is_empty());
        assert_eq!(cfg.suites[1].dev_deps, vec!["serde"]);
    }

    #[test]
    fn build_targets_validation_runs_after_dev_dep_inheritance() {
        let cfg = parse_str(
            r#"
            [package.metadata.lihaaf]
            dylib_crate = "consumer"
            extern_crates = ["consumer"]
            dev_deps = ["serde"]

            [[package.metadata.lihaaf.suite]]
            name = "named"
            fixture_dirs = ["tests/lihaaf/named"]
            build_targets = ["tests"]
        "#,
        )
        .unwrap();

        assert_eq!(cfg.suites[1].build_targets.as_slice(), ["tests"]);
        assert_eq!(cfg.suites[1].dev_deps, vec!["serde"]);
    }

    #[test]
    fn build_targets_reject_empty_dev_deps_unknown_and_duplicates() {
        let empty_deps = parse_str(
            r#"
            [package.metadata.lihaaf]
            dylib_crate = "consumer"
            extern_crates = ["consumer"]
            build_targets = ["tests"]
        "#,
        )
        .unwrap_err();
        assert!(unwrap_invalid(empty_deps).contains("dev_deps"));

        let unknown = parse_str(
            r#"
            [package.metadata.lihaaf]
            dylib_crate = "consumer"
            extern_crates = ["consumer"]
            dev_deps = ["serde"]
            build_targets = ["benches"]
        "#,
        )
        .unwrap_err();
        assert!(unwrap_invalid(unknown).contains("tests"));

        let duplicate = parse_str(
            r#"
            [package.metadata.lihaaf]
            dylib_crate = "consumer"
            extern_crates = ["consumer"]
            dev_deps = ["serde"]
            build_targets = ["tests", "tests"]
        "#,
        )
        .unwrap_err();
        assert!(unwrap_invalid(duplicate).contains("duplicate"));
    }

    #[test]
    fn extra_substitutions_per_suite_replace_not_merge() {
        // Named suite overrides extra_substitutions: REPLACE, not merge.
        // Matches the `features` precedent. The default suite's entry
        // does NOT leak into the named suite's vector.
        let cfg = parse_str(
            r#"
            [package.metadata.lihaaf]
            dylib_crate = "consumer"
            extern_crates = ["consumer"]
            extra_substitutions = [
                { from = "/default/path", to = "$WORKSPACE/d" },
            ]

            [[package.metadata.lihaaf.suite]]
            name = "extra"
            fixture_dirs = ["tests/lihaaf/extra"]
            extra_substitutions = [
                { from = "/named/path", to = "$WORKSPACE/n" },
            ]
        "#,
        )
        .unwrap();
        // Default suite has the default entry.
        assert_eq!(cfg.suites[0].extra_substitutions.len(), 1);
        assert_eq!(cfg.suites[0].extra_substitutions[0].from, "/default/path");
        // Named suite REPLACED, did not merge.
        assert_eq!(cfg.suites[1].extra_substitutions.len(), 1);
        assert_eq!(cfg.suites[1].extra_substitutions[0].from, "/named/path");
    }

    #[test]
    fn extra_substitutions_omitted_on_named_suite_is_empty() {
        // Per-suite REPLACE semantics: omission on a named suite gives
        // `[]`, NOT the default suite's value. Mirrors `features` precedent.
        let cfg = parse_str(
            r#"
            [package.metadata.lihaaf]
            dylib_crate = "consumer"
            extern_crates = ["consumer"]
            extra_substitutions = [
                { from = "/default/path", to = "$WORKSPACE/d" },
            ]

            [[package.metadata.lihaaf.suite]]
            name = "isolated"
            fixture_dirs = ["tests/lihaaf/iso"]
        "#,
        )
        .unwrap();
        assert_eq!(cfg.suites[0].extra_substitutions.len(), 1);
        assert!(
            cfg.suites[1].extra_substitutions.is_empty(),
            "named suite that omits extra_substitutions must get [], not inherit",
        );
    }

    #[test]
    fn extra_substitutions_manifest_snapshot_round_trips() {
        // raw_metadata round-trip: the manifest snapshot must preserve
        // the adopter-typed shape verbatim so manifest-snapshot freshness
        // tracking sees adopter overrides as part of the watched state.
        let cfg = parse_str(
            r#"
            [package.metadata.lihaaf]
            dylib_crate = "consumer"
            extern_crates = ["consumer"]
            extra_substitutions = [
                { from = "/nix/store/abc", to = "$RUST/lib" },
            ]
            strip_lines = ["error: aborting due to 1 previous error"]
            strip_line_prefixes = ["For more information about this error"]
        "#,
        )
        .unwrap();
        let table = cfg.raw_metadata.as_table().unwrap();
        assert!(
            table.contains_key("extra_substitutions"),
            "raw_metadata must preserve extra_substitutions verbatim",
        );
        assert!(table.contains_key("strip_lines"));
        assert!(table.contains_key("strip_line_prefixes"));
    }

    #[test]
    fn strip_patterns_per_suite_replace_not_merge() {
        let cfg = parse_str(
            r#"
            [package.metadata.lihaaf]
            dylib_crate = "consumer"
            extern_crates = ["consumer"]
            strip_lines = ["/default/strip"]
            strip_line_prefixes = ["/default/prefix/"]

            [[package.metadata.lihaaf.suite]]
            name = "extra"
            fixture_dirs = ["tests/lihaaf/extra"]
            strip_lines = ["/named/strip"]
            strip_line_prefixes = ["/named/prefix/"]
        "#,
        )
        .unwrap();
        assert_eq!(
            cfg.suites[0]
                .strip_lines
                .iter()
                .map(|p| p.as_str())
                .collect::<Vec<_>>(),
            vec!["/default/strip"]
        );
        assert_eq!(
            cfg.suites[0]
                .strip_line_prefixes
                .iter()
                .map(|p| p.as_str())
                .collect::<Vec<_>>(),
            vec!["/default/prefix/"]
        );
        assert_eq!(
            cfg.suites[1]
                .strip_lines
                .iter()
                .map(|p| p.as_str())
                .collect::<Vec<_>>(),
            vec!["/named/strip"]
        );
        assert_eq!(
            cfg.suites[1]
                .strip_line_prefixes
                .iter()
                .map(|p| p.as_str())
                .collect::<Vec<_>>(),
            vec!["/named/prefix/"]
        );
    }

    #[test]
    fn strip_patterns_omitted_on_named_suite_is_empty() {
        let cfg = parse_str(
            r#"
            [package.metadata.lihaaf]
            dylib_crate = "consumer"
            extern_crates = ["consumer"]
            strip_lines = ["/default/strip"]
            strip_line_prefixes = ["/default/prefix/"]

            [[package.metadata.lihaaf.suite]]
            name = "isolated"
            fixture_dirs = ["tests/lihaaf/iso"]
        "#,
        )
        .unwrap();
        assert!(cfg.suites[1].strip_lines.is_empty());
        assert!(cfg.suites[1].strip_line_prefixes.is_empty());
    }

    // ---- `is_path_like` predicate-level tests ----
    //
    // Acceptance classes 1-9 and rejection classes A-K.

    #[test]
    fn is_path_like_accepts_absolute_unix_path() {
        // Class 1.
        assert!(is_path_like("/nix/store/abc123"));
        assert!(is_path_like("/build/sandbox"));
    }

    #[test]
    fn is_path_like_accepts_absolute_windows_path() {
        // Class 2.
        assert!(is_path_like(r"C:\Users\runner\.cargo"));
        assert!(is_path_like(r"D:\build\target"));
    }

    #[test]
    fn is_path_like_accepts_relative_path_with_separator() {
        // Class 3.
        assert!(is_path_like("target/release"));
        assert!(is_path_like(r"src\compat"));
    }

    #[test]
    fn is_path_like_accepts_path_segment() {
        // Class 4.
        assert!(is_path_like("nix/store"));
        assert!(is_path_like("vendor/cargo-cache"));
    }

    #[test]
    fn is_path_like_accepts_builtin_placeholder_bare() {
        // Class 5 — every built-in lihaaf placeholder.
        for placeholder in &[
            "$DIR",
            "$WORKSPACE",
            "$RUST",
            "$CARGO",
            "$TYPEID",
            "$LONGTYPE_FILE",
        ] {
            assert!(
                is_path_like(placeholder),
                "expected built-in placeholder {placeholder} to pass is_path_like",
            );
        }
    }

    #[test]
    fn is_path_like_accepts_builtin_placeholder_with_suffix() {
        // Class 6.
        assert!(is_path_like("$DIR/test.rs"));
        assert!(is_path_like("$RUST/lib/rustlib"));
        assert!(is_path_like("$CARGO/registry/src"));
    }

    #[test]
    fn is_path_like_accepts_adopter_placeholder() {
        // Class 7 — adopter-introduced placeholder bare.
        assert!(is_path_like("$NIX_STORE"));
        assert!(is_path_like("$SANDBOX_ROOT"));
        assert!(is_path_like("$VENDOR_CACHE_2026"));
    }

    #[test]
    fn is_path_like_accepts_adopter_placeholder_with_suffix() {
        // Class 8.
        assert!(is_path_like("$NIX_STORE/rust"));
        assert!(is_path_like("$SANDBOX_ROOT/target/release"));
    }

    #[test]
    fn is_path_like_accepts_interior_lowercase_dollar_within_path() {
        // Class 9. Interior `$lowercase` within paths is path text, not a
        // placeholder reference. Rule 3 only fires on LEADING `$`; these
        // strings pass via rule 4(a) because they contain `/`.
        assert!(is_path_like("/path/$nix/sub"));
        assert!(is_path_like("/some/$cache/dir"));
        assert!(is_path_like("$WORKSPACE/$tmp/run"));
    }

    #[test]
    fn is_path_like_rejects_diagnostic_text_plain() {
        // Class A.
        for s in &["error", "warning", "help", "note", "error:", "E0277", ":"] {
            assert!(
                !is_path_like(s),
                "is_path_like must reject diagnostic-text plain pattern {s:?}",
            );
        }
    }

    #[test]
    fn is_path_like_rejects_diagnostic_body_text() {
        // Class B.
        for s in &[
            "  |",
            "For more information about this error",
            "expected due to this",
        ] {
            assert!(!is_path_like(s), "Class-B surface {s:?} must be rejected");
        }
    }

    #[test]
    fn is_path_like_rejects_diagnostic_header_prefixes() {
        // Class C.
        for s in &["error[", "warning[", "error: aborting due to"] {
            assert!(!is_path_like(s), "Class-C surface {s:?} must be rejected");
        }
    }

    #[test]
    fn is_path_like_rejects_length_one_separator() {
        // Class D.
        assert!(!is_path_like("/"));
        assert!(!is_path_like(r"\"));
    }

    #[test]
    fn is_path_like_rejects_length_one_dollar() {
        // Class E.
        assert!(!is_path_like("$"));
    }

    #[test]
    fn is_path_like_rejects_bare_dollar_patterns() {
        // Class F — `$` not followed by `[A-Z]`.
        for s in &["$ ", "$1", "$lowercase", "$ NAME", "$_"] {
            assert!(
                !is_path_like(s),
                "bare `$` pattern {s:?} must be rejected by leading-`$` guard",
            );
        }
    }

    #[test]
    fn is_path_like_rejects_lowercase_dollar_with_separator() {
        // Class F' — leading-`$` guard (rule 3) catches `$lowercase/path`
        // shapes that would otherwise pass via the `/` disjunction branch.
        // Each sample must be rejected.
        for s in &[
            "$nix/path",
            "$lowercase/anything",
            "$_path/x",
            "$1/path",
            "$ /space-then-slash",
            r"$nix\path",
        ] {
            assert!(
                !is_path_like(s),
                "lowercase `$` + separator {s:?} must be rejected by rule-3 leading-`$` guard",
            );
        }
    }

    #[test]
    fn is_path_like_rejects_placeholder_with_trailing_junk() {
        // Class F'' — rule (4c) is full-string anchored (`^\$[A-Z][A-Za-z0-9_]*$`);
        // trailing chars outside `[A-Za-z0-9_]` make (4c) fail. None
        // of (4a)/(4b) match because no `/` or `\` is present.
        for s in &["$DIR-", "$A!", "$RUST.", "$DIR ", "$WORKSPACE,"] {
            assert!(
                !is_path_like(s),
                "placeholder with trailing junk {s:?} must be rejected: \
                 rule (4c) is full-string anchored",
            );
        }
        // Companion assertion: `$DIR/x` passes overall (via rule 4(a))
        // but the (4c)-isolation helper rejects it — proving (4c) is
        // the "complete placeholder token" alternative, not a prefix
        // of path content.
        assert!(is_path_like("$DIR/x"));
        assert!(
            !is_complete_placeholder_token("$DIR/x"),
            "(4c) alone must reject `$DIR/x`; that pattern passes is_path_like via rule 4(a)",
        );
    }

    #[test]
    fn is_path_like_rejects_empty_and_whitespace() {
        // Classes G, H.
        assert!(!is_path_like(""));
        assert!(!is_path_like(" "));
        assert!(!is_path_like("\t\t"));
    }

    #[test]
    fn is_path_like_rejects_embedded_markers_no_path() {
        // Class I.
        assert!(!is_path_like("errored"));
        assert!(!is_path_like("aborted"));
    }

    #[test]
    fn is_path_like_rejects_markers_with_trailing_colon() {
        // Class J.
        assert!(!is_path_like("error:"));
        assert!(!is_path_like("note:"));
        assert!(!is_path_like("help:"));
    }

    #[test]
    fn is_path_like_rejects_newline_bearing() {
        // Class K.
        assert!(!is_path_like("a\nb"));
        assert!(!is_path_like("$DIR\n"));
    }

    // ---- `is_banner_shape` predicate-level tests ----

    #[test]
    fn is_banner_shape_accepts_explain_footer() {
        // Class α — multiple error codes + alternate phrasing variants
        // that all start with the anchored prefix.
        assert!(is_banner_shape(
            "For more information about this error, try `rustc --explain E0277`.",
        ));
        assert!(is_banner_shape(
            "For more information about this error, try `rustc --explain E0001`.",
        ));
        assert!(is_banner_shape(
            "For more information about this error, try `rustc --explain E9999`.",
        ));
        // `--explain`-less variant — still passes via prefix-anchor
        // (the prefix is shorter than the explain-clause).
        assert!(is_banner_shape(
            "For more information about this error in the documentation.",
        ));
    }

    #[test]
    fn is_banner_shape_accepts_macro_origin_trailer() {
        // Class β — full + shorter variants.
        assert!(is_banner_shape(
            "note: this error originates from the macro `m` in the crate `c` \
             (in Nightly builds, run with -Z macro-backtrace for more info)",
        ));
        assert!(is_banner_shape(
            "note: this error originates from the attribute macro `derive_more::Display`",
        ));
    }

    #[test]
    fn is_banner_shape_accepts_error_count_summary() {
        // Class γ.
        assert!(is_banner_shape("error: aborting due to 1 previous error"));
        assert!(is_banner_shape("error: aborting due to 42 previous errors"));
        assert!(is_banner_shape(
            "error: aborting due to 1 previous error; 2 warnings emitted",
        ));
    }

    #[test]
    fn is_banner_shape_accepts_vendored_toolchain_info() {
        // Class δ.
        assert!(is_banner_shape(
            "info: using rustc from /opt/vendored/rust-1.95.0/bin/rustc",
        ));
        assert!(is_banner_shape(
            "info: switching to nightly toolchain to satisfy unstable feature",
        ));
    }

    #[test]
    fn is_banner_shape_accepts_linker_version() {
        // Class ε — long linker version forms only. The shorter
        // `linker: lld-15.0.7` form is rejected; see banner-rejection
        // class α'.
        assert!(is_banner_shape(
            "linker version: GNU ld (GNU Binutils) 2.40",
        ));
        assert!(is_banner_shape("linker version: rust-lld 15.0.7"));
    }

    #[test]
    fn is_banner_shape_accepts_structural_banner_shape() {
        // Class ζ — covers CI-runner deprecation banners AND non-CI
        // structural banner subfamilies (proc-macro / code-gen
        // deprecation banners, build-system migration banners).
        //
        // CI-runner deprecation variants.
        assert!(is_banner_shape(
            "Node.js 16 actions are deprecated. Please update the following actions to use \
             Node.js 20: actions/checkout@v3",
        ));
        assert!(is_banner_shape(
            "GitHub Actions deprecation: please migrate to Node.js 20 by end-of-life date",
        ));
        // Non-CI structural banner variants — demonstrate that (C.2)
        // admits more than CI-runner banners.
        assert!(is_banner_shape(
            "Deprecated generator output: Please update the generated API before release",
        ));
    }

    #[test]
    fn is_banner_shape_rejects_length_floor() {
        // Class α' — regression guard, banner surface. Includes
        // `linker: lld-15.0.7` (18 bytes, below the 20-byte floor).
        for s in &["error", "note", ": ", "linker: lld-15.0.7"] {
            assert!(
                !is_banner_shape(s),
                "banner-shape length-floor rejection: {s:?} (len={})",
                s.len(),
            );
        }
    }

    #[test]
    fn is_banner_shape_rejects_whitespace_leading() {
        // Class β' — regression guard, banner surface.
        for s in &["  |", "   ^^^^^", "\t= note: ..."] {
            assert!(
                !is_banner_shape(s),
                "whitespace-leading {s:?} must be rejected by (A.3)",
            );
        }
    }

    #[test]
    fn is_banner_shape_rejects_span_context_first_byte() {
        // Class γ' — regression guard, banner surface.
        // Span context whose first byte is `^`, `=`, or `|`.
        for s in &[
            "^^^^^^^^^^^^^^^^^^^^^",            // 21 chars to clear (A.1)
            "= note: some content here for it", // long enough
            "| trait bound goes in here too",
        ] {
            assert!(
                !is_banner_shape(s),
                "span-context-first-byte {s:?} must be rejected by (A.4)",
            );
        }
    }

    #[test]
    fn is_banner_shape_rejects_diagnostic_body_anti_prefix() {
        // Class δ' — anti-prefix list (B) catches the diagnostic-body
        // shape family.
        for s in &[
            "expected one of: cascade, set null",
            "found type `u32` but wanted f64",
            "the trait bound `X: Y` is not satisfied",
            "the type `Foo` cannot be sent across threads",
            "cannot find function `foo` in scope",
            "mismatched types when expected was right",
            "consider importing this trait for the call site",
            "help: try adding `as_ref` for the call site",
        ] {
            assert!(
                !is_banner_shape(s),
                "anti-prefix diagnostic body {s:?} must be rejected by (B)",
            );
        }
    }

    #[test]
    fn is_banner_shape_rejects_diagnostic_keyword_with_colon() {
        // Class ε' — critical carve-out test. `warning: use of
        // deprecated function` MUST be rejected even though it
        // contains `deprecated`: the lowercase-leading `warning:`
        // anti-prefix fires before the (C.2) marker check.
        assert!(
            !is_banner_shape("warning: use of deprecated function `f`"),
            "`warning: ...` MUST be rejected even though it contains `deprecated`",
        );
        // Other variants in this class.
        assert!(!is_banner_shape(
            "error[E0277]: trait not implemented for this type",
        ));
        // Length-floor failure first; either path is fine.
        assert!(!is_banner_shape("error[E0277]"));
    }

    #[test]
    fn is_banner_shape_rejects_lowercase_leading_non_rustc() {
        // Class ζ'.
        assert!(!is_banner_shape("gitlab ci deprecation banner here"));
    }

    #[test]
    fn is_banner_shape_rejects_uppercase_leading_short() {
        // Class η' — uppercase first byte but below (A.1) and/or (C.2)
        // length floors.
        assert!(!is_banner_shape("Node 16 deprecated"));
    }

    #[test]
    fn is_banner_shape_rejects_diagnostic_looking_like_banner() {
        // Class θ' — defense-in-depth test. The string passes (A) and
        // (B) (no matching anti-prefix), then fails (C.1) (banner
        // prefixes are anchored to specific tails) and (C.2)
        // (lowercase first byte).
        assert!(
            !is_banner_shape("error: cannot find type `Foo` in scope"),
            "diagnostic-looking-like-banner must be rejected (defense-in-depth)",
        );
    }

    // ---- Field-level wiring tests ----
    //
    // The strip-key validator is the disjunction
    // `is_path_like || is_banner_shape`. These tests exercise that
    // disjunction through the config-parse layer end-to-end.

    /// Build a minimum-viable TOML with one entry on
    /// `extra_substitutions.from` so we can isolate-test the validator
    /// without triggering unrelated errors.
    ///
    /// `from` is interpolated into a TOML LITERAL string (single
    /// quotes) so backslash-bearing patterns (Windows paths like
    /// `C:\Users\runner\.cargo`) survive without TOML-level
    /// escape-sequence reinterpretation. Adopters writing such
    /// patterns in real `Cargo.toml` use the same mechanism.
    fn extra_subs_toml(from: &str) -> String {
        format!(
            r#"
            [package.metadata.lihaaf]
            dylib_crate = "consumer"
            extern_crates = ["consumer"]
            extra_substitutions = [
                {{ from = '{from}', to = "$WORKSPACE/x" }},
            ]
        "#,
        )
    }

    #[test]
    fn validate_extra_substitutions_rejects_non_path_from() {
        // Rejection classes A/B/C/E/F/F'/F''/H/I/J on `from`.
        let bad: Vec<&str> = vec![
            // A. Diagnostic-text plain.
            "error",
            // B. Class-B surface.
            "expected due to this",
            // C. Class-C surface.
            "error: aborting due to",
            // E. Length-1 placeholder-start.
            "$",
            // F. Bare `$` patterns.
            "$lowercase",
            // F'. Lowercase `$` + separator.
            "$nix/path",
            // F''. Placeholder with trailing junk.
            "$DIR-",
            "$RUST.",
            "$WORKSPACE,",
            // H. Whitespace-only.
            " ",
            // I. Embedded marker no path.
            "errored",
            // J. Markers + colon.
            "error:",
        ];
        for from in &bad {
            let toml = extra_subs_toml(from);
            let err = parse_str(&toml).unwrap_err();
            let msg = unwrap_invalid(err);
            assert!(
                msg.contains("not path-like")
                    || msg.contains("is_path_like")
                    || msg.contains("extra_substitutions"),
                "rejection of {from:?} should mention validator: {msg}",
            );
        }
    }

    #[test]
    fn validate_extra_substitutions_accepts_path_from() {
        // Acceptance classes 1-9 on `from`, including Class 9 (interior
        // `$lowercase` within paths).
        let good: Vec<&str> = vec![
            // 1. Absolute Unix path.
            "/nix/store/abc123",
            // 2. Absolute Windows path.
            r"C:\Users\runner\.cargo",
            // 3. Relative path with separator.
            "target/release",
            // 4. Path segment.
            "nix/store",
            // 5. Built-in placeholder bare.
            "$DIR",
            "$WORKSPACE",
            "$RUST",
            // 6. Placeholder + path suffix.
            "$DIR/test.rs",
            // 7. Adopter-defined placeholder.
            "$NIX_STORE",
            // 8. Adopter placeholder + suffix.
            "$NIX_STORE/rust",
            // 9. Interior `$lowercase` within paths.
            "/path/$nix/sub",
            "/some/$cache/dir",
            "$WORKSPACE/$tmp/run",
        ];
        for from in &good {
            let toml = extra_subs_toml(from);
            let cfg = parse_str(&toml).unwrap_or_else(|e| {
                panic!("expected {from:?} to pass is_path_like, but got error: {e:?}");
            });
            // Round-trip: validated config should contain the entry.
            assert_eq!(cfg.suites[0].extra_substitutions.len(), 1);
            assert_eq!(cfg.suites[0].extra_substitutions[0].from, *from);
        }
    }

    #[test]
    fn validate_extra_substitutions_rejects_newline_in_to() {
        // `to` field gets the no-newline guard. Synthesize the bytes
        // via TOML's escape rules — newline as `\n` in a basic string.
        let toml = r#"
            [package.metadata.lihaaf]
            dylib_crate = "consumer"
            extern_crates = ["consumer"]
            extra_substitutions = [
                { from = "/nix/store", to = "alpha\nbeta" },
            ]
        "#;
        let err = parse_str(toml).unwrap_err();
        let msg = unwrap_invalid(err);
        assert!(
            msg.contains("newline") || msg.contains("single-line"),
            "newline-in-to error should mention newline: {msg}",
        );
    }

    #[test]
    fn validate_extra_substitutions_accepts_compound_to() {
        // `to` is unconstrained beyond no-newline.
        // `to = ""`, `to = "$RUST"`, `to = "$RUST/lib/rustlib"` all pass.
        for to_value in &["", "$RUST", "$RUST/lib/rustlib"] {
            let toml = format!(
                r#"
                [package.metadata.lihaaf]
                dylib_crate = "consumer"
                extern_crates = ["consumer"]
                extra_substitutions = [
                    {{ from = "/nix/store", to = "{to_value}" }},
                ]
            "#,
            );
            let cfg = parse_str(&toml).unwrap_or_else(|e| {
                panic!("expected to={to_value:?} to pass, got: {e:?}");
            });
            assert_eq!(cfg.suites[0].extra_substitutions[0].to, *to_value);
        }
    }

    /// Build a TOML with one entry on `strip_lines` for isolation.
    /// Interpolates `line` into a TOML literal-string so Windows
    /// paths and other backslash-bearing patterns survive verbatim.
    fn strip_lines_toml(line: &str) -> String {
        format!(
            r#"
            [package.metadata.lihaaf]
            dylib_crate = "consumer"
            extern_crates = ["consumer"]
            strip_lines = ['{line}']
        "#,
        )
    }

    /// Build a TOML with one entry on `strip_line_prefixes` for
    /// isolation. Same literal-string rationale as
    /// [`strip_lines_toml`].
    fn strip_prefixes_toml(prefix: &str) -> String {
        format!(
            r#"
            [package.metadata.lihaaf]
            dylib_crate = "consumer"
            extern_crates = ["consumer"]
            strip_line_prefixes = ['{prefix}']
        "#,
        )
    }

    #[test]
    fn validate_strip_patterns_accepts_path() {
        // Classes 1-9 on both strip keys (path-shaped acceptance
        // through `is_path_like`).
        let good: Vec<&str> = vec![
            "/nix/store/abc123",
            r"C:\Users\runner\.cargo",
            "target/release",
            "nix/store",
            "$DIR",
            "$DIR/test.rs",
            "$NIX_STORE",
            "$NIX_STORE/rust",
            // Class 9 — interior `$lowercase` within paths.
            "/path/$nix/sub",
        ];
        for pat in &good {
            let toml_strip = strip_lines_toml(pat);
            parse_str(&toml_strip).unwrap_or_else(|e| {
                panic!("strip_lines accept {pat:?}: {e:?}");
            });
            let toml_prefix = strip_prefixes_toml(pat);
            parse_str(&toml_prefix).unwrap_or_else(|e| {
                panic!("strip_line_prefixes accept {pat:?}: {e:?}");
            });
        }
    }

    #[test]
    fn validate_strip_patterns_accepts_banner() {
        // Classes α-ζ on both strip keys (banner-shaped acceptance
        // through `is_banner_shape`).
        let good: Vec<&str> = vec![
            "For more information about this error, try x",
            "note: this error originates from the macro `m` here",
            "error: aborting due to 1 previous error",
            "info: using rustc from /opt/vendored/rust-1.95.0/bin/rustc",
            "linker version: GNU ld (GNU Binutils) 2.40",
            // ζ — structural banner (CI deprecation variant).
            "Node.js 16 actions are deprecated. Please update the actions",
        ];
        for pat in &good {
            let toml_strip = strip_lines_toml(pat);
            parse_str(&toml_strip).unwrap_or_else(|e| {
                panic!("strip_lines accept banner {pat:?}: {e:?}");
            });
            let toml_prefix = strip_prefixes_toml(pat);
            parse_str(&toml_prefix).unwrap_or_else(|e| {
                panic!("strip_line_prefixes accept banner {pat:?}: {e:?}");
            });
        }
    }

    #[test]
    fn validate_strip_patterns_rejects_span_context() {
        // Classes β', γ' on both strip keys.
        let bad: Vec<&str> = vec![
            "  |",
            "   ^^^^^",
            "^^^^^^^^^^^^^^^^^^^^^",
            "= note: some content here for it",
        ];
        for pat in &bad {
            let toml_strip = strip_lines_toml(pat);
            assert!(
                parse_str(&toml_strip).is_err(),
                "strip_lines must reject span-context {pat:?}",
            );
            let toml_prefix = strip_prefixes_toml(pat);
            assert!(
                parse_str(&toml_prefix).is_err(),
                "strip_line_prefixes must reject span-context {pat:?}",
            );
        }
    }

    #[test]
    fn validate_strip_patterns_rejects_diagnostic_keywords() {
        // Classes A, C, ε' on both strip keys.
        let bad: Vec<&str> = vec![
            "error",
            "warning",
            "note",
            "error[",
            "error: aborting due to",
            "error[E0277]: trait not implemented for this type",
        ];
        for pat in &bad {
            let toml_strip = strip_lines_toml(pat);
            assert!(
                parse_str(&toml_strip).is_err(),
                "strip_lines must reject diagnostic keyword {pat:?}",
            );
            let toml_prefix = strip_prefixes_toml(pat);
            assert!(
                parse_str(&toml_prefix).is_err(),
                "strip_line_prefixes must reject diagnostic keyword {pat:?}",
            );
        }
    }

    #[test]
    fn validate_strip_patterns_rejects_diagnostic_body() {
        // Class δ' on both strip keys.
        let bad: Vec<&str> = vec![
            "the trait bound `X: Y` is not satisfied",
            "cannot find function `foo` in scope",
            "mismatched types when comparing two structs",
            "consider importing this trait for the call site",
        ];
        for pat in &bad {
            let toml_strip = strip_lines_toml(pat);
            assert!(
                parse_str(&toml_strip).is_err(),
                "strip_lines must reject diagnostic body {pat:?}",
            );
            let toml_prefix = strip_prefixes_toml(pat);
            assert!(
                parse_str(&toml_prefix).is_err(),
                "strip_line_prefixes must reject diagnostic body {pat:?}",
            );
        }
    }

    #[test]
    fn validate_strip_patterns_rejects_disguised_diagnostic() {
        // Class θ' on both strip keys. Defense-in-depth: the string
        // passes (A) and (B) of the banner predicate, then fails the
        // disjunction (C.1 anchored prefix; C.2 lowercase first byte).
        // ALSO fails is_path_like (no separator, no `$X`).
        let pat = "error: cannot find type `Foo` in scope";
        let toml_strip = strip_lines_toml(pat);
        assert!(
            parse_str(&toml_strip).is_err(),
            "disguised diagnostic must be rejected by strip_lines (defense-in-depth)",
        );
        let toml_prefix = strip_prefixes_toml(pat);
        assert!(
            parse_str(&toml_prefix).is_err(),
            "disguised diagnostic must be rejected by strip_line_prefixes",
        );
    }

    #[test]
    fn validate_strip_patterns_rejects_short_and_dollar() {
        // Classes D, E, F, F', F'', G, H on both strip keys.
        let bad: Vec<&str> = vec![
            // D. Length-1 separator.
            "/",
            r"\",
            // E. Length-1 dollar.
            "$",
            // F. Bare dollar patterns.
            "$lowercase",
            "$1",
            // F'. Lowercase $ + separator.
            "$nix/path",
            "$lowercase/anything",
            // F''. Placeholder with trailing junk.
            "$DIR-",
            "$WORKSPACE,",
            // G. Empty handled at TOML level — skip.
            // H. Whitespace-only.
            " ",
        ];
        for pat in &bad {
            let toml_strip = strip_lines_toml(pat);
            assert!(
                parse_str(&toml_strip).is_err(),
                "strip_lines must reject {pat:?}",
            );
            let toml_prefix = strip_prefixes_toml(pat);
            assert!(
                parse_str(&toml_prefix).is_err(),
                "strip_line_prefixes must reject {pat:?}",
            );
        }
    }

    #[test]
    fn validate_strip_patterns_rejects_newline_bearing() {
        // Class K on both strip keys.
        let toml = r#"
            [package.metadata.lihaaf]
            dylib_crate = "consumer"
            extern_crates = ["consumer"]
            strip_lines = ["alpha\nbeta"]
        "#;
        let err = parse_str(toml).unwrap_err();
        let msg = unwrap_invalid(err);
        assert!(
            msg.contains("newline") || msg.contains("single-line"),
            "newline in strip_lines must surface as newline error: {msg}",
        );
        let toml2 = r#"
            [package.metadata.lihaaf]
            dylib_crate = "consumer"
            extern_crates = ["consumer"]
            strip_line_prefixes = ["alpha\nbeta"]
        "#;
        let err2 = parse_str(toml2).unwrap_err();
        let msg2 = unwrap_invalid(err2);
        assert!(
            msg2.contains("newline") || msg2.contains("single-line"),
            "newline in strip_line_prefixes must surface as newline error: {msg2}",
        );
    }

    // ---- Composition + interaction tests ----

    #[test]
    fn extra_substitutions_collision_with_builtin_placeholder() {
        // Adopter `{ from = "$DIR", to = "$NOT_DIR" }`. Pins
        // composition order and that `$DIR` is not reserved: built-in `$DIR`
        // fires first, then the adopter rule rewrites the resulting
        // `$DIR` literal to `$NOT_DIR`.
        let cfg = parse_str(
            r#"
            [package.metadata.lihaaf]
            dylib_crate = "consumer"
            extern_crates = ["consumer"]
            extra_substitutions = [
                { from = "$DIR", to = "$NOT_DIR" },
            ]
        "#,
        )
        .unwrap();
        assert_eq!(cfg.suites[0].extra_substitutions[0].from, "$DIR");
        assert_eq!(cfg.suites[0].extra_substitutions[0].to, "$NOT_DIR");
    }

    #[test]
    fn extra_substitutions_per_suite_override_interaction() {
        // Default suite 2 entries, named suite 1 different entry;
        // fixtures see only the 1 (per-suite REPLACE semantics).
        let cfg = parse_str(
            r#"
            [package.metadata.lihaaf]
            dylib_crate = "consumer"
            extern_crates = ["consumer"]
            extra_substitutions = [
                { from = "/default/a", to = "$WORKSPACE/a" },
                { from = "/default/b", to = "$WORKSPACE/b" },
            ]

            [[package.metadata.lihaaf.suite]]
            name = "named"
            fixture_dirs = ["tests/lihaaf/named"]
            extra_substitutions = [
                { from = "/named/x", to = "$WORKSPACE/x" },
            ]
        "#,
        )
        .unwrap();
        assert_eq!(cfg.suites[0].extra_substitutions.len(), 2);
        assert_eq!(cfg.suites[1].extra_substitutions.len(), 1);
        assert_eq!(cfg.suites[1].extra_substitutions[0].from, "/named/x");
    }

    #[test]
    fn strip_patterns_per_suite_override_interaction() {
        // Per-suite REPLACE for strip keys, with one path-shaped + one
        // banner-shaped strip per suite.
        let cfg = parse_str(
            r#"
            [package.metadata.lihaaf]
            dylib_crate = "consumer"
            extern_crates = ["consumer"]
            strip_lines = [
                "/default/path",
                "error: aborting due to 1 previous error",
            ]

            [[package.metadata.lihaaf.suite]]
            name = "named"
            fixture_dirs = ["tests/lihaaf/named"]
            strip_lines = [
                "/named/path",
            ]
        "#,
        )
        .unwrap();
        assert_eq!(cfg.suites[0].strip_lines.len(), 2);
        assert_eq!(cfg.suites[1].strip_lines.len(), 1);
        assert_eq!(cfg.suites[1].strip_lines[0].as_str(), "/named/path");
    }

    // ── Serde Deserialize bypass regression tests ─────────────────────────
    //
    // These tests prove that the serde Deserialize path for Config/Suite/
    // Substitution/StripPattern routes through the same validation guards
    // as the TOML parse path. Without the `try_from` attribute, an adopter
    // could call `serde_json::from_value::<Config>(…)` and obtain a Config
    // with invalid state (non-path-like `from`, newline in `to`, invalid
    // strip patterns) without triggering any validation error.

    /// Helper that builds the minimal JSON value for a Config with a single
    /// default suite carrying `extra_substitutions = [{ from, to }]`.
    fn serde_json_config_with_sub(from: &str, to: &str) -> serde_json::Value {
        serde_json::json!({
            "dylib_crate": "consumer",
            "raw_metadata": {},
            "suites": [{
                "name": "default",
                "extern_crates": ["consumer"],
                "fixture_dirs": ["tests/lihaaf/compile_fail"],
                "features": [],
                "edition": "2021",
                "dev_deps": [],
                "compile_fail_marker": "compile_fail",
                "fixture_timeout_secs": 90,
                "per_fixture_memory_mb": 1024,
                "allow_lints": [],
                "extra_substitutions": [{ "from": from, "to": to }],
                "strip_lines": [],
                "strip_line_prefixes": []
            }]
        })
    }

    /// Helper that builds the minimal JSON value for a Config with
    /// `strip_lines = [pattern]` in the default suite.
    fn serde_json_config_with_strip_lines(pattern: &str) -> serde_json::Value {
        serde_json::json!({
            "dylib_crate": "consumer",
            "raw_metadata": {},
            "suites": [{
                "name": "default",
                "extern_crates": ["consumer"],
                "fixture_dirs": ["tests/lihaaf/compile_fail"],
                "features": [],
                "edition": "2021",
                "dev_deps": [],
                "compile_fail_marker": "compile_fail",
                "fixture_timeout_secs": 90,
                "per_fixture_memory_mb": 1024,
                "allow_lints": [],
                "extra_substitutions": [],
                "strip_lines": [pattern],
                "strip_line_prefixes": []
            }]
        })
    }

    /// Helper that builds the minimal JSON value for a Config with
    /// `strip_line_prefixes = [pattern]` in the default suite.
    fn serde_json_config_with_strip_line_prefixes(pattern: &str) -> serde_json::Value {
        serde_json::json!({
            "dylib_crate": "consumer",
            "raw_metadata": {},
            "suites": [{
                "name": "default",
                "extern_crates": ["consumer"],
                "fixture_dirs": ["tests/lihaaf/compile_fail"],
                "features": [],
                "edition": "2021",
                "dev_deps": [],
                "compile_fail_marker": "compile_fail",
                "fixture_timeout_secs": 90,
                "per_fixture_memory_mb": 1024,
                "allow_lints": [],
                "extra_substitutions": [],
                "strip_lines": [],
                "strip_line_prefixes": [pattern]
            }]
        })
    }

    fn serde_json_config_with_build_targets(
        dev_deps: Vec<&str>,
        build_targets: Vec<&str>,
    ) -> serde_json::Value {
        serde_json::json!({
            "dylib_crate": "consumer",
            "raw_metadata": {},
            "suites": [{
                "name": "default",
                "extern_crates": ["consumer"],
                "fixture_dirs": ["tests/lihaaf/compile_fail"],
                "features": [],
                "edition": "2021",
                "dev_deps": dev_deps,
                "build_targets": build_targets,
                "compile_fail_marker": "compile_fail",
                "fixture_timeout_secs": 90,
                "per_fixture_memory_mb": 1024,
                "allow_lints": [],
                "extra_substitutions": [],
                "strip_lines": [],
                "strip_line_prefixes": []
            }]
        })
    }

    #[test]
    fn serde_deserialize_rejects_invalid_substitution_from() {
        // serde_json::from_value::<Config> with a non-path-like `from`
        // must fail, proving the `try_from` serde bypass guard is active.
        let bad_from_values = [
            "error",
            "error:",
            "expected due to this",
            "  |",
            "warning: x",
        ];
        for bad_from in &bad_from_values {
            let v = serde_json_config_with_sub(bad_from, "x");
            let result = serde_json::from_value::<Config>(v);
            assert!(
                result.is_err(),
                "serde_json::from_value should reject from={bad_from:?} \
                 but succeeded",
            );
            let msg = result.unwrap_err().to_string();
            assert!(
                msg.contains("not path-like")
                    || msg.contains("path-shaped")
                    || msg.contains("is_path_like")
                    || msg.contains("extra_substitutions"),
                "error for from={bad_from:?} should mention path validation: {msg}",
            );
        }
    }

    #[test]
    fn serde_deserialize_rejects_invalid_substitution_to_newline() {
        // `to` containing a newline must be rejected via the serde path.
        let v = serde_json_config_with_sub("/valid/path", "alpha\nbeta");
        let result = serde_json::from_value::<Config>(v);
        assert!(
            result.is_err(),
            "serde_json::from_value should reject to with newline but succeeded",
        );
        let msg = result.unwrap_err().to_string();
        assert!(
            msg.contains("newline") || msg.contains("single-line"),
            "error for newline-in-to should mention newline: {msg}",
        );
    }

    #[test]
    fn serde_deserialize_rejects_invalid_strip_lines() {
        // A strip_lines entry that is neither path-like nor banner-shaped
        // must be rejected via the serde path.
        let bad_patterns = ["error", "  |", "expected due to this", "warning: x", "foo"];
        for bad_pat in &bad_patterns {
            let v = serde_json_config_with_strip_lines(bad_pat);
            let result = serde_json::from_value::<Config>(v);
            assert!(
                result.is_err(),
                "serde_json::from_value should reject strip_lines={bad_pat:?} \
                 but succeeded",
            );
            let msg = result.unwrap_err().to_string();
            assert!(
                msg.contains("path-shaped")
                    || msg.contains("banner-shaped")
                    || msg.contains("neither")
                    || msg.contains("not path-like"),
                "error for strip_lines={bad_pat:?} should mention validation: {msg}",
            );
        }
    }

    #[test]
    fn serde_deserialize_rejects_invalid_strip_line_prefixes() {
        // A strip_line_prefixes entry that is neither path-like nor
        // banner-shaped must be rejected via the serde path.
        let bad_patterns = ["error", "  |", "expected due to this", "mismatched types"];
        for bad_pat in &bad_patterns {
            let v = serde_json_config_with_strip_line_prefixes(bad_pat);
            let result = serde_json::from_value::<Config>(v);
            assert!(
                result.is_err(),
                "serde_json::from_value should reject strip_line_prefixes={bad_pat:?} \
                 but succeeded",
            );
            let msg = result.unwrap_err().to_string();
            assert!(
                msg.contains("path-shaped")
                    || msg.contains("banner-shaped")
                    || msg.contains("neither")
                    || msg.contains("not path-like"),
                "error for strip_line_prefixes={bad_pat:?} should mention validation: {msg}",
            );
        }
    }

    #[test]
    fn serde_deserialize_rejects_invalid_build_targets() {
        let unknown = serde_json_config_with_build_targets(vec!["serde"], vec!["benches"]);
        let result = serde_json::from_value::<Config>(unknown);
        assert!(
            result.is_err(),
            "serde_json::from_value should reject unknown build_targets but succeeded",
        );
        assert!(result.unwrap_err().to_string().contains("tests"));

        let duplicate = serde_json_config_with_build_targets(vec!["serde"], vec!["tests", "tests"]);
        let result = serde_json::from_value::<Config>(duplicate);
        assert!(
            result.is_err(),
            "serde_json::from_value should reject duplicate build_targets but succeeded",
        );
        assert!(result.unwrap_err().to_string().contains("duplicate"));
    }

    #[test]
    fn serde_deserialize_rejects_build_targets_without_dev_deps() {
        let v = serde_json_config_with_build_targets(Vec::new(), vec!["tests"]);
        let result = serde_json::from_value::<Config>(v);
        assert!(
            result.is_err(),
            "serde_json::from_value should reject build_targets with empty dev_deps but succeeded",
        );
        let msg = result.unwrap_err().to_string();
        assert!(msg.contains("build_targets"));
        assert!(msg.contains("dev_deps"));
    }

    #[test]
    fn serde_deserialize_accepts_valid_build_targets() {
        let v = serde_json_config_with_build_targets(vec!["serde"], vec!["tests"]);
        let cfg = serde_json::from_value::<Config>(v).unwrap_or_else(|e| {
            panic!("serde_json::from_value should accept valid build_targets but failed: {e}")
        });
        assert_eq!(cfg.suites[0].build_targets.as_slice(), ["tests"]);
    }

    #[test]
    fn serde_deserialize_accepts_valid_substitution() {
        // Valid path-shaped `from` and single-line `to` must deserialize
        // successfully and preserve the values.
        let v = serde_json_config_with_sub("/path/$DIR", "$RUST/lib");
        let cfg = serde_json::from_value::<Config>(v).unwrap_or_else(|e| {
            panic!("serde_json::from_value should accept valid substitution but failed: {e}")
        });
        assert_eq!(cfg.suites[0].extra_substitutions.len(), 1);
        assert_eq!(cfg.suites[0].extra_substitutions[0].from, "/path/$DIR");
        assert_eq!(cfg.suites[0].extra_substitutions[0].to, "$RUST/lib");
    }

    #[test]
    fn serde_deserialize_accepts_valid_strip_pattern() {
        // Path-shaped and banner-shaped strip patterns must deserialize
        // successfully via the serde path and preserve values.
        let path_pattern = "/build/sandbox/cc-wrapper";
        let v = serde_json_config_with_strip_lines(path_pattern);
        let cfg = serde_json::from_value::<Config>(v).unwrap_or_else(|e| {
            panic!("serde_json::from_value should accept valid strip_lines but failed: {e}")
        });
        assert_eq!(cfg.suites[0].strip_lines.len(), 1);
        assert_eq!(cfg.suites[0].strip_lines[0].as_str(), path_pattern);

        let banner_pattern = "error: aborting due to 1 previous error";
        let v2 = serde_json_config_with_strip_line_prefixes(banner_pattern);
        let cfg2 = serde_json::from_value::<Config>(v2).unwrap_or_else(|e| {
            panic!("serde_json::from_value should accept valid strip_line_prefixes but failed: {e}")
        });
        assert_eq!(cfg2.suites[0].strip_line_prefixes.len(), 1);
        assert_eq!(
            cfg2.suites[0].strip_line_prefixes[0].as_str(),
            banner_pattern
        );
    }

    /// Helper that builds the minimal JSON value for a Config whose default
    /// suite has a single `extra_substitutions` entry with only a `from`
    /// field — `to` is absent — so we can exercise the "to missing" error
    /// path in `TryFrom<RawSubstitution>`.
    fn serde_json_config_with_sub_from_only(from: &str) -> serde_json::Value {
        serde_json::json!({
            "dylib_crate": "consumer",
            "raw_metadata": {},
            "suites": [{
                "name": "default",
                "extern_crates": ["consumer"],
                "fixture_dirs": ["tests/lihaaf/compile_fail"],
                "features": [],
                "edition": "2021",
                "dev_deps": [],
                "compile_fail_marker": "compile_fail",
                "fixture_timeout_secs": 90,
                "per_fixture_memory_mb": 1024,
                "allow_lints": [],
                "extra_substitutions": [{ "from": from }],
                "strip_lines": [],
                "strip_line_prefixes": []
            }]
        })
    }

    #[test]
    fn serde_and_toml_paths_agree_on_first_error_for_multiply_invalid() {
        // Input: from = "error" (not path-like) with `to` absent.  This is
        // multiply-invalid: the `from` shape is bad AND `to` is missing.
        // After the fix the TryFrom impl checks presence of both keys before
        // running shape validation, so both paths report "to is missing" as
        // the first error rather than one reporting shape and the other
        // reporting presence.

        // TOML path — via parse_str (finalize_substitutions →
        // validate_extra_substitutions).
        let toml_err = parse_str(
            r#"
            [package.metadata.lihaaf]
            dylib_crate = "consumer"
            extern_crates = ["consumer"]
            extra_substitutions = [{ from = "error" }]
        "#,
        )
        .unwrap_err();
        let toml_msg = unwrap_invalid(toml_err);

        // serde path — via serde_json::from_value::<Config>.
        let v = serde_json_config_with_sub_from_only("error");
        let serde_result = serde_json::from_value::<Config>(v);
        assert!(
            serde_result.is_err(),
            "serde_json::from_value should reject missing `to` but succeeded",
        );
        let serde_msg = serde_result.unwrap_err().to_string();

        // Both paths must agree that the first-reported failure is the
        // missing `to` key, not the non-path-like `from`.  The exact
        // wording differs between paths, so we assert on shared substrings.
        let to_missing_markers = ["to", "missing"];
        for marker in &to_missing_markers {
            assert!(
                toml_msg.contains(marker),
                "TOML-path error should reference `{marker}` but got: {toml_msg}",
            );
            assert!(
                serde_msg.contains(marker),
                "serde-path error should reference `{marker}` but got: {serde_msg}",
            );
        }
        // Neither path should fire the is_path_like guard as the first error.
        assert!(
            !toml_msg.contains("not path-like"),
            "TOML path fired is_path_like before reporting missing `to`: {toml_msg}",
        );
        assert!(
            !serde_msg.contains("not path-like"),
            "serde path fired is_path_like before reporting missing `to`: {serde_msg}",
        );
    }

    // ---- extern_crates / dev_deps entry syntax ----

    #[test]
    fn crate_specs_parse_names_and_partial_versions() {
        let spec = CrateSpec::parse("serde_json").unwrap();
        assert_eq!(spec.name, "serde_json");
        assert!(spec.version.is_none());

        let spec = CrateSpec::parse("rand-core@0.6").unwrap();
        assert_eq!(spec.name, "rand-core");
        assert_eq!(spec.crate_name(), "rand_core");
        assert_eq!(spec.version.unwrap().to_string(), "0.6");

        for (entry, shown) in [
            ("x@1", "1"),
            ("x@1.2", "1.2"),
            ("x@1.2.3", "1.2.3"),
            ("x@1.2.3-rc.1", "1.2.3-rc.1"),
            ("_x@0.0.0", "0.0.0"),
        ] {
            let spec = CrateSpec::parse(entry).unwrap_or_else(|e| panic!("{entry}: {e}"));
            assert_eq!(spec.version.unwrap().to_string(), shown, "{entry}");
        }
    }

    #[test]
    fn crate_specs_reject_malformed_entries() {
        for entry in [
            "",
            "@1.0",
            "1crate",
            "-crate",
            "has space",
            "dot.ted",
            "x@",
            "x@v1",
            "x@1.",
            "x@1..2",
            "x@1.2.3.4",
            "x@1-rc",
            "x@1.2-rc",
            "x@1.2.3-",
            "x@1.2.3+build",
            "x@1.2.3-rc+1",
            "x@99999999999999999999",
        ] {
            assert!(
                CrateSpec::parse(entry).is_err(),
                "{entry:?} must be rejected"
            );
        }
    }

    #[test]
    fn version_selectors_match_like_cargo_partial_versions() {
        let selector = |text: &str| {
            CrateSpec::parse(&format!("x@{text}"))
                .unwrap()
                .version
                .unwrap()
        };
        assert!(selector("0.6").matches("0.6.4"));
        assert!(selector("0").matches("0.6.4"));
        assert!(selector("0.6.4").matches("0.6.4"));
        assert!(selector("0.6.4").matches("0.6.4+build.7"));
        assert!(!selector("0.6").matches("0.10.1"));
        assert!(!selector("0.6.4").matches("0.6.5"));
        assert!(!selector("1").matches("0.6.4"));
        // A pre-release only matches a selector that names it.
        assert!(!selector("1.0.0").matches("1.0.0-rc.1"));
        assert!(!selector("1").matches("1.0.0-rc.1"));
        assert!(selector("1.0.0-rc.1").matches("1.0.0-rc.1"));
        assert!(!selector("1.0.0-rc.1").matches("1.0.0-rc.2"));
        assert!(!selector("1.0.0-rc.1").matches("1.0.0"));
        // Not a full version: never matches.
        assert!(!selector("1").matches("1.0"));
        assert!(!selector("1").matches("garbage"));
    }

    #[test]
    fn malformed_dev_deps_entries_are_config_invalid_at_parse_time() {
        let text = r#"
[package]
name = "consumer"
version = "0.1.0"

[package.metadata.lihaaf]
dylib_crate = "consumer"
extern_crates = ["consumer"]
dev_deps = ["serde@latest"]
"#;
        let err = parse(text, Path::new("/x/Cargo.toml")).unwrap_err();
        let Error::Session(Outcome::ConfigInvalid { message }) = err else {
            panic!("expected ConfigInvalid, got {err:?}");
        };
        assert!(
            message.contains("suite \"default\": dev_deps entry \"serde@latest\""),
            "{message}"
        );
        assert!(message.contains("MAJOR.MINOR"), "{message}");
    }

    #[test]
    fn malformed_entries_on_named_suites_are_config_invalid_at_parse_time() {
        let text = r#"
[package]
name = "consumer"
version = "0.1.0"

[package.metadata.lihaaf]
dylib_crate = "consumer"
extern_crates = ["consumer"]

[[package.metadata.lihaaf.suite]]
name = "spatial"
fixture_dirs = ["tests/spatial"]
extern_crates = ["consumer", "bad name"]
"#;
        let err = parse(text, Path::new("/x/Cargo.toml")).unwrap_err();
        let Error::Session(Outcome::ConfigInvalid { message }) = err else {
            panic!("expected ConfigInvalid, got {err:?}");
        };
        assert!(
            message.contains("suite \"spatial\": extern_crates entry \"bad name\""),
            "{message}"
        );
    }

    #[test]
    fn versioned_entries_are_accepted_at_parse_time() {
        let text = r#"
[package]
name = "consumer"
version = "0.1.0"

[package.metadata.lihaaf]
dylib_crate = "consumer"
extern_crates = ["consumer", "consumer-macros@0.1"]
dev_deps = ["rand_core@0.6", "serde"]
"#;
        let config = parse(text, Path::new("/x/Cargo.toml")).unwrap();
        assert_eq!(config.suites[0].dev_deps, ["rand_core@0.6", "serde"]);
    }
}
