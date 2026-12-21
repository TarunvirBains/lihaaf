//! Staged suite workspace builder for opted-in `dev_deps` collection.
//!
//! `session` calls this builder for suites whose `build_targets` opt into
//! collector prebuilds. Suites that omit `build_targets` stay on the default
//! dylib build path.
#![allow(dead_code)]

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use crate::config::Suite;
use crate::declarations::{Declarations, DependencyKind, WorkspaceLayout};
use crate::dylib::{self, BuildOutput};
use crate::error::{ConfigDiagnostic, Error, Outcome};
use crate::managed_fs::{ManagedDir, SourceFile};

/// The package name of the synthetic dev-dependency collector.
pub(crate) const COLLECTOR_PACKAGE: &str = "__lihaaf_dev_deps_collector";

/// The collector's whole source: a crate doc, and an `allow` for the lint
/// its unused dependencies would trigger under a caller's
/// `-D unused-crate-dependencies`.
const COLLECTOR_LIB: &str = "//! Collects the dev-dependencies a lihaaf suite's fixtures use.\n\
                             #![allow(unused_crate_dependencies)]\n";

/// Parameters needed to synthesize and build an opted-in suite workspace.
#[derive(Debug, Clone)]
pub struct BuildParams<'a> {
    /// `dylib_crate` from `[package.metadata.lihaaf]`.
    pub dylib_crate: &'a str,
    /// The final resolved suite whose `dev_deps` and `features` are built.
    pub suite: &'a crate::config::Suite,
    /// Path to the metadata crate's `Cargo.toml`.
    pub metadata_manifest_path: &'a std::path::Path,
    /// The suite-specific lihaaf target directory.
    pub target_dir: &'a std::path::Path,
    /// Captured rustc identity: its host triple is the `--target` of the
    /// build.
    pub toolchain: &'a crate::toolchain::Toolchain,
    /// The build's compiler flags (resolved once per session).
    pub rustflags: &'a crate::cargo_probe::SuiteRustflags,
}

/// A synthesized staged suite workspace, ready for [`build`].
#[derive(Debug)]
pub struct StagedWorkspace {
    plan: Synthesis,
}

impl StagedWorkspace {
    /// The staged workspace's root `Cargo.toml`, whose members — the
    /// staged dylib package and the dev-dependency collector
    /// ([`COLLECTOR_PACKAGE`]) — declare the dependencies Cargo builds.
    pub fn root_manifest(&self) -> &Path {
        &self.plan.root_manifest
    }
}

/// Validate an opted-in suite and synthesize its staged workspace: every
/// check that needs no Cargo run (the `build_targets` / `dev_deps` entry
/// guard, the `[dev-dependencies]` lookup of every `dev_deps` entry, the
/// manifest shapes the staging rewrites). The session runs this for
/// every selected suite before building any, so a configuration error in
/// one suite cannot surface after another suite already ran fixtures.
///
/// # Errors
///
/// `workspace` is the configuration package's workspace as Cargo reports
/// it ([`crate::declarations::read_workspace`]): its root manifest
/// supplies the tables the staged workspace inherits, its `Cargo.lock`
/// is copied, and a dylib crate other than the configuration package is
/// found among its members. `build_dir` is the suite's build directory,
/// opened by the session ([`BuildParams::target_dir`] is its path): the
/// staged workspace, `lihaaf-suite-workspace/` inside it, is removed,
/// recreated, and written through that handle without following links.
///
/// # Errors
///
/// [`Outcome::ConfigInvalid`] for an unsupported suite or manifest
/// shape; [`Error::Io`] / [`Error::TomlParse`] when a manifest cannot be
/// read or the staged workspace cannot be written.
pub fn prepare(
    params: &BuildParams<'_>,
    build_dir: &ManagedDir,
    workspace: &WorkspaceLayout,
    declarations: &Declarations,
) -> Result<StagedWorkspace, Error> {
    validate_entry_guard(params.suite)?;
    let plan = synthesize_workspace(
        params.dylib_crate,
        params.suite,
        params.metadata_manifest_path,
        build_dir,
        workspace,
        declarations,
    )?;
    Ok(StagedWorkspace { plan })
}

/// The `--features` values of a staged build, one per suite feature. The
/// build selects the dylib package and the collector together, so a
/// feature of the dylib package is qualified with its name
/// (`<dylib_crate>/<feature>`), which Cargo applies to that package only;
/// a dependency's feature (`serde/derive`, `serde?/std`) is already
/// qualified by its dependency and passes as written — qualifying it again
/// would put two `/` in it, which Cargo rejects.
fn staged_feature_args(features: &[crate::config::Feature], dylib_crate: &str) -> Vec<String> {
    features
        .iter()
        .map(|feature| feature.qualified_for(dylib_crate))
        .collect()
}

/// Build the staged dylib package and synthetic dev-deps collector of a
/// workspace [`prepare`] synthesized from the same `params`.
///
/// # Errors
///
/// [`Outcome::DylibBuildFailed`] when Cargo fails (with an offline-cache
/// note when that looks like the cause), and the errors of
/// [`dylib::parse_build_output`].
pub fn build(staged: &StagedWorkspace, params: &BuildParams<'_>) -> Result<BuildOutput, Error> {
    let plan = &staged.plan;

    // Same explicit host target and pinned build directory as the
    // default build path; see `dylib::BuildLayout`.
    let layout = dylib::BuildLayout::new(params.target_dir, &params.toolchain.host);
    let mut cmd = params.toolchain.cargo_command();
    cmd.arg("build")
        .arg("-p")
        .arg(params.dylib_crate)
        .arg("-p")
        .arg(COLLECTOR_PACKAGE)
        .arg("--release")
        .arg("--message-format=json-render-diagnostics")
        .arg("--manifest-path")
        .arg(&plan.root_manifest)
        .arg("--target-dir")
        .arg(params.target_dir);
    dylib::apply_layout(&mut cmd, &layout);

    for feature in staged_feature_args(&params.suite.features, params.dylib_crate) {
        cmd.arg("--features").arg(feature);
    }

    params.rustflags.apply(&mut cmd);

    // Rendered from the command itself, ready to paste.
    let invocation = crate::command_line::render(&cmd);

    let output = cmd.output().map_err(|e| Error::SubprocessSpawn {
        program: Path::new(&params.toolchain.cargo).display().to_string(),
        source: e,
    })?;

    if !output.status.success() {
        let mut stderr = String::from_utf8_lossy(&output.stderr).into_owned();
        append_offline_lockfile_note(&mut stderr, plan);
        return Err(Error::Session(Outcome::DylibBuildFailed {
            invocation,
            stderr,
        }));
    }

    let mut built = dylib::parse_build_output(
        &String::from_utf8_lossy(&output.stdout),
        params.dylib_crate,
        invocation,
        &layout,
    )?;
    // The collector exists only to make Cargo build the dev-dependencies;
    // its own (empty) library is nothing a fixture loads. It is the unit
    // built from the collector's manifest, whatever else shares its name.
    built
        .dependencies
        .exclude_manifest(&plan.collector_manifest);
    Ok(built)
}

#[derive(Debug)]
struct Synthesis {
    root_manifest: PathBuf,
    collector_manifest: PathBuf,
    staged_dylib_manifest: PathBuf,
    staged_path_dep_manifests: Vec<PathBuf>,
    copied_lockfile: Option<PathBuf>,
}

#[derive(Debug, Clone)]
struct ManifestDoc {
    path: PathBuf,
    dir: PathBuf,
    table: toml::value::Table,
}

/// The root manifest of the workspace Cargo puts the configuration
/// package in — for a package outside any workspace, the package's own
/// manifest, which is then its own root. Its root-only settings (the
/// resolver, `[profile.*]`, `[patch.*]`, `[replace]`) are the staged
/// workspace's, because the staged root replaces it.
#[derive(Debug, Clone)]
struct WorkspaceContext {
    manifest: PathBuf,
    dir: PathBuf,
    table: toml::value::Table,
    /// Whether the manifest declares `[workspace]`: a virtual workspace
    /// or a package+workspace root, rather than a lone package.
    declares_workspace: bool,
}

#[derive(Debug, Clone)]
struct StagedMember {
    package_name: String,
    source_manifest: PathBuf,
    member_dir: PathBuf,
    manifest_path: PathBuf,
}

struct SynthesisContext {
    dylib_crate: String,
    /// The root directory of the workspace Cargo reports for the
    /// configuration package, for messages.
    workspace_root: PathBuf,
    /// The manifests of that workspace's members, canonicalized: a
    /// package among them inherits (`workspace = true`) from the tables
    /// the staged root carries; any other belongs to another workspace,
    /// or to none.
    member_manifests: BTreeSet<PathBuf>,
    /// The dylib package's manifest, canonicalized: a path dependency on
    /// it — this very package, not another of its name — is rewritten to
    /// the staged dylib.
    dylib_manifest: PathBuf,
    workspace_dir: PathBuf,
    /// The staged workspace directory, opened as lihaaf's own: every file
    /// of the staged workspace is written through it.
    workspace: crate::managed_fs::OwnedDir,
    /// `[workspace.dependencies]` as the workspace root declares it,
    /// never modified: each entry is rewritten from it once.
    original_workspace_dependencies: toml::value::Table,
    /// The staged root's `[workspace.dependencies]`: the original entries,
    /// those a staged manifest refers to rewritten for the staged layout.
    workspace_dependencies: toml::value::Table,
    /// The `[workspace.dependencies]` keys already rewritten.
    rewritten_workspace_dependencies: BTreeSet<String>,
    staged_by_source: BTreeMap<PathBuf, StagedMember>,
    staged_names: BTreeMap<String, PathBuf>,
    staged_path_dep_manifests: Vec<PathBuf>,
}

fn synthesize_workspace(
    dylib_crate: &str,
    suite: &Suite,
    metadata_manifest_path: &Path,
    build_dir: &ManagedDir,
    workspace: &WorkspaceLayout,
    declarations: &Declarations,
) -> Result<Synthesis, Error> {
    validate_entry_guard(suite)?;
    if workspace.members.contains_key(COLLECTOR_PACKAGE) {
        return Err(collector_name_taken(&workspace.members[COLLECTOR_PACKAGE]));
    }

    let metadata = read_manifest(metadata_manifest_path)?;
    let metadata_package = package_name(&metadata)?;
    let workspace_context = workspace_context(workspace)?;
    let dylib_manifest =
        resolve_dylib_manifest(dylib_crate, &metadata, &workspace_context, workspace)?;
    // Every member manifest, canonicalized: Cargo reports existing files.
    let member_manifests = workspace
        .members
        .values()
        .map(|manifest| canonical_manifest_key(manifest))
        .collect::<Result<BTreeSet<_>, _>>()?;
    let workspace_name = std::ffi::OsStr::new("lihaaf-suite-workspace");
    let workspace_dir = build_dir.path().join(workspace_name);
    // The previous run's staged workspace goes only as lihaaf's own: one
    // without lihaaf's marker stops the session, whatever it holds.
    build_dir
        .remove_owned_dir(workspace_name)
        .map_err(|e| Error::owned_dir(e, "removing suite workspace", workspace_dir.clone()))?;
    let staged = build_dir
        .create_owned_dir(workspace_name)
        .map_err(|e| Error::io(e, "creating suite workspace", Some(workspace_dir.clone())))?;

    let copied_lockfile = copy_workspace_lockfile(workspace, &staged)?;

    let mut root_workspace = build_root_workspace_table(&workspace_context, dylib_crate)?;
    let workspace_dependencies = root_workspace
        .get("dependencies")
        .and_then(toml::Value::as_table)
        .cloned()
        .unwrap_or_default();

    let mut ctx = SynthesisContext {
        dylib_crate: dylib_crate.to_string(),
        workspace_root: workspace.root.clone(),
        member_manifests,
        dylib_manifest: canonical_manifest_key(&dylib_manifest.path)?,
        workspace_dir: workspace_dir.clone(),
        workspace: staged,
        original_workspace_dependencies: workspace_dependencies.clone(),
        workspace_dependencies,
        rewritten_workspace_dependencies: BTreeSet::new(),
        staged_by_source: BTreeMap::new(),
        staged_names: BTreeMap::new(),
        staged_path_dep_manifests: Vec::new(),
    };

    // The root manifest's `[patch]` and `[replace]` are the staged root's
    // (carried below); any other manifest's would be ignored as a member's.
    if canonical_manifest_key(&workspace_context.manifest)? != ctx.dylib_manifest {
        reject_member_local_overrides(&dylib_manifest.table, &dylib_manifest.dir)?;
    }
    let mut dylib_table = stage_manifest_table(&dylib_manifest, StageKind::Dylib)?;
    if metadata_package != dylib_crate {
        reject_package_workspace_split_roots(&metadata, &workspace_context)?;
    }
    // The dylib package is a member of the workspace (`dylib_crate` must
    // name one), so it inherits from the tables the staged root carries.
    ctx.rewrite_dependency_sections(
        &mut dylib_table,
        &dylib_manifest.dir,
        &workspace_dir.join("dylib"),
        CurrentPackage::Dylib,
        Inheritance::FromWorkspace,
    )?;

    let collector_dependencies =
        collector_dependencies(suite, &metadata, &dylib_manifest, &mut ctx, declarations)?;
    let collector_table = collector_manifest_table(collector_dependencies);

    if !ctx.workspace_dependencies.is_empty() {
        root_workspace.insert(
            "dependencies".to_string(),
            toml::Value::Table(ctx.workspace_dependencies.clone()),
        );
    }

    let mut root = toml::value::Table::new();
    root_workspace.insert(
        "members".to_string(),
        toml::Value::Array(workspace_members(&ctx)),
    );
    root.insert("workspace".to_string(), toml::Value::Table(root_workspace));
    carry_workspace_root_top_level(&mut root, &workspace_context, dylib_crate)?;

    let root_manifest = workspace_dir.join("Cargo.toml");
    let staged_dylib_manifest = workspace_dir.join("dylib/Cargo.toml");
    let collector_manifest = workspace_dir.join("collector/Cargo.toml");
    write_manifest(&ctx.workspace, Path::new("Cargo.toml"), &root)?;
    write_manifest(&ctx.workspace, Path::new("dylib/Cargo.toml"), &dylib_table)?;
    write_manifest(
        &ctx.workspace,
        Path::new("collector/Cargo.toml"),
        &collector_table,
    )?;
    // The collector is compiled for the target with the caller's compiler
    // flags, so a lint the caller denies must not reject a crate lihaaf
    // wrote: it carries a crate doc (`-D missing-docs`) and allows
    // `unused_crate_dependencies`, since it only names its dependencies and
    // never uses them (`-D unused-crate-dependencies`). Nothing else in it
    // can trigger a lint. A forbid (`-F`) of that lint cannot be overridden
    // and fails the staged build either way: through the lint, or through
    // the `allow` (E0453).
    write_file(
        &ctx.workspace,
        Path::new("collector/src/lib.rs"),
        COLLECTOR_LIB.as_bytes(),
    )?;

    Ok(Synthesis {
        root_manifest,
        collector_manifest,
        staged_dylib_manifest,
        staged_path_dep_manifests: ctx.staged_path_dep_manifests,
        copied_lockfile,
    })
}

fn validate_entry_guard(suite: &Suite) -> Result<(), Error> {
    let is_tests_target = suite
        .build_targets
        .as_slice()
        .iter()
        .map(String::as_str)
        .eq(["tests"]);
    if !is_tests_target {
        return Err(config_invalid(
            format!(
                "suite \"{}\" reached the staged suite build without build_targets = [\"tests\"].",
                suite.name
            ),
            "only a suite that sets build_targets = [\"tests\"] has its dev-dependencies staged; staging another suite would build a graph it never asked for.",
            "add build_targets = [\"tests\"] to the suite to stage its dev-dependencies, or leave the key out to use the ordinary build.",
        ));
    }
    if suite.dev_deps.is_empty() {
        return Err(config_invalid(
            format!(
                "suite \"{}\" sets build_targets = [\"tests\"] but has no final dev_deps.",
                suite.name
            ),
            "build_targets = [\"tests\"] collects the [dev-dependencies] that dev_deps names; with none there is no fixture dependency graph to collect.",
            "list the [dev-dependencies] its fixtures use in dev_deps, or remove build_targets from the suite.",
        ));
    }
    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StageKind {
    Dylib,
    PathDep,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CurrentPackage {
    Dylib,
    Other,
}

/// Where the `workspace = true` values of a manifest being staged come
/// from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Inheritance {
    /// The configuration package's workspace, whose tables the staged
    /// root carries: the manifest of one of its members (the dylib and
    /// configuration packages are), or a `[workspace.dependencies]` entry.
    FromWorkspace,
    /// Another workspace, or none: a path dependency that is no member.
    /// Its manifest may not inherit anything.
    Foreign,
}

/// What `manifest` (a package's `Cargo.toml`) inherits from its workspace
/// with `workspace = true`, as messages name it: `[package]` fields, the
/// `[lints]` table, and the dependencies of the tables a staged package
/// keeps (`[dependencies]`, `[build-dependencies]`, and their
/// platform-specific forms; staging drops `[dev-dependencies]`).
fn inherited_values(manifest: &toml::value::Table) -> Vec<String> {
    let inherits =
        |value: &toml::Value| value.get("workspace").and_then(toml::Value::as_bool) == Some(true);
    let mut found = Vec::new();
    if let Some(package) = manifest.get("package").and_then(toml::Value::as_table) {
        for (key, value) in package {
            if inherits(value) {
                found.push(format!("`package.{key}`"));
            }
        }
    }
    if manifest.get("lints").is_some_and(inherits) {
        found.push("`[lints]`".to_string());
    }
    let mut tables: Vec<(String, &toml::value::Table)> = Vec::new();
    for section in ["dependencies", "build-dependencies"] {
        if let Some(deps) = manifest.get(section).and_then(toml::Value::as_table) {
            tables.push((format!("[{section}]"), deps));
        }
    }
    if let Some(targets) = manifest.get("target").and_then(toml::Value::as_table) {
        for (platform, target) in targets {
            for section in ["dependencies", "build-dependencies"] {
                if let Some(deps) = target.get(section).and_then(toml::Value::as_table) {
                    tables.push((format!("[target.'{platform}'.{section}]"), deps));
                }
            }
        }
    }
    for (table, deps) in tables {
        for (key, spec) in deps {
            if inherits(spec) {
                found.push(format!("`{key}` in {table}"));
            }
        }
    }
    found
}

impl SynthesisContext {
    fn rewrite_dependency_sections(
        &mut self,
        manifest: &mut toml::value::Table,
        source_dir: &Path,
        staged_dir: &Path,
        current: CurrentPackage,
        inheritance: Inheritance,
    ) -> Result<(), Error> {
        reject_member_local_overrides(manifest, source_dir)?;
        for section in ["dependencies", "dev-dependencies", "build-dependencies"] {
            if let Some(deps) = manifest
                .get_mut(section)
                .and_then(toml::Value::as_table_mut)
            {
                self.rewrite_dependency_table(deps, source_dir, staged_dir, current, inheritance)?;
            }
        }

        if let Some(targets) = manifest
            .get_mut("target")
            .and_then(toml::Value::as_table_mut)
        {
            for (_, target) in targets.iter_mut() {
                let Some(target_table) = target.as_table_mut() else {
                    continue;
                };
                for section in ["dependencies", "dev-dependencies", "build-dependencies"] {
                    if let Some(deps) = target_table
                        .get_mut(section)
                        .and_then(toml::Value::as_table_mut)
                    {
                        self.rewrite_dependency_table(
                            deps,
                            source_dir,
                            staged_dir,
                            current,
                            inheritance,
                        )?;
                    }
                }
            }
        }
        Ok(())
    }

    fn rewrite_dependency_table(
        &mut self,
        deps: &mut toml::value::Table,
        source_dir: &Path,
        staged_dir: &Path,
        current: CurrentPackage,
        inheritance: Inheritance,
    ) -> Result<(), Error> {
        let keys = deps.keys().cloned().collect::<Vec<_>>();
        for key in keys {
            let Some(value) = deps.get_mut(&key) else {
                continue;
            };
            self.rewrite_dependency_value(
                &key,
                value,
                source_dir,
                staged_dir,
                current,
                inheritance,
            )?;
        }
        Ok(())
    }

    /// Rewrite the dependency `key` (`value`, declared in the manifest in
    /// `source_dir`) for the staged manifest in `staged_dir`: stage a path
    /// dependency, and carry the `[workspace.dependencies]` entry a
    /// `{ workspace = true }` one inherits — only for a manifest whose
    /// workspace the staged root stands for (`inheritance`).
    fn rewrite_dependency_value(
        &mut self,
        key: &str,
        value: &mut toml::Value,
        source_dir: &Path,
        staged_dir: &Path,
        current: CurrentPackage,
        inheritance: Inheritance,
    ) -> Result<(), Error> {
        match value {
            toml::Value::String(_) => {
                // A string spec is a registry dependency on the package
                // its key names.
                if key == self.dylib_crate {
                    return Err(self.self_edge_error(key, "registry"));
                }
            }
            toml::Value::Table(spec) => {
                if spec.get("workspace").and_then(toml::Value::as_bool) == Some(true) {
                    if inheritance == Inheritance::Foreign {
                        return Err(self.foreign_inheritance_error(
                            &source_dir.join("Cargo.toml"),
                            &[format!("the dependency `{key}`")],
                        ));
                    }
                    self.select_workspace_dependency(key)?;
                    return Ok(());
                }

                // The package the entry names: its `package`, else its key.
                let package = spec
                    .get("package")
                    .and_then(toml::Value::as_str)
                    .unwrap_or(key);
                let has_git = spec.contains_key("git");
                let has_path = spec.contains_key("path");
                if !has_path {
                    if package == self.dylib_crate {
                        return Err(
                            self.self_edge_error(key, if has_git { "git" } else { "registry" })
                        );
                    }
                    return Ok(());
                }

                let path = spec
                    .get("path")
                    .and_then(toml::Value::as_str)
                    .ok_or_else(|| {
                        config_invalid(
format!("path dependency `{key}` has a `path` that is not a string."),
"lihaaf reads where the dependency lives to stage it beside the dylib crate.",
"write the dependency's path as a string.",
)
                    })?;
                let dep_dir = absolutize_path(source_dir, Path::new(path));
                let dep_manifest = dep_dir.join("Cargo.toml");
                let dep = read_manifest(&dep_manifest).map_err(|e| {
                    config_invalid(
                        format!(
                            "path dependency `{key}`: lihaaf cannot read its manifest `{}`: {e}",
                            dep_manifest.display()
                        ),
                        "the staged workspace copies each path dependency's manifest.",
                        "point the dependency at a directory holding a valid Cargo.toml.",
                    )
                })?;
                // The package must have a name to be staged. A missing
                // `[package].name` is `package_name`'s only failure; this
                // message names the dependency as well.
                package_name(&dep).map_err(|_| {
                    config_invalid(
                        format!(
                            "path dependency `{key}` at `{}` has no [package].name.",
                            dep_manifest.display()
                        ),
                        "the staged workspace makes each path dependency a member, and a \
                         member needs its package name.",
                        "point the dependency at a package's directory.",
                    )
                })?;

                // A path dependency on the dylib package itself — by its
                // manifest, not its name — becomes the staged dylib.
                if canonical_manifest_key(&dep_manifest)? == self.dylib_manifest {
                    if current == CurrentPackage::Dylib {
                        return Err(config_invalid(
                            format!(
                                "the dylib crate's manifest has a path dependency `{key}` on `{}` itself.",
                                self.dylib_crate
                            ),
                            "a package cannot depend on itself, and lihaaf cannot stage the cycle.",
                            "remove the dependency from the dylib crate's manifest.",
                        ));
                    }
                    spec.insert(
                        "path".to_string(),
                        toml::Value::String(relative_path_string(staged_dir, &self.dylib_dir())?),
                    );
                    return Ok(());
                }

                let staged = self.stage_path_dependency(dep)?;
                spec.insert(
                    "path".to_string(),
                    toml::Value::String(relative_path_string(staged_dir, &staged.member_dir)?),
                );
            }
            _ => {
                return Err(config_invalid(
                    format!("dependency `{key}` is neither a version string nor a table."),
                    "Cargo reads a dependency as a version string or a table, and staged suite synthesis reads it the same way.",
                    "write the dependency as a version string (\"1.0\") or a table ({ version = \"1.0\" }).",
                ));
            }
        }
        Ok(())
    }

    /// Make the staged root's `[workspace.dependencies.<key>]` the
    /// workspace root's entry rewritten for the staged layout — once, from
    /// the original entry, however many staged manifests refer to it.
    fn select_workspace_dependency(&mut self, key: &str) -> Result<(), Error> {
        if self.rewritten_workspace_dependencies.contains(key) {
            return Ok(());
        }
        let mut value = self
            .original_workspace_dependencies
            .get(key)
            .cloned()
            .ok_or_else(|| {
                config_invalid(
format!("dependency `{key}` uses `workspace = true`, but the workspace root declares no `[workspace.dependencies.{key}]` entry to carry."),
"the staged workspace inherits only what the workspace root declares.",
format!("declare `{key}` under [workspace.dependencies] of the workspace root, or give the dependency its own spec."),
)
            })?;
        self.rewritten_workspace_dependencies
            .insert(key.to_string());
        let workspace_dir = self.workspace_dir.clone();
        self.rewrite_dependency_value(
            key,
            &mut value,
            &workspace_dir,
            &workspace_dir,
            CurrentPackage::Other,
            Inheritance::FromWorkspace,
        )?;
        self.workspace_dependencies.insert(key.to_string(), value);
        Ok(())
    }

    fn stage_path_dependency(&mut self, dep: ManifestDoc) -> Result<StagedMember, Error> {
        let canonical = canonical_manifest_key(&dep.path)?;
        if let Some(existing) = self.staged_by_source.get(&canonical) {
            return Ok(existing.clone());
        }

        let package_name = package_name(&dep)?;
        if package_name == COLLECTOR_PACKAGE {
            return Err(collector_name_taken(&dep.path));
        }
        if package_name == self.dylib_crate {
            return Err(config_invalid(
                format!(
                    "the path dependency at `{}` is a package named `{package_name}` — dylib_crate's name — but not the dylib crate itself.",
                    dep.path.display()
                ),
                "the staged workspace holds the dylib package under that name, and Cargo allows one member per name; treating this package as the dylib would build a different crate.",
                "rename one of the two packages, or remove build_targets from the suite to use the ordinary build.",
            ));
        }
        if let Some(other_source) = self.staged_names.get(&package_name)
            && other_source != &canonical
        {
            return Err(config_invalid(
                format!(
                    "two path dependencies of the staged suite are packages named `{package_name}`: `{}` and `{}`.",
                    other_source.display(),
                    canonical.display()
                ),
                "the staged workspace makes each path dependency a member, and Cargo allows one member per package name.",
                "give the packages distinct names, or remove build_targets from the suite to use the ordinary build, which keeps them where they are.",
            ));
        }

        // A package of the workspace inherits from the tables the staged
        // root carries. Any other belongs to another workspace, or to none:
        // its `workspace = true` values come from that workspace's tables,
        // which the staged workspace does not have — resolving them
        // against this one's would build another package.
        let inheritance = if self.member_manifests.contains(&canonical) {
            Inheritance::FromWorkspace
        } else {
            let inherited = inherited_values(&dep.table);
            if !inherited.is_empty() {
                return Err(self.foreign_inheritance_error(&dep.path, &inherited));
            }
            Inheritance::Foreign
        };

        // A directory named after the package and its source manifest:
        // two packages never share one, even where the filesystem folds
        // letter case or the name sanitizes to the same characters.
        let member_relative =
            Path::new("staged-path-deps").join(staged_member_dir(&package_name, &canonical));
        let member_dir = self.workspace_dir.join(&member_relative);
        let manifest_path = member_dir.join("Cargo.toml");
        let staged = StagedMember {
            package_name: package_name.clone(),
            source_manifest: canonical.clone(),
            member_dir: member_dir.clone(),
            manifest_path: manifest_path.clone(),
        };
        self.staged_by_source
            .insert(canonical.clone(), staged.clone());
        self.staged_names.insert(package_name, canonical);

        reject_member_local_overrides(&dep.table, &dep.dir)?;
        let mut table = stage_manifest_table(&dep, StageKind::PathDep)?;
        self.rewrite_dependency_sections(
            &mut table,
            &dep.dir,
            &member_dir,
            CurrentPackage::Other,
            inheritance,
        )?;
        write_manifest(&self.workspace, &member_relative.join("Cargo.toml"), &table)?;
        self.staged_path_dep_manifests.push(manifest_path);

        Ok(staged)
    }

    fn dylib_dir(&self) -> PathBuf {
        self.workspace_dir.join("dylib")
    }

    /// The `CONFIG_INVALID` error for the manifest `manifest`, which is no
    /// member of the configuration package's workspace, inheriting
    /// `inherited` (`workspace = true`) from a workspace of its own.
    fn foreign_inheritance_error(&self, manifest: &Path, inherited: &[String]) -> Error {
        config_invalid(
            format!(
                "the staged suite would stage the path dependency at `{}`, which inherits {} \
                 (`workspace = true`) but is not a member of the workspace at `{}`.",
                manifest.display(),
                inherited.join(", "),
                self.workspace_root.display(),
            ),
            "a package inherits from its own workspace's tables; the staged workspace carries \
             only the configuration package's workspace, so it would resolve those values \
             against another workspace's tables — another dependency, edition, or lint level \
             than the package's own build.",
            "make the package a member of that workspace, give it its own values instead of \
             `workspace = true`, or remove build_targets from the suite to use the ordinary \
             build, which keeps it where it is.",
        )
    }

    /// The `CONFIG_INVALID` error for a `source` (registry or git)
    /// dependency `key` on the dylib package itself.
    fn self_edge_error(&self, key: &str, source: &str) -> Error {
        config_invalid(
            format!(
                "the {source} dependency `{key}` names dylib_crate `{}` from a {source} source.",
                self.dylib_crate
            ),
            format!(
                "the staged suite builds the dylib package from this workspace; a second build of it from a {source} source would put two crates named `{}` in one graph.",
                self.dylib_crate
            ),
            "point the dependency at the workspace's package with `path`, or remove build_targets from the suite.",
        )
    }
}

/// The staged directory name of the path dependency `package_name` whose
/// manifest is `manifest` (canonical): the sanitized name and the first
/// twelve hex digits of the manifest path's SHA-256.
fn staged_member_dir(package_name: &str, manifest: &Path) -> String {
    let digest = crate::util::sha256_bytes(manifest.as_os_str().as_encoded_bytes());
    format!("{}-{}", sanitize_member_dir(package_name), &digest[..12])
}

/// The `CONFIG_INVALID` error for a package named like the synthetic
/// dev-dependency collector, which the staged workspace needs the name of.
fn collector_name_taken(manifest: &Path) -> Error {
    config_invalid(
        format!(
            "the package at `{}` is named `{COLLECTOR_PACKAGE}`, the name of the package lihaaf writes to collect a staged suite's dev-dependencies.",
            manifest.display()
        ),
        "Cargo allows one package of a name in the staged workspace, and lihaaf could not tell its collector from this package.",
        "rename the package.",
    )
}

/// The collector's `[dependencies]`: the top-level `[dev-dependencies]`
/// entries of the configuration's package that `suite.dev_deps` names,
/// copied with their specs (renames included) and path dependencies
/// staged.
///
/// Which entries an entry names comes from the declarations Cargo
/// reports for the configuration package (`cargo metadata`, inheritance
/// from `[workspace.dependencies]` already resolved, so an inherited
/// rename is known by its package): the entry with that key, else every
/// renamed entry of that package. All of them are collected — choosing
/// one by its `@<version>` needs the versions Cargo resolves, so that
/// choice is made after the build, with the same rules as every other
/// declared dependency (see `crate::dylib::DependencyArtifacts`). Fixtures
/// then receive the crate under the name Cargo would give it (the key of a
/// renamed entry, the library name otherwise), so a package whose library
/// name differs (`pkg-a` with `[lib] name = "liba"`) is listed as `pkg-a`
/// and imported as `liba`.
fn collector_dependencies(
    suite: &Suite,
    metadata: &ManifestDoc,
    dylib: &ManifestDoc,
    ctx: &mut SynthesisContext,
    declarations: &Declarations,
) -> Result<toml::value::Table, Error> {
    let dev_deps = metadata
        .table
        .get("dev-dependencies")
        .and_then(toml::Value::as_table)
        .cloned()
        .unwrap_or_default();
    let declared: Vec<&crate::declarations::DeclaredDependency> = declarations
        .configuration_package()
        .map(|package| {
            package
                .dependencies
                .iter()
                .filter(|dep| dep.kind == DependencyKind::Dev && dep.target.is_none())
                .collect()
        })
        .unwrap_or_default();
    let mut out = toml::value::Table::new();

    for entry in &suite.dev_deps {
        let spec = crate::config::CrateSpec::parse(entry).map_err(|reason| {
            config_invalid(
format!("suite \"{}\": dev_deps entry \"{entry}\" is not a crate name with an optional `@<version>`: {reason}.", suite.name),
"lihaaf collects the [dev-dependencies] entry an entry names.",
"write the entry as a [dev-dependencies] key, optionally followed by `@<version>`.",
)
        })?;
        let crate_name = spec.crate_name();
        let by_key: Vec<_> = declared
            .iter()
            .filter(|dep| dep.has_key(&crate_name))
            .collect();
        let named: Vec<_> = if by_key.is_empty() {
            declared
                .iter()
                .filter(|dep| dep.renames_package(&crate_name))
                .collect()
        } else {
            by_key
        };
        if named.is_empty() {
            return Err(missing_dev_dependency(
                suite, entry, &spec.name, metadata, dylib, &dev_deps, ctx,
            ));
        }
        for dep in named {
            let key = toml_key(&dev_deps, dep.key()).ok_or_else(|| {
                config_invalid(
format!("Cargo reports the [dev-dependencies] entry `{}` of `{}`, but its manifest has no such key.", dep.key(), metadata.path.display()),
"lihaaf copies the entry's spec from the manifest.",
"run lihaaf again once the manifest stops changing.",
)
            })?;
            if out.contains_key(&key) {
                continue;
            }
            let mut spec = dev_deps[&key].clone();
            reject_optional_dev_dep(&key, &spec)?;
            // The configuration package is a member of the workspace.
            ctx.rewrite_dependency_value(
                &key,
                &mut spec,
                &metadata.dir,
                &ctx.workspace_dir.join("collector"),
                CurrentPackage::Other,
                Inheritance::FromWorkspace,
            )?;
            out.insert(key, spec);
        }
    }

    Ok(out)
}

/// The key of `table` that is `key`, or — as Cargo treats `-` and `_` in
/// names alike — the one equal to it but for those.
fn toml_key(table: &toml::value::Table, key: &str) -> Option<String> {
    if table.contains_key(key) {
        return Some(key.to_string());
    }
    let normalized = key.replace('-', "_");
    table
        .keys()
        .find(|candidate| candidate.replace('-', "_") == normalized)
        .cloned()
}

/// The `CONFIG_INVALID` error for a `dev_deps` entry that names no
/// top-level `[dev-dependencies]` entry, with the most specific fix: the
/// key whose library the entry names, `extern_crates` for a dependency of
/// the dylib, or the keys there are. An inherited entry says so, with a
/// way out that the configuration accepts.
fn missing_dev_dependency(
    suite: &Suite,
    entry: &str,
    name: &str,
    metadata: &ManifestDoc,
    dylib: &ManifestDoc,
    dev_deps: &toml::value::Table,
    ctx: &SynthesisContext,
) -> Error {
    let why = "with build_targets = [\"tests\"], lihaaf builds exactly the \
               [dev-dependencies] entries dev_deps names, so each entry must name one — by its \
               key, or by the package name of a renamed entry.";
    let note = if suite.inherited.dev_deps {
        format!(
            "\nNote: suite \"{suite_name}\" has no dev_deps of its own and inherits the top-level \
             [package.metadata.lihaaf] list, which is where \"{entry}\" comes from. Give the suite \
             its own dev_deps listing only the [dev-dependencies] its fixtures use (a \
             build_targets = [\"tests\"] suite needs at least one), or drop build_targets from the \
             suite.",
            suite_name = suite.name,
        )
    } else {
        String::new()
    };
    // The notes come as "\nNote: ..." or nothing; each becomes a line of
    // its own after the fix.
    let with_notes = |diagnostic: ConfigDiagnostic| {
        [
            note.as_str(),
            dylib::only_dev_dep_note(suite, entry).as_str(),
        ]
        .into_iter()
        .filter_map(|tail| tail.strip_prefix('\n'))
        .fold(diagnostic, |diagnostic, line| diagnostic.detail(line))
        .into_error()
    };
    if target_specific_dev_dep_exists(&metadata.table, name) {
        return with_notes(ConfigDiagnostic::new(
            format!(
                "suite \"{suite_name}\": dev_deps entry \"{entry}\" exists only in \
                 target-specific dev-dependencies of `{manifest}`; staged suite workspaces build \
                 only top-level [dev-dependencies].",
                suite_name = suite.name,
                manifest = metadata.path.display(),
            ),
            why,
            "declare it in the top-level [dev-dependencies] table, or remove the entry.",
        ));
    }
    let dylib_crate = &ctx.dylib_crate;
    let fix = match library_owner(dev_deps, name, metadata, ctx) {
        Some(owner) => format!(
            "`{name}` is the library of the [dev-dependencies] entry `{key}`; list \"{key}\" \
             instead (fixtures import it as `{imported_as}`).",
            key = owner.key,
            imported_as = owner.imported_as,
        ),
        None => match dylib_dependency_key(dylib, name) {
            Some(key) => format!(
                "`{name}` is a dependency of `{dylib_crate}` (`{key}` in its \
                 [dependencies]); move it from dev_deps to extern_crates, whose entries resolve \
                 against `{dylib_crate}`'s dependencies, or remove the entry."
            ),
            None if dev_deps.is_empty() => format!(
                "declare the crate in [dev-dependencies], move the entry to extern_crates if \
                 `{dylib_crate}` depends on the crate, or remove the entry."
            ),
            None => format!(
                "list one of the [dev-dependencies] keys ({keys}), declare the crate in \
                 [dev-dependencies], move the entry to extern_crates if `{dylib_crate}` depends on \
                 the crate, or remove the entry.",
                keys = dev_deps
                    .keys()
                    .map(|key| format!("`{key}`"))
                    .collect::<Vec<_>>()
                    .join(", "),
            ),
        },
    };
    with_notes(ConfigDiagnostic::new(
        format!(
            "suite \"{suite_name}\": dev_deps entry \"{entry}\" names no top-level \
             [dev-dependencies] entry of `{manifest}`.",
            suite_name = suite.name,
            manifest = metadata.path.display(),
        ),
        why,
        fix,
    ))
}

/// The `[dev-dependencies]` entry [`library_owner`] found.
struct LibraryOwner {
    /// Its key.
    key: String,
    /// The name fixtures import it under: the key of a renamed entry,
    /// the library name otherwise (rustc spelling).
    imported_as: String,
}

/// The path `[dev-dependencies]` entry (direct or through
/// `{ workspace = true }`) whose library is named `name`, if any. Only
/// path dependencies can be checked before Cargo runs; a manifest that
/// cannot be read here just yields no suggestion, since this only
/// sharpens an error that is reported either way.
fn library_owner(
    dev_deps: &toml::value::Table,
    name: &str,
    metadata: &ManifestDoc,
    ctx: &SynthesisContext,
) -> Option<LibraryOwner> {
    let normalized = name.replace('-', "_");
    dev_deps.iter().find_map(|(key, spec)| {
        let path = match spec.get("path").and_then(toml::Value::as_str) {
            Some(path) => absolutize_path(&metadata.dir, Path::new(path)),
            None if spec.get("workspace").and_then(toml::Value::as_bool) == Some(true) => {
                let path = ctx.workspace_dependencies.get(key)?.get("path")?.as_str()?;
                absolutize_path(&ctx.workspace_dir, Path::new(path))
            }
            None => return None,
        };
        let manifest = read_manifest(&path.join("Cargo.toml")).ok()?;
        let package = package_name(&manifest).ok()?;
        let library = manifest
            .table
            .get("lib")
            .and_then(|lib| lib.get("name"))
            .and_then(toml::Value::as_str)
            .map_or_else(|| package.clone(), str::to_string)
            .replace('-', "_");
        // Cargo hands a renamed dependency to the package's tests under
        // its key, whatever its library is called.
        let renamed = key.replace('-', "_") != package.replace('-', "_");
        (library == normalized).then(|| LibraryOwner {
            key: key.clone(),
            imported_as: if renamed {
                key.replace('-', "_")
            } else {
                library
            },
        })
    })
}

/// The key of the dylib manifest's `[dependencies]` entry (top-level or
/// platform-specific) that `name` names by key or, for a renamed entry,
/// by package name.
fn dylib_dependency_key(dylib: &ManifestDoc, name: &str) -> Option<String> {
    let normalized = name.replace('-', "_");
    let names = |key: &str, spec: &toml::Value| {
        key.replace('-', "_") == normalized
            || spec
                .get("package")
                .and_then(toml::Value::as_str)
                .is_some_and(|package| package.replace('-', "_") == normalized)
    };
    let top_level = dylib
        .table
        .get("dependencies")
        .and_then(toml::Value::as_table)
        .into_iter();
    let per_target = dylib
        .table
        .get("target")
        .and_then(toml::Value::as_table)
        .into_iter()
        .flat_map(|targets| targets.values())
        .filter_map(|target| target.get("dependencies").and_then(toml::Value::as_table));
    top_level
        .chain(per_target)
        .flat_map(|deps| deps.iter())
        .find(|(key, spec)| names(key, spec))
        .map(|(key, _)| key.clone())
}

fn collector_manifest_table(dependencies: toml::value::Table) -> toml::value::Table {
    let mut package = toml::value::Table::new();
    package.insert(
        "name".to_string(),
        toml::Value::String(COLLECTOR_PACKAGE.to_string()),
    );
    package.insert(
        "version".to_string(),
        toml::Value::String("0.0.0".to_string()),
    );
    package.insert(
        "edition".to_string(),
        toml::Value::String("2021".to_string()),
    );
    package.insert("publish".to_string(), toml::Value::Boolean(false));

    let mut lib = toml::value::Table::new();
    lib.insert(
        "path".to_string(),
        toml::Value::String("src/lib.rs".to_string()),
    );

    let mut root = toml::value::Table::new();
    root.insert("package".to_string(), toml::Value::Table(package));
    root.insert("lib".to_string(), toml::Value::Table(lib));
    root.insert("dependencies".to_string(), toml::Value::Table(dependencies));
    root
}

fn stage_manifest_table(
    manifest: &ManifestDoc,
    kind: StageKind,
) -> Result<toml::value::Table, Error> {
    reject_build_script(manifest)?;

    let mut table = manifest.table.clone();
    table.remove("bin");
    table.remove("example");
    table.remove("test");
    table.remove("bench");
    table.remove("dev-dependencies");
    table.remove("workspace");
    table.remove("patch");
    table.remove("replace");
    // Platform-specific dev-dependencies too: a staged package builds no
    // tests, and Cargo would resolve (and need the sources of) them.
    if let Some(targets) = table.get_mut("target").and_then(toml::Value::as_table_mut) {
        for (_, target) in targets.iter_mut() {
            if let Some(target) = target.as_table_mut() {
                target.remove("dev-dependencies");
            }
        }
        targets.retain(|_, target| target.as_table().is_none_or(|t| !t.is_empty()));
        if targets.is_empty() {
            table.remove("target");
        }
    }
    table
        .entry("dependencies".to_string())
        .or_insert_with(|| toml::Value::Table(toml::value::Table::new()));

    if let Some(package) = table.get_mut("package").and_then(toml::Value::as_table_mut) {
        package.remove("workspace");
        for key in ["autobins", "autoexamples", "autotests", "autobenches"] {
            package.insert(key.to_string(), toml::Value::Boolean(false));
        }
    }

    let lib_path = table
        .get("lib")
        .and_then(toml::Value::as_table)
        .and_then(|lib| lib.get("path"))
        .and_then(toml::Value::as_str)
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("src/lib.rs"));
    let absolute_lib_path = absolutize_path(&manifest.dir, &lib_path);

    let lib = table
        .entry("lib".to_string())
        .or_insert_with(|| toml::Value::Table(toml::value::Table::new()))
        .as_table_mut()
        .ok_or_else(|| {
            config_invalid(
format!("`[lib]` in `{}` is not a table.", manifest.path.display()),
"Cargo reads `[lib]` as a table, and lihaaf rewrites its path there to stage the package.",
"write `[lib]` as a table.",
)
        })?;
    lib.insert(
        "path".to_string(),
        toml::Value::String(toml_path(&absolute_lib_path)?),
    );
    if kind == StageKind::Dylib {
        ensure_dylib_crate_types(lib);
    }

    Ok(table)
}

fn ensure_dylib_crate_types(lib: &mut toml::value::Table) {
    let mut seen = BTreeSet::new();
    let mut values = Vec::new();
    for required in ["rlib", "dylib"] {
        seen.insert(required.to_string());
        values.push(toml::Value::String(required.to_string()));
    }
    if let Some(existing) = lib.get("crate-type").and_then(toml::Value::as_array) {
        for value in existing {
            let Some(kind) = value.as_str() else {
                continue;
            };
            if seen.insert(kind.to_string()) {
                values.push(toml::Value::String(kind.to_string()));
            }
        }
    }
    lib.insert("crate-type".to_string(), toml::Value::Array(values));
}

/// The staged root's `[workspace]` table, before its members and rewritten
/// dependencies: the root manifest's inheritable tables, with their paths
/// absolute, and the resolver the root's workspace builds with, written
/// out (see [`effective_resolver`]) — the staged root is a virtual
/// workspace, whose own default would be resolver 1.
fn build_root_workspace_table(
    ctx: &WorkspaceContext,
    _dylib_crate: &str,
) -> Result<toml::value::Table, Error> {
    let mut workspace = toml::value::Table::new();
    if ctx.declares_workspace {
        let source_ws = ctx
            .table
            .get("workspace")
            .and_then(toml::Value::as_table)
            .ok_or_else(|| {
                config_invalid(
format!("`{}` was identified as a workspace root but has no [workspace] table.", ctx.manifest.display()),
"the staged workspace carries the root's [workspace] settings, so the manifest must still be the workspace root Cargo reported.",
"run lihaaf again once the manifest stops changing.",
)
            })?;
        for key in ["resolver", "package", "lints", "metadata", "dependencies"] {
            if let Some(value) = source_ws.get(key).cloned() {
                workspace.insert(key.to_string(), value);
            }
        }
        if let Some(package) = workspace
            .get_mut("package")
            .and_then(toml::Value::as_table_mut)
        {
            absolutize_workspace_package_paths(package, &ctx.dir)?;
        }
        if let Some(deps) = workspace
            .get_mut("dependencies")
            .and_then(toml::Value::as_table_mut)
        {
            absolutize_dependency_table_paths(deps, &ctx.dir)?;
        }
    }
    workspace.insert(
        "resolver".to_string(),
        toml::Value::String(effective_resolver(ctx)?),
    );
    Ok(workspace)
}

/// The feature resolver the workspace whose root manifest is `ctx`
/// builds with, as Cargo picks it: `[workspace] resolver`, else for a
/// root that is a package its `[package] resolver` or the one its edition
/// implies (`1` for 2015 and 2018, `2` for 2021, `3` for 2024), else —
/// a virtual workspace that names none — `1`.
///
/// # Errors
///
/// [`Outcome::ConfigInvalid`] when the resolver is not a string, or the
/// edition is not one whose resolver lihaaf knows: the staged root must
/// name the resolver explicitly, and a guess could change the features
/// every package is built with.
fn effective_resolver(ctx: &WorkspaceContext) -> Result<String, Error> {
    let not_a_string = |key: &str| {
        config_invalid(
            format!("`{key}` in `{}` is not a string.", ctx.manifest.display()),
            "the staged workspace builds with the resolver the workspace builds with, so lihaaf \
             reads it there.",
            format!("write `{key}` as a string, such as \"2\"."),
        )
    };
    let workspace = ctx.table.get("workspace").and_then(toml::Value::as_table);
    if let Some(resolver) = workspace.and_then(|ws| ws.get("resolver")) {
        return resolver
            .as_str()
            .map(str::to_string)
            .ok_or_else(|| not_a_string("workspace.resolver"));
    }
    let Some(package) = ctx.table.get("package").and_then(toml::Value::as_table) else {
        return Ok("1".to_string());
    };
    if let Some(resolver) = package.get("resolver") {
        return resolver
            .as_str()
            .map(str::to_string)
            .ok_or_else(|| not_a_string("package.resolver"));
    }
    let edition = match package.get("edition") {
        None => toml::Value::String("2015".to_string()),
        Some(edition) if edition.get("workspace").and_then(toml::Value::as_bool) == Some(true) => {
            workspace
                .and_then(|ws| ws.get("package"))
                .and_then(|package| package.get("edition"))
                .cloned()
                .unwrap_or_else(|| toml::Value::String("2015".to_string()))
        }
        Some(edition) => edition.clone(),
    };
    match edition.as_str() {
        Some("2015" | "2018") => Ok("1".to_string()),
        Some("2021") => Ok("2".to_string()),
        Some("2024") => Ok("3".to_string()),
        _ => Err(config_invalid(
            format!(
                "the root package of the workspace at `{}` has the edition {edition}, whose \
                 resolver lihaaf does not know, and names no resolver.",
                ctx.dir.display()
            ),
            "the staged workspace builds with the resolver the workspace builds with, which \
             Cargo takes from the root package's edition when nothing names it; a guess could \
             change the features every package is built with.",
            "set `resolver` in the root manifest's [workspace] or [package] table, or remove \
             build_targets from the suite to use the ordinary build.",
        )),
    }
}

/// Carry the root manifest's root-only tables — `[replace]`,
/// `[profile.*]`, and `[patch.*]`, paths made absolute — into the staged
/// root, which replaces it: for a lone package its own, which Cargo
/// applies because it is its own workspace root.
fn carry_workspace_root_top_level(
    staged_root: &mut toml::value::Table,
    ctx: &WorkspaceContext,
    dylib_crate: &str,
) -> Result<(), Error> {
    if let Some(mut replace) = ctx.table.get("replace").cloned() {
        absolutize_replace_paths(&mut replace, &ctx.dir)?;
        staged_root.insert("replace".to_string(), replace);
    }
    if let Some(value) = ctx.table.get("profile").cloned() {
        staged_root.insert("profile".to_string(), value);
    }

    if let Some(patch) = ctx.table.get("patch").cloned() {
        let mut patch = patch.as_table().cloned().ok_or_else(|| {
            config_invalid(
format!("`[patch]` in `{}` is not a table.", ctx.manifest.display()),
"the staged workspace carries the root's [patch] entries, which Cargo reads as one table per registry.",
"write [patch] as Cargo does: a [patch.<registry>] table for each registry.",
)
        })?;
        for (_, registry) in patch.iter_mut() {
            let entries = registry.as_table_mut().ok_or_else(|| {
                config_invalid(
format!("a `[patch]` registry in `{}` is not a table.", ctx.manifest.display()),
"the staged workspace carries the root's [patch] entries, which Cargo reads as one table per registry.",
"write each registry as a table, such as [patch.crates-io].",
)
            })?;
            let keys = entries.keys().cloned().collect::<Vec<_>>();
            for key in keys {
                let Some(entry) = entries.get_mut(&key) else {
                    continue;
                };
                if key == dylib_crate
                    || entry
                        .as_table()
                        .and_then(|t| t.get("package"))
                        .and_then(toml::Value::as_str)
                        == Some(dylib_crate)
                {
                    return Err(config_invalid(
                        format!(
                            "the workspace-root [patch] entry `{key}` names dylib_crate `{dylib_crate}`."
                        ),
                        "the staged suite builds the dylib package from this workspace; a patch for it would replace the crate lihaaf builds with another.",
                        format!(
                            "remove the patch for `{dylib_crate}`, or remove build_targets from the suite to use the ordinary build."
                        ),
                    ));
                }
                if let Some(table) = entry.as_table_mut()
                    && let Some(path) = table.get("path").and_then(toml::Value::as_str)
                {
                    table.insert(
                        "path".to_string(),
                        toml::Value::String(toml_path(&absolutize_path(
                            &ctx.dir,
                            Path::new(path),
                        ))?),
                    );
                }
            }
        }
        staged_root.insert("patch".to_string(), toml::Value::Table(patch));
    }
    Ok(())
}

fn workspace_members(ctx: &SynthesisContext) -> Vec<toml::Value> {
    let mut members = vec![
        toml::Value::String("dylib".to_string()),
        toml::Value::String("collector".to_string()),
    ];
    for staged in ctx.staged_by_source.values() {
        members.push(toml::Value::String(format!(
            "staged-path-deps/{}",
            staged
                .member_dir
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or(&staged.package_name)
        )));
    }
    members
}

/// Cargo itself rejects `optional = true` in `[dev-dependencies]`; this
/// names the entry before Cargo's less specific error does.
fn reject_optional_dev_dep(key: &str, spec: &toml::Value) -> Result<(), Error> {
    if spec.get("optional").and_then(toml::Value::as_bool) == Some(true) {
        return Err(config_invalid(
            format!(
                "the [dev-dependencies] entry `{key}` is marked `optional = true`, which Cargo does not support for dev-dependencies."
            ),
            "Cargo rejects an optional dev-dependency, so the staged build would fail.",
            format!("remove `optional = true` from `{key}`."),
        ));
    }
    Ok(())
}

fn reject_build_script(manifest: &ManifestDoc) -> Result<(), Error> {
    let package = manifest
        .table
        .get("package")
        .and_then(toml::Value::as_table)
        .ok_or_else(|| {
            config_invalid(
                format!("`{}` has no [package] table.", manifest.path.display()),
                "lihaaf stages packages, and a manifest without [package] is not one.",
                "point the dependency at a package's directory.",
            )
        })?;
    match package.get("build") {
        Some(toml::Value::Boolean(false)) => Ok(()),
        Some(_) => Err(build_script_unsupported(
            &package_name(manifest)?,
            &manifest.path,
        )),
        None if manifest.dir.join("build.rs").exists() => Err(build_script_unsupported(
            &package_name(manifest)?,
            &manifest.dir.join("build.rs"),
        )),
        None => Ok(()),
    }
}

/// The `CONFIG_INVALID` error for a staged package with a build script.
fn build_script_unsupported(package: &str, at: &Path) -> Error {
    config_invalid(
        format!(
            "the staged suite would stage package `{package}`, which has a build script ({}).",
            at.display()
        ),
        "a staged package is built from a copy of its manifest in another directory, and a build script that reads files beside its manifest would find other files there — the build would differ from the package's own.",
        "remove build_targets from the suite to use the ordinary build, or make the package a registry or git dependency, which is not staged.",
    )
}

fn reject_member_local_overrides(
    manifest: &toml::value::Table,
    source_dir: &Path,
) -> Result<(), Error> {
    if manifest.contains_key("patch") {
        return Err(config_invalid(
            format!(
                "member-local [patch.*] in `{}` is not supported by staged suite workspaces.",
                source_dir.join("Cargo.toml").display()
            ),
            "Cargo applies [patch] only from the workspace root; in the staged workspace this package is a member, so its patch would be ignored and the build would differ from the package's own.",
            "move the patch to the workspace root's manifest, or remove build_targets from the suite to use the ordinary build.",
        ));
    }
    if manifest.contains_key("replace") {
        return Err(config_invalid(
            format!(
                "member-local [replace] in `{}` is not supported by staged suite workspaces.",
                source_dir.join("Cargo.toml").display()
            ),
            "Cargo applies [replace] only from the workspace root; in the staged workspace this package is a member, so its replacement would be ignored and the build would differ from the package's own.",
            "move the replacement to the workspace root's manifest, or remove build_targets from the suite to use the ordinary build.",
        ));
    }
    Ok(())
}

fn reject_self_edges_in_dependency_table(
    deps: &toml::value::Table,
    dylib_crate: &str,
) -> Result<(), Error> {
    for (key, value) in deps {
        let package = value
            .as_table()
            .and_then(|t| t.get("package"))
            .and_then(toml::Value::as_str);
        let is_path = value
            .as_table()
            .and_then(|t| t.get("path"))
            .and_then(toml::Value::as_str)
            .is_some();
        if !is_path && (key == dylib_crate || package == Some(dylib_crate)) {
            return Err(config_invalid(
                format!(
                    "workspace dependency `{key}` names dylib_crate `{dylib_crate}` through a registry or git source."
                ),
                format!(
                    "the staged suite builds the dylib package from this workspace; a second build of it from another source would put two crates named `{dylib_crate}` in one graph."
                ),
                "point the dependency at the workspace's package with `path`, or remove build_targets from the suite.",
            ));
        }
    }
    Ok(())
}

fn absolutize_workspace_package_paths(
    package: &mut toml::value::Table,
    base: &Path,
) -> Result<(), Error> {
    for key in ["readme", "license-file"] {
        if let Some(value) = package.get_mut(key) {
            match value {
                toml::Value::String(path) => {
                    *path = toml_path(&absolutize_path(base, Path::new(path)))?;
                }
                toml::Value::Boolean(_) if key == "readme" => {}
                _ => {
                    return Err(config_invalid(
                        format!(
                            "workspace.package.{key} must be a path string{}.",
                            if key == "readme" { " or a boolean" } else { "" }
                        ),
                        "the staged workspace carries [workspace.package] to its members with the path made absolute, so lihaaf reads the path.",
                        format!(
                            "write {key} as a path string{}.",
                            if key == "readme" { " or a boolean" } else { "" }
                        ),
                    ));
                }
            }
        }
    }
    Ok(())
}

fn absolutize_replace_paths(value: &mut toml::Value, base: &Path) -> Result<(), Error> {
    let replace = value.as_table_mut().ok_or_else(|| {
        config_invalid(
"[replace] is not a table.",
"the staged workspace carries [replace] with its paths made absolute, and Cargo reads [replace] as a table of package specs.",
"write [replace] as a table.",
)
    })?;
    for (key, entry) in replace.iter_mut() {
        let table = entry.as_table_mut().ok_or_else(|| {
            config_invalid(
format!("[replace] entry `{key}` is not a table."),
"the staged workspace carries [replace] with its paths made absolute, and Cargo reads each entry as a table.",
"write the entry as a table, such as { path = \"...\" }.",
)
        })?;
        if let Some(path) = table.get("path").and_then(toml::Value::as_str) {
            table.insert(
                "path".to_string(),
                toml::Value::String(toml_path(&absolutize_path(base, Path::new(path)))?),
            );
        } else if table.contains_key("path") {
            return Err(config_invalid(
                format!("[replace] entry `{key}` has a `path` that is not a string."),
                "lihaaf makes the path absolute so the staged workspace finds the same package.",
                "write the path as a string.",
            ));
        }
    }
    Ok(())
}

fn absolutize_dependency_table_paths(
    deps: &mut toml::value::Table,
    base: &Path,
) -> Result<(), Error> {
    for (key, value) in deps {
        let Some(table) = value.as_table_mut() else {
            continue;
        };
        if let Some(path) = table.get("path").and_then(toml::Value::as_str) {
            table.insert(
                "path".to_string(),
                toml::Value::String(toml_path(&absolutize_path(base, Path::new(path)))?),
            );
        } else if table.contains_key("path") {
            return Err(config_invalid(
                format!("dependency `{key}` has a `path` that is not a string."),
                "lihaaf makes the path absolute so the staged workspace finds the same package.",
                "write the path as a string.",
            ));
        }
    }
    Ok(())
}

fn target_specific_dev_dep_exists(root: &toml::value::Table, dep: &str) -> bool {
    root.get("target")
        .and_then(toml::Value::as_table)
        .map(|targets| {
            targets.values().any(|target| {
                target
                    .get("dev-dependencies")
                    .and_then(toml::Value::as_table)
                    .is_some_and(|deps| deps.contains_key(dep))
            })
        })
        .unwrap_or(false)
}

fn resolve_dylib_manifest(
    dylib_crate: &str,
    metadata: &ManifestDoc,
    context: &WorkspaceContext,
    workspace: &WorkspaceLayout,
) -> Result<ManifestDoc, Error> {
    if package_name(metadata)? == dylib_crate {
        return Ok(metadata.clone());
    }
    if !context.declares_workspace {
        return Err(config_invalid(
            format!(
                "dylib_crate `{dylib_crate}` differs from metadata package `{}`, but Cargo places that package in no workspace (its workspace root is {}), so lihaaf cannot find the dylib crate for the split-crate shape.",
                package_name(metadata)?,
                workspace.root.display()
            ),
            "the staged suite finds the dylib crate's manifest among the members of the configuration package's workspace.",
            "set dylib_crate to the package that holds [package.metadata.lihaaf], or make both packages members of one workspace.",
        ));
    };
    if context.table.contains_key("package") {
        return Err(config_invalid(
            format!(
                "dylib_crate `{dylib_crate}` differs from the metadata package, but workspace root `{}` also has [package]; package+workspace split-crate roots are not supported by the staged suite workspace resolver.",
                context.manifest.display()
            ),
            "the staged workspace replaces the workspace root, and a root that is also a package cannot be split into the staged dylib member and the configuration package.",
            "put [package.metadata.lihaaf] in the dylib crate's own manifest, or remove build_targets from the suite to use the ordinary build.",
        ));
    }

    let manifest = workspace.members.get(dylib_crate).ok_or_else(|| {
        config_invalid(
format!("dylib_crate `{dylib_crate}` is not a member of the workspace at `{}`; its members are {}.", context.manifest.display(), workspace.members.keys().map(|name| format!("`{name}`")).collect::<Vec<_>>().join(", ")),
"the staged suite builds dylib_crate from the workspace's members.",
"set dylib_crate to one of the members listed.",
)
    })?;
    read_manifest(manifest)
}

fn reject_package_workspace_split_roots(
    metadata: &ManifestDoc,
    workspace: &WorkspaceContext,
) -> Result<(), Error> {
    if metadata.table.contains_key("workspace")
        && canonical_manifest_key(&workspace.manifest)? == canonical_manifest_key(&metadata.path)?
    {
        return Err(config_invalid(
            format!(
                "split-crate staged suite workspace resolution does not support package+workspace roots like `{}`.",
                metadata.path.display()
            ),
            "the staged workspace replaces the workspace root, and a root that is also a package cannot be split into the staged dylib member and the configuration package.",
            "put [package.metadata.lihaaf] in the dylib crate's own manifest, or remove build_targets from the suite to use the ordinary build.",
        ));
    }
    Ok(())
}

/// The root manifest of the workspace Cargo puts the configuration
/// package in — for a package outside any workspace, Cargo reports the
/// package's own directory as the root, and the context is its manifest
/// (see [`WorkspaceContext`]).
fn workspace_context(workspace: &WorkspaceLayout) -> Result<WorkspaceContext, Error> {
    let manifest = workspace.root.join("Cargo.toml");
    let doc = read_manifest(&manifest)?;
    Ok(WorkspaceContext {
        manifest,
        dir: workspace.root.clone(),
        declares_workspace: doc.table.contains_key("workspace"),
        table: doc.table,
    })
}

/// Copy the workspace's `Cargo.lock` — Cargo keeps it at the workspace
/// root — into the staged workspace `staged`, when there is one. The
/// lockfile is the adopter's (a symbolic link to it is followed); it must
/// be a regular file, and is copied from its open handle into a new file.
fn copy_workspace_lockfile(
    workspace: &WorkspaceLayout,
    staged: &ManagedDir,
) -> Result<Option<PathBuf>, Error> {
    let lockfile = workspace.root.join("Cargo.lock");
    let source = match SourceFile::open_following(&lockfile) {
        Ok(source) => source,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => {
            return Err(Error::io(
                e,
                "reading the workspace Cargo.lock",
                Some(lockfile.clone()),
            ));
        }
    };
    staged
        .copy_new(std::ffi::OsStr::new("Cargo.lock"), &source)
        .map_err(|e| {
            Error::io(
                e,
                "copying the workspace Cargo.lock into the suite workspace",
                Some(lockfile.clone()),
            )
        })?;
    Ok(Some(lockfile))
}

fn read_manifest(path: &Path) -> Result<ManifestDoc, Error> {
    let text = std::fs::read_to_string(path)
        .map_err(|e| Error::io(e, "reading Cargo.toml", Some(path.to_path_buf())))?;
    // A TOML document's root is a table, so parsing to one cannot fail
    // for a well-formed document.
    let table: toml::value::Table =
        toml::from_str(&text).map_err(|e: toml::de::Error| Error::TomlParse {
            path: path.to_path_buf(),
            message: e.to_string(),
        })?;
    let dir = path
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("."));
    Ok(ManifestDoc {
        path: path.to_path_buf(),
        dir,
        table,
    })
}

/// Write `table` as the manifest at `relative` inside the staged
/// workspace `staged` (see [`write_file`]).
fn write_manifest(
    staged: &ManagedDir,
    relative: &Path,
    table: &toml::value::Table,
) -> Result<(), Error> {
    let bytes = toml::to_string_pretty(table)
        .map_err(|e| Error::JsonParse {
            context: format!(
                "serializing staged manifest `{}`",
                staged.path().join(relative).display()
            ),
            message: e.to_string(),
        })?
        .into_bytes();
    write_file(staged, relative, &bytes)
}

/// Write `bytes` atomically as the file at `relative` inside the staged
/// workspace `staged`, opening or creating each directory on the way
/// without following a symbolic link.
fn write_file(staged: &ManagedDir, relative: &Path, bytes: &[u8]) -> Result<(), Error> {
    let path = staged.path().join(relative);
    let io = |e| Error::io(e, "writing the staged suite workspace", Some(path.clone()));
    let mut components: Vec<&std::ffi::OsStr> = relative.iter().collect();
    let name = components.pop().ok_or_else(|| {
        io(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "an empty relative path",
        ))
    })?;
    let mut dir = staged.try_clone().map_err(io)?;
    for component in components {
        dir = dir.ensure_dir(component).map_err(io)?;
    }
    dir.write_file_atomic(name, bytes).map_err(io)
}

fn append_offline_lockfile_note(stderr: &mut String, plan: &Synthesis) {
    if !looks_like_ambient_offline_failure(stderr) {
        return;
    }
    let staged_lockfile = plan
        .root_manifest
        .parent()
        .map(|dir| dir.join("Cargo.lock"));
    stderr.push_str("\n\nlihaaf: staged suite workspace note: Cargo appears to have failed under ambient offline/cache policy. ");
    if let (Some(source), Some(staged)) = (&plan.copied_lockfile, staged_lockfile) {
        stderr.push_str(&format!(
            "lihaaf copied the workspace Cargo.lock from `{}` to `{}`; updates stay inside the temporary suite workspace. ",
            source.display(),
            staged.display()
        ));
    } else {
        stderr.push_str("No workspace Cargo.lock was copied into the temporary suite workspace. ");
    }
    stderr.push_str(
        "Warm Cargo's registry/git cache for the collector dependencies, or remove \
         build_targets = [\"tests\"] for this suite in environments without registry access.",
    );
}

/// Whether a failed staged build failed to obtain dependencies — the case
/// the offline note explains — rather than to compile them.
///
/// Only Cargo's own top-level error lines count: a line that starts, at
/// its first column, with `error: failed to download`,
/// `error: no matching package named`, or `error: failed to get` — every
/// Cargo download failure leads with one of them (the
/// `--offline was specified` cause sits indented beneath) — or with
/// `error: failed to select a version` when the output also names
/// `--offline`: an offline resolution that found only other versions of a
/// requirement in the cache, which Cargo follows with a line about offline
/// mode (`note: offline mode (via `--offline`) ...` on recent toolchains,
/// `As a reminder, you're using offline mode (--offline) ...` on older
/// ones). Without `--offline` the same line is a real version conflict,
/// which the note would misexplain. A build script's output, which Cargo
/// shows indented, never starts a line. And only when nothing failed to
/// compile: compiler diagnostics are rendered to `stderr`
/// (`--message-format=json-render-diagnostics`), so a compile error whose
/// message looks like one of Cargo's lines is told apart by Cargo's own
/// `error: could not compile` line.
fn looks_like_ambient_offline_failure(stderr: &str) -> bool {
    let starts = |prefix: &str| stderr.lines().any(|line| line.starts_with(prefix));
    if starts("error: could not compile") {
        return false;
    }
    starts("error: failed to download")
        || starts("error: no matching package named")
        || starts("error: failed to get")
        || (starts("error: failed to select a version") && stderr.contains("--offline"))
}

fn package_name(manifest: &ManifestDoc) -> Result<String, Error> {
    manifest
        .table
        .get("package")
        .and_then(toml::Value::as_table)
        .and_then(|p| p.get("name"))
        .and_then(toml::Value::as_str)
        .map(str::to_string)
        .ok_or_else(|| {
            config_invalid(
                format!("`{}` has no [package].name.", manifest.path.display()),
                "lihaaf stages packages by name, and Cargo requires every package to have one.",
                "add a name to the [package] table.",
            )
        })
}

fn canonical_manifest_key(path: &Path) -> Result<PathBuf, Error> {
    std::fs::canonicalize(path).map_err(|e| {
        Error::io(
            e,
            "canonicalizing staged path dependency manifest",
            Some(path.to_path_buf()),
        )
    })
}

fn absolutize_path(base: &Path, path: &Path) -> PathBuf {
    if path.is_absolute() {
        path.to_path_buf()
    } else {
        base.join(path)
    }
}

/// `path` as a string for a staged manifest. Cargo reads manifest paths
/// as UTF-8 strings, so a path that is not UTF-8 cannot be written without
/// naming a different path.
///
/// # Errors
///
/// [`Outcome::ConfigInvalid`] naming `path` when it is not UTF-8.
fn toml_path(path: &Path) -> Result<String, Error> {
    path.to_str().map(str::to_string).ok_or_else(|| {
        config_invalid(
format!("`{}` is not valid UTF-8, so lihaaf cannot write it into the staged suite workspace's manifests.", path.display()),
"Cargo manifests hold paths as UTF-8 strings; a lossily converted path would point Cargo at a different directory.",
"move the project, or the dependency the path leads to, to a path that is valid UTF-8.",
)
    })
}

/// The path from `from_dir` to `to_dir` for a staged manifest: relative
/// (`..` up to their deepest common ancestor, then down) when they share
/// one, `to_dir` itself otherwise.
///
/// # Errors
///
/// [`Outcome::ConfigInvalid`] when the path is not UTF-8 (see
/// [`toml_path`]).
fn relative_path_string(from_dir: &Path, to_dir: &Path) -> Result<String, Error> {
    let common = common_ancestor(from_dir, to_dir);
    let (Ok(from_rel), Ok(to_rel)) = (from_dir.strip_prefix(common), to_dir.strip_prefix(common))
    else {
        return toml_path(to_dir);
    };
    let mut parts = Vec::new();
    for _ in from_rel.components() {
        parts.push("..".to_string());
    }
    for component in to_rel.components() {
        parts.push(toml_path(Path::new(component.as_os_str()))?);
    }
    Ok(if parts.is_empty() {
        ".".to_string()
    } else {
        parts.join("/")
    })
}

/// The deepest directory that is an ancestor of both `a` and `b`, by path
/// components alone — what a relative path between them climbs to. Not a
/// Cargo workspace root (that comes from Cargo, see [`WorkspaceLayout`]).
fn common_ancestor<'a>(a: &'a Path, b: &'a Path) -> &'a Path {
    let mut last = Path::new("");
    for ancestor in a.ancestors() {
        if b.starts_with(ancestor) {
            last = ancestor;
            break;
        }
    }
    last
}

fn sanitize_member_dir(name: &str) -> String {
    name.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect()
}

/// `CONFIG_INVALID` saying `problem`, why it matters, and the fix (see
/// [`ConfigDiagnostic`]). Every staged-workspace configuration error is
/// built here, so none can leave out the reason or the fix.
fn config_invalid(
    problem: impl Into<String>,
    why: impl Into<String>,
    fix: impl Into<String>,
) -> Error {
    ConfigDiagnostic::new(problem, why, fix).into_error()
}

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};

    use tempfile::TempDir;

    use super::{Synthesis, WorkspaceLayout, synthesize_workspace};
    use crate::config::{DEFAULT_COMPILE_FAIL_MARKER, DEFAULT_EDITION, DEFAULT_SUITE_NAME, Suite};
    use crate::declarations::{
        Declarations, DeclaredDependency, DependencyKind, PackageDeclarations, Requirement,
    };
    use crate::error::{Error, Outcome};
    use crate::managed_fs::ManagedDir;
    use crate::normalize::Substitution;

    fn suite(dev_deps: &[&str]) -> Suite {
        Suite {
            name: DEFAULT_SUITE_NAME.to_string(),
            extern_crates: vec!["core".to_string()],
            fixture_dirs: vec![PathBuf::from("tests/lihaaf")],
            features: Vec::new(),
            edition: DEFAULT_EDITION.to_string(),
            dev_deps: dev_deps.iter().map(|s| (*s).to_string()).collect(),
            build_targets: vec!["tests".to_string()]
                .try_into()
                .expect("valid build target"),
            compile_fail_marker: DEFAULT_COMPILE_FAIL_MARKER.to_string(),
            fixture_timeout_secs: 90,
            per_fixture_memory_mb: 1024,
            allow_lints: Vec::new(),
            extra_substitutions: Vec::<Substitution>::new(),
            strip_lines: Vec::new(),
            strip_line_prefixes: Vec::new(),
            keep_foreign_span_bodies: false,
            inherited: Default::default(),
        }
    }

    /// Declarations of the configuration package `package` whose
    /// `[dev-dependencies]` are `dev` (`(key, platform)`, none renamed),
    /// as `cargo metadata` would report them.
    fn dev_declarations(package: &str, dev: &[(&str, Option<&str>)]) -> Declarations {
        Declarations {
            dylib: Some(PackageDeclarations {
                name: package.to_string(),
                dependencies: dev
                    .iter()
                    .map(|(key, target)| DeclaredDependency {
                        package: key.to_string(),
                        rename: None,
                        kind: DependencyKind::Dev,
                        target: target.map(str::to_string),
                        optional: false,
                        req: Requirement::Any,
                        source: None,
                        path: None,
                    })
                    .collect(),
                ..PackageDeclarations::default()
            }),
            metadata: None,
            staged: None,
        }
    }

    /// `value` is `prefix` followed by the twelve hex digits a staged
    /// path dependency's directory name ends in.
    fn assert_staged_dir(value: Option<&str>, prefix: &str) {
        let value = value.expect("a path");
        let digest = value
            .strip_prefix(prefix)
            .unwrap_or_else(|| panic!("{value} does not start with {prefix}"));
        assert!(
            digest.len() == 12 && digest.bytes().all(|b| b.is_ascii_hexdigit()),
            "{value}"
        );
    }

    fn write(path: &Path, contents: &str) {
        std::fs::create_dir_all(path.parent().expect("test path has parent"))
            .expect("create test parent");
        std::fs::write(path, contents).expect("write test file");
    }

    fn read_toml(path: &Path) -> toml::Value {
        toml::from_str(&std::fs::read_to_string(path).expect("read toml")).expect("parse toml")
    }

    fn table<'a>(value: &'a toml::Value, key: &str) -> &'a toml::value::Table {
        value
            .get(key)
            .and_then(toml::Value::as_table)
            .unwrap_or_else(|| panic!("missing table `{key}` in {value:#?}"))
    }

    fn dep_table<'a>(
        value: &'a toml::Value,
        table_name: &str,
        dep: &str,
    ) -> &'a toml::value::Table {
        table(value, table_name)
            .get(dep)
            .and_then(toml::Value::as_table)
            .unwrap_or_else(|| panic!("missing dependency `{dep}` in table `{table_name}`"))
    }

    /// [`synthesize_workspace`] with the workspace layout Cargo reports
    /// for `manifest`, as the session passes it.
    fn synthesize(
        dylib_crate: &str,
        suite: &Suite,
        manifest: &Path,
        target_dir: &Path,
    ) -> Result<Synthesis, Error> {
        let (workspace, declarations) = crate::declarations::read_workspace(
            manifest,
            dylib_crate,
            &crate::toolchain::Toolchain::for_tests(),
        )?;
        synthesize_workspace(
            dylib_crate,
            suite,
            manifest,
            &ManagedDir::open_root(target_dir).unwrap(),
            &workspace,
            &declarations,
        )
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
            other => panic!("expected ConfigInvalid, got {other:?}"),
        }
    }

    /// The staged build selects two packages, so the dylib package's own
    /// features are qualified with its name, once; a dependency's feature
    /// is passed as written (qualifying `serde/derive` again gave Cargo
    /// `core/serde/derive`, which it rejects).
    #[test]
    fn staged_features_are_qualified_once() {
        let features: Vec<crate::config::Feature> =
            ["testing", "core/spatial", "serde/derive", "serde?/std"]
                .iter()
                .map(|entry| entry.parse().unwrap())
                .collect();
        assert_eq!(
            super::staged_feature_args(&features, "core"),
            ["core/testing", "core/spatial", "serde/derive", "serde?/std"]
        );
    }

    #[test]
    fn entry_guard_rejects_non_opted_or_empty_dev_deps_before_manifest_read() {
        let tmp = TempDir::new().expect("tempdir");

        let mut not_opted = suite(&["helper"]);
        not_opted.build_targets = Default::default();
        // The guard runs before any manifest is read, so the layout is
        // never consulted.
        let layout = WorkspaceLayout {
            root: tmp.path().to_path_buf(),
            members: Default::default(),
            target_directory: tmp.path().join("target"),
            path_packages: Vec::new(),
            warnings: Vec::new(),
        };
        let err = synthesize_workspace(
            "core",
            &not_opted,
            &tmp.path().join("missing/Cargo.toml"),
            &ManagedDir::open_root(tmp.path()).unwrap(),
            &layout,
            &Declarations::default(),
        )
        .unwrap_err();
        assert!(config_invalid_message(err).contains("build_targets"));

        let err = synthesize_workspace(
            "core",
            &suite(&[]),
            &tmp.path().join("missing/Cargo.toml"),
            &ManagedDir::open_root(tmp.path()).unwrap(),
            &layout,
            &Declarations::default(),
        )
        .unwrap_err();
        assert!(config_invalid_message(err).contains("dev_deps"));
    }

    /// A package with one `[dev-dependencies]` path dependency `helper`,
    /// at `root/metadata`; returns its manifest.
    fn package_with_path_dev_dependency(root: &Path) -> PathBuf {
        let manifest = root.join("metadata/Cargo.toml");
        write(
            &manifest,
            "[package]\nname = \"core\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n\
             [dev-dependencies]\nhelper = { path = \"local-helper\" }\n",
        );
        write(&root.join("metadata/src/lib.rs"), "");
        write(
            &root.join("metadata/local-helper/Cargo.toml"),
            "[package]\nname = \"helper\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        );
        write(&root.join("metadata/local-helper/src/lib.rs"), "");
        manifest
    }

    /// A path that is not UTF-8 used to reach the staged manifests through
    /// a lossy conversion, which named a different directory.
    #[cfg(unix)]
    #[test]
    fn a_path_that_is_not_utf8_is_config_invalid() {
        use std::os::unix::ffi::OsStrExt;

        let tmp = TempDir::new().expect("tempdir");
        let root = tmp.path().join(std::ffi::OsStr::from_bytes(b"proj\xff"));
        if std::fs::create_dir_all(&root).is_err() {
            // The filesystem refuses non-UTF-8 names; nothing to check.
            return;
        }
        let manifest = package_with_path_dev_dependency(&root);
        let layout = WorkspaceLayout {
            root: root.join("metadata"),
            members: [("core".to_string(), manifest.clone())].into(),
            target_directory: root.join("target"),
            path_packages: Vec::new(),
            warnings: Vec::new(),
        };
        let err = synthesize_workspace(
            "core",
            &suite(&["helper"]),
            &manifest,
            &ManagedDir::open_root(tmp.path()).unwrap(),
            &layout,
            &dev_declarations("core", &[("helper", None)]),
        )
        .expect_err("a non-UTF-8 path cannot be staged");
        let message = config_invalid_message(err);
        assert!(message.contains("is not valid UTF-8"), "{message}");
    }

    /// The staged workspace directory is recreated only as lihaaf's own:
    /// a directory there that holds its marker is replaced, while anything
    /// else at its name — a link to another directory, a directory without
    /// the marker — stops the session, and nothing in it or behind it is
    /// touched.
    #[cfg(unix)]
    #[test]
    fn a_staged_workspace_not_marked_as_lihaafs_own_is_refused() {
        let tmp = TempDir::new().expect("tempdir");
        let manifest = package_with_path_dev_dependency(tmp.path());
        let outside = TempDir::new().expect("tempdir");
        write(&outside.path().join("Cargo.toml"), "precious");
        let build_dir = tmp.path().join("build");
        std::fs::create_dir_all(&build_dir).unwrap();
        let staged = build_dir.join("lihaaf-suite-workspace");
        let layout = WorkspaceLayout {
            root: tmp.path().join("metadata"),
            members: [("core".to_string(), manifest.clone())].into(),
            target_directory: tmp.path().join("target"),
            path_packages: Vec::new(),
            warnings: Vec::new(),
        };
        let synthesize = || {
            synthesize_workspace(
                "core",
                &suite(&["helper"]),
                &manifest,
                &ManagedDir::open_root(&build_dir).unwrap(),
                &layout,
                &dev_declarations("core", &[("helper", None)]),
            )
        };

        // lihaaf's own staged workspace from an earlier run is replaced.
        synthesize().expect("synthesis succeeds");
        write(&staged.join("left-behind.txt"), "stale");
        let out = synthesize().expect("synthesis succeeds again");
        assert!(out.root_manifest.starts_with(&build_dir));
        assert!(!staged.join("left-behind.txt").exists());

        // Anything else at its name is refused, and stays as it was.
        std::fs::remove_dir_all(&staged).unwrap();
        std::os::unix::fs::symlink(outside.path(), &staged).unwrap();
        let message = config_invalid_message(synthesize().expect_err("a link is refused"));
        assert!(message.contains("not marked as lihaaf's own"), "{message}");
        assert!(staged.symlink_metadata().unwrap().is_symlink());
        std::fs::remove_file(&staged).unwrap();
        write(&staged.join("Cargo.toml"), "precious");
        let message = config_invalid_message(synthesize().expect_err("an unmarked dir is refused"));
        assert!(message.contains("not marked as lihaaf's own"), "{message}");
        assert_eq!(
            std::fs::read_to_string(staged.join("Cargo.toml")).unwrap(),
            "precious"
        );
        assert_eq!(
            std::fs::read_to_string(outside.path().join("Cargo.toml")).unwrap(),
            "precious"
        );
    }

    /// A `Cargo.lock` that is not a regular file used to be skipped
    /// silently, so the staged build resolved without it.
    #[test]
    fn a_lockfile_that_is_not_a_regular_file_is_an_error() {
        let tmp = TempDir::new().expect("tempdir");
        let manifest = package_with_path_dev_dependency(tmp.path());
        std::fs::create_dir_all(tmp.path().join("metadata/Cargo.lock")).unwrap();
        let layout = WorkspaceLayout {
            root: tmp.path().join("metadata"),
            members: [("core".to_string(), manifest.clone())].into(),
            target_directory: tmp.path().join("target"),
            path_packages: Vec::new(),
            warnings: Vec::new(),
        };
        let err = synthesize_workspace(
            "core",
            &suite(&["helper"]),
            &manifest,
            &ManagedDir::open_root(tmp.path()).unwrap(),
            &layout,
            &dev_declarations("core", &[("helper", None)]),
        )
        .expect_err("a directory named Cargo.lock is not a lockfile");
        let rendered = err.to_string();
        assert!(rendered.contains("Cargo.lock"), "{rendered}");
    }

    #[test]
    fn collector_deps_are_metadata_dev_deps_and_paths_are_absolutized() {
        let tmp = TempDir::new().expect("tempdir");
        let root = tmp.path();
        let metadata_manifest = root.join("metadata/Cargo.toml");
        let local_dep = root.join("metadata/local-helper");
        write(
            &metadata_manifest,
            r#"
[package]
name = "core"
version = "0.1.0"
edition = "2021"

[lib]
path = "src/lib.rs"

[dev-dependencies]
helper = { path = "local-helper", features = ["derive"], default-features = false }
serde = "1"
"#,
        );
        write(&root.join("metadata/src/lib.rs"), "");
        write(
            &local_dep.join("Cargo.toml"),
            r#"
[package]
name = "helper"
version = "0.1.0"
edition = "2021"
"#,
        );
        write(&local_dep.join("src/lib.rs"), "");

        let out = synthesize(
            "core",
            &suite(&["helper", "serde"]),
            &metadata_manifest,
            root,
        )
        .expect("synthesis succeeds");

        let collector = read_toml(&out.collector_manifest);
        let helper = dep_table(&collector, "dependencies", "helper");
        assert_staged_dir(
            helper.get("path").and_then(toml::Value::as_str),
            "../staged-path-deps/helper-",
        );
        assert_eq!(
            helper
                .get("default-features")
                .and_then(toml::Value::as_bool),
            Some(false)
        );
        assert!(
            table(&collector, "dependencies").contains_key("serde"),
            "registry dev-dep should be copied to collector dependencies"
        );
        let staged_helper = out
            .staged_path_dep_manifests
            .iter()
            .find(|p| {
                table(&read_toml(p), "package")
                    .get("name")
                    .and_then(toml::Value::as_str)
                    == Some("helper")
            })
            .expect("helper staged");
        assert_eq!(
            table(&read_toml(staged_helper), "lib")
                .get("path")
                .and_then(toml::Value::as_str),
            Some(
                local_dep
                    .join("src/lib.rs")
                    .to_str()
                    .expect("utf8 temp path")
            )
        );

        let dylib = read_toml(&out.staged_dylib_manifest);
        assert!(
            !table(&dylib, "dependencies").contains_key("helper"),
            "metadata dev-deps must not be promoted into staged dylib dependencies"
        );
    }

    #[test]
    fn invalid_dev_dep_shapes_reject_before_cargo() {
        let tmp = TempDir::new().expect("tempdir");
        let manifest = tmp.path().join("Cargo.toml");
        write(
            &manifest,
            r#"
[package]
name = "core"
version = "0.1.0"
edition = "2021"

[dev-dependencies]
present = "1"
optional_dep = { version = "1", optional = true }

[target.'cfg(unix)'.dev-dependencies]
target_only = "1"
"#,
        );
        write(&tmp.path().join("src/lib.rs"), "");
        // Cargo itself rejects an optional dev-dependency, so `cargo
        // metadata` cannot describe this package; lihaaf's own checks are
        // exercised with the layout Cargo reports for a standalone package.
        let standalone = WorkspaceLayout {
            root: tmp.path().to_path_buf(),
            members: [("core".to_string(), manifest.clone())].into(),
            target_directory: tmp.path().join("target"),
            path_packages: Vec::new(),
            warnings: Vec::new(),
        };
        let synthesize = |entries: &[&str]| {
            synthesize_workspace(
                "core",
                &suite(entries),
                &manifest,
                &ManagedDir::open_root(tmp.path()).unwrap(),
                &standalone,
                &dev_declarations(
                    "core",
                    &[
                        ("present", None),
                        ("optional_dep", None),
                        ("target_only", Some("cfg(unix)")),
                    ],
                ),
            )
        };

        let missing = synthesize(&["missing"]).unwrap_err();
        let missing_msg = config_invalid_message(missing);
        assert!(
            missing_msg
                .contains("dev_deps entry \"missing\" names no top-level [dev-dependencies]"),
            "{missing_msg}"
        );
        assert!(
            missing_msg.contains("`present`"),
            "lists the keys: {missing_msg}"
        );

        let target_only = synthesize(&["target_only"]).unwrap_err();
        assert!(config_invalid_message(target_only).contains("target-specific"));

        let optional = synthesize(&["optional_dep"]).unwrap_err();
        let optional_msg = config_invalid_message(optional);
        assert!(optional_msg.contains("`optional_dep`"), "{optional_msg}");
        assert!(
            optional_msg.contains("Cargo does not support for dev-dependencies"),
            "{optional_msg}"
        );
    }

    /// A package whose library name differs from its name and key is
    /// listed by key (or package name); a renamed entry by key or by
    /// package. The collector copies each spec once, under its key.
    #[test]
    fn dev_deps_name_entries_by_key_or_package() {
        let tmp = TempDir::new().expect("tempdir");
        let manifest = tmp.path().join("Cargo.toml");
        write(
            &manifest,
            r#"
[package]
name = "core"
version = "0.1.0"
edition = "2021"

[dev-dependencies]
pkg-a = { path = "pkg-a" }
alias = { package = "realpkg", version = "1" }
"#,
        );
        write(&tmp.path().join("src/lib.rs"), "");
        write(
            &tmp.path().join("pkg-a/Cargo.toml"),
            "[package]\nname = \"pkg-a\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[lib]\nname = \"liba\"\n",
        );
        write(&tmp.path().join("pkg-a/src/lib.rs"), "");

        let out = synthesize(
            "core",
            &suite(&["pkg-a", "pkg_a@0.1", "alias", "realpkg"]),
            &manifest,
            tmp.path(),
        )
        .expect("synthesis succeeds");
        let collector = read_toml(&out.collector_manifest);
        let deps = table(&collector, "dependencies");
        assert_eq!(
            deps.keys().cloned().collect::<Vec<_>>(),
            ["alias", "pkg-a"],
            "{collector:#?}"
        );
        assert_eq!(
            dep_table(&collector, "dependencies", "alias")
                .get("package")
                .and_then(toml::Value::as_str),
            Some("realpkg"),
            "the rename is kept"
        );

        // The library name of a path dev-dependency gets a precise hint.
        let err = synthesize("core", &suite(&["liba"]), &manifest, tmp.path()).unwrap_err();
        let message = config_invalid_message(err);
        assert!(
            message.contains(
                "`liba` is the library of the [dev-dependencies] entry `pkg-a`; list \"pkg-a\""
            ),
            "{message}"
        );
    }

    #[test]
    fn staged_dylib_has_absolute_lib_path_crate_types_and_strips_targets() {
        let tmp = TempDir::new().expect("tempdir");
        let manifest = tmp.path().join("Cargo.toml");
        write(
            &manifest,
            r#"
[package]
name = "core"
version = "0.1.0"
edition = "2021"
autobins = true
autoexamples = true
autotests = true
autobenches = true

[lib]
path = "src/custom.rs"
name = "core_lib"
crate-type = ["cdylib"]

[[bin]]
name = "cli"
path = "src/main.rs"

[[example]]
name = "demo"
path = "examples/demo.rs"

[[test]]
name = "smoke"
path = "tests/smoke.rs"

[[bench]]
name = "bench"
path = "benches/bench.rs"

[dev-dependencies]
helper = "1"
"#,
        );
        write(&tmp.path().join("src/custom.rs"), "");

        let out = synthesize("core", &suite(&["helper"]), &manifest, tmp.path())
            .expect("synthesis succeeds");
        let staged = read_toml(&out.staged_dylib_manifest);
        let lib = table(&staged, "lib");

        assert_eq!(
            lib.get("path").and_then(toml::Value::as_str),
            Some(
                tmp.path()
                    .join("src/custom.rs")
                    .to_str()
                    .expect("utf8 temp path")
            )
        );
        let crate_types: Vec<_> = lib
            .get("crate-type")
            .and_then(toml::Value::as_array)
            .expect("crate-type array")
            .iter()
            .map(|v| v.as_str().expect("string crate-type"))
            .collect();
        assert!(crate_types.contains(&"rlib"));
        assert!(crate_types.contains(&"dylib"));
        assert!(crate_types.contains(&"cdylib"));
        assert_eq!(
            table(&staged, "package")
                .get("autobins")
                .and_then(toml::Value::as_bool),
            Some(false)
        );
        assert!(staged.get("bin").is_none());
        assert!(staged.get("example").is_none());
        assert!(staged.get("test").is_none());
        assert!(staged.get("bench").is_none());
    }

    #[test]
    fn staged_dylib_strips_source_workspace_table() {
        let tmp = TempDir::new().expect("tempdir");
        let manifest = tmp.path().join("Cargo.toml");
        write(
            &manifest,
            r#"
[package]
name = "core"
version = "0.1.0"
edition = "2021"

[workspace]
members = ["."]
resolver = "2"

[dev-dependencies]
helper = "1"
"#,
        );
        write(&tmp.path().join("src/lib.rs"), "");

        let out = synthesize("core", &suite(&["helper"]), &manifest, tmp.path())
            .expect("synthesis succeeds");
        let staged = read_toml(&out.staged_dylib_manifest);

        assert!(
            staged.get("workspace").is_none(),
            "staged workspace members must not retain their source `[workspace]` table"
        );
    }

    #[test]
    fn build_scripts_reject_for_staged_packages() {
        let tmp = TempDir::new().expect("tempdir");
        let manifest = tmp.path().join("Cargo.toml");
        write(
            &manifest,
            r#"
[package]
name = "core"
version = "0.1.0"
edition = "2021"
build = "build.rs"

[dev-dependencies]
helper = "1"
"#,
        );
        write(&tmp.path().join("src/lib.rs"), "");
        let err = synthesize("core", &suite(&["helper"]), &manifest, tmp.path()).unwrap_err();
        assert!(config_invalid_message(err).contains("build script"));

        let implicit = tmp.path().join("implicit/Cargo.toml");
        write(
            &implicit,
            r#"
[package]
name = "core"
version = "0.1.0"
edition = "2021"

[dev-dependencies]
helper = "1"
"#,
        );
        write(&tmp.path().join("implicit/src/lib.rs"), "");
        write(&tmp.path().join("implicit/build.rs"), "");
        let err = synthesize("core", &suite(&["helper"]), &implicit, tmp.path()).unwrap_err();
        let message = config_invalid_message(err);
        assert!(message.contains("build.rs"), "{message}");
        assert!(message.contains("\nWhy this matters: "), "{message}");
        assert!(
            message.contains("\nFix: remove build_targets from the suite"),
            "{message}"
        );
    }

    #[test]
    fn path_back_edge_to_dylib_crate_is_rewritten_to_staged_member() {
        let tmp = TempDir::new().expect("tempdir");
        let manifest = tmp.path().join("core/Cargo.toml");
        write(
            &manifest,
            r#"
[package]
name = "core"
version = "0.1.0"
edition = "2021"

[dev-dependencies]
helper = { path = "../helper" }
"#,
        );
        write(&tmp.path().join("core/src/lib.rs"), "");
        write(
            &tmp.path().join("helper/Cargo.toml"),
            r#"
[package]
name = "helper"
version = "0.1.0"
edition = "2021"

[dependencies]
core = { path = "../core", features = ["macros"] }
"#,
        );
        write(&tmp.path().join("helper/src/lib.rs"), "");

        let out = synthesize("core", &suite(&["helper"]), &manifest, tmp.path())
            .expect("synthesis succeeds");
        let staged_helper = out
            .staged_path_dep_manifests
            .iter()
            .find(|p| {
                table(&read_toml(p), "package")
                    .get("name")
                    .and_then(toml::Value::as_str)
                    == Some("helper")
            })
            .expect("helper staged");
        let helper = read_toml(staged_helper);
        let core = dep_table(&helper, "dependencies", "core");
        assert_eq!(
            core.get("path").and_then(toml::Value::as_str),
            Some("../../dylib")
        );
        assert_eq!(
            core.get("features")
                .and_then(toml::Value::as_array)
                .expect("features")
                .len(),
            1
        );
    }

    #[test]
    fn registry_or_git_self_edges_reject() {
        let tmp = TempDir::new().expect("tempdir");
        let manifest = tmp.path().join("core/Cargo.toml");
        write(
            &manifest,
            r#"
[package]
name = "core"
version = "0.1.0"
edition = "2021"

[dev-dependencies]
helper = { path = "../helper" }
"#,
        );
        write(&tmp.path().join("core/src/lib.rs"), "");
        write(
            &tmp.path().join("helper/Cargo.toml"),
            r#"
[package]
name = "helper"
version = "0.1.0"
edition = "2021"

[dependencies]
core = "1"
"#,
        );
        write(&tmp.path().join("helper/src/lib.rs"), "");

        let err = synthesize("core", &suite(&["helper"]), &manifest, tmp.path()).unwrap_err();
        let msg = config_invalid_message(err);
        assert!(msg.contains("registry") || msg.contains("git"));
        assert!(msg.contains("core"));
    }

    #[test]
    fn workspace_root_patches_are_carried_and_self_patches_reject() {
        let tmp = TempDir::new().expect("tempdir");
        let ws_manifest = tmp.path().join("Cargo.toml");
        write(
            &ws_manifest,
            r#"
[workspace]
members = ["core"]
resolver = "2"

[patch.crates-io]
helper = { path = "patched/helper" }
"#,
        );
        write(
            &tmp.path().join("patched/helper/Cargo.toml"),
            "[package]\nname = \"helper\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        );
        write(&tmp.path().join("patched/helper/src/lib.rs"), "");
        let manifest = tmp.path().join("core/Cargo.toml");
        write(
            &manifest,
            r#"
[package]
name = "core"
version = "0.1.0"
edition = "2021"

[dev-dependencies]
helper = "1"
"#,
        );
        write(&tmp.path().join("core/src/lib.rs"), "");

        let out = synthesize("core", &suite(&["helper"]), &manifest, tmp.path())
            .expect("synthesis succeeds");
        let root = read_toml(&out.root_manifest);
        let patch = root
            .get("patch")
            .and_then(|v| v.get("crates-io"))
            .and_then(|v| v.get("helper"))
            .and_then(toml::Value::as_table)
            .expect("carried patch");
        assert_eq!(
            patch.get("path").and_then(toml::Value::as_str),
            Some(
                tmp.path()
                    .join("patched/helper")
                    .to_str()
                    .expect("utf8 temp path")
            )
        );

        write(
            &ws_manifest,
            r#"
[workspace]
members = ["core"]

[patch.crates-io]
core = { path = "core" }
"#,
        );
        let err = synthesize("core", &suite(&["helper"]), &manifest, tmp.path()).unwrap_err();
        assert!(config_invalid_message(err).contains("patch"));
    }

    #[test]
    fn member_local_patch_and_replace_reject() {
        let tmp = TempDir::new().expect("tempdir");
        let manifest = tmp.path().join("core/Cargo.toml");
        write(
            &manifest,
            r#"
[package]
name = "core"
version = "0.1.0"
edition = "2021"

[dev-dependencies]
helper = { path = "../helper" }
"#,
        );
        write(&tmp.path().join("core/src/lib.rs"), "");
        write(
            &tmp.path().join("helper/Cargo.toml"),
            r#"
[package]
name = "helper"
version = "0.1.0"
edition = "2021"

[patch.crates-io]
serde = { path = "../serde" }
"#,
        );
        write(&tmp.path().join("helper/src/lib.rs"), "");

        let err = synthesize("core", &suite(&["helper"]), &manifest, tmp.path()).unwrap_err();
        assert!(config_invalid_message(err).contains("member-local [patch"));

        write(
            &tmp.path().join("helper/Cargo.toml"),
            r#"
[package]
name = "helper"
version = "0.1.0"
edition = "2021"

[replace]
"foo:1.0.0" = { path = "../foo" }
"#,
        );
        let err = synthesize("core", &suite(&["helper"]), &manifest, tmp.path()).unwrap_err();
        assert!(config_invalid_message(err).contains("member-local [replace"));
    }

    #[test]
    fn selected_workspace_dependency_path_entry_is_staged_and_rewrite_aware() {
        let tmp = TempDir::new().expect("tempdir");
        write(
            &tmp.path().join("Cargo.toml"),
            r#"
[workspace]
members = ["core"]

[workspace.dependencies]
helper = { path = "helper" }
core = "1"
"#,
        );
        let manifest = tmp.path().join("core/Cargo.toml");
        write(
            &manifest,
            r#"
[package]
name = "core"
version = "0.1.0"
edition = "2021"

[dev-dependencies]
helper = { workspace = true }
"#,
        );
        write(&tmp.path().join("core/src/lib.rs"), "");
        write(
            &tmp.path().join("helper/Cargo.toml"),
            r#"
[package]
name = "helper"
version = "0.1.0"
edition = "2021"

[dependencies]
core = { path = "../core" }
"#,
        );
        write(&tmp.path().join("helper/src/lib.rs"), "");

        let out = synthesize("core", &suite(&["helper"]), &manifest, tmp.path())
            .expect("synthesis succeeds");
        let root = read_toml(&out.root_manifest);
        let ws_helper = root
            .get("workspace")
            .and_then(|v| v.get("dependencies"))
            .and_then(|v| v.get("helper"))
            .and_then(toml::Value::as_table)
            .expect("workspace dependency helper");
        assert_staged_dir(
            ws_helper.get("path").and_then(toml::Value::as_str),
            "staged-path-deps/helper-",
        );
        assert_eq!(
            root.get("workspace")
                .and_then(|v| v.get("dependencies"))
                .and_then(|v| v.get("core"))
                .and_then(toml::Value::as_str),
            Some("1"),
            "unused workspace dependency self-edges remain inert"
        );

        let staged_helper = out
            .staged_path_dep_manifests
            .iter()
            .find(|p| {
                table(&read_toml(p), "package")
                    .get("name")
                    .and_then(toml::Value::as_str)
                    == Some("helper")
            })
            .expect("helper staged");
        let helper = read_toml(staged_helper);
        assert_eq!(
            dep_table(&helper, "dependencies", "core")
                .get("path")
                .and_then(toml::Value::as_str),
            Some("../../dylib")
        );
    }

    #[test]
    fn workspace_package_and_replace_paths_are_absolutized() {
        let tmp = TempDir::new().expect("tempdir");
        write(&tmp.path().join("README.md"), "");
        write(&tmp.path().join("LICENSE"), "");
        write(
            &tmp.path().join("Cargo.toml"),
            r#"
[workspace]
members = ["core"]
resolver = "2"

[workspace.package]
readme = "README.md"
license-file = "LICENSE"

[replace]
"vendor:1.0.0" = { path = "vendor" }
"#,
        );
        let manifest = tmp.path().join("core/Cargo.toml");
        write(
            &manifest,
            r#"
[package]
name = "core"
version = "0.1.0"
edition = "2021"

[dev-dependencies]
helper = "1"
"#,
        );
        write(&tmp.path().join("core/src/lib.rs"), "");
        write(
            &tmp.path().join("vendor/Cargo.toml"),
            "[package]\nname = \"vendor\"\nversion = \"1.0.0\"\nedition = \"2021\"\n",
        );

        let out = synthesize("core", &suite(&["helper"]), &manifest, tmp.path())
            .expect("synthesis succeeds");
        let root = read_toml(&out.root_manifest);
        let package = root
            .get("workspace")
            .and_then(|v| v.get("package"))
            .and_then(toml::Value::as_table)
            .expect("workspace package");
        assert_eq!(
            package.get("readme").and_then(toml::Value::as_str),
            Some(tmp.path().join("README.md").to_str().expect("utf8 path"))
        );
        assert_eq!(
            package.get("license-file").and_then(toml::Value::as_str),
            Some(tmp.path().join("LICENSE").to_str().expect("utf8 path"))
        );
        let replace = root
            .get("replace")
            .and_then(|v| v.get("vendor:1.0.0"))
            .and_then(toml::Value::as_table)
            .expect("replace entry");
        assert_eq!(
            replace.get("path").and_then(toml::Value::as_str),
            Some(tmp.path().join("vendor").to_str().expect("utf8 path"))
        );
    }

    #[test]
    fn offline_note_needs_cargos_own_error_and_no_compile_error() {
        use super::looks_like_ambient_offline_failure as offline;
        for stderr in [
            "error: failed to download `serde v1.0.1`\n\nCaused by:\n  attempting to make an \
             HTTP request, but --offline was specified",
            "error: no matching package named `serde` found\nlocation searched: crates.io index",
            "error: failed to get `foo` as a dependency of package `x v0.0.0`\n\nCaused by:\n  \
             failed to load source for dependency `foo`",
            // An offline resolution that found only other versions in the
            // cache, as recent Cargo and Cargo 1.95 word it.
            "error: failed to select a version for the requirement `serde = \"=1.0.999\"`\n\
             candidate versions found which didn't match: 1.0.230, 1.0.228\n\
             location searched: crates.io index\n\
             required by package `x v0.0.0 (/w/x)`\n\
             note: offline mode (via `--offline`) can sometimes cause surprising resolution \
             failures\nhelp: if this error is too confusing you may wish to retry without \
             `--offline`",
            "error: failed to select a version for the requirement `serde = \"=1.0.999\"`\n\
             candidate versions found which didn't match: 1.0.230, 1.0.228\n\
             location searched: crates.io index\n\
             required by package `x v0.0.0 (/w/x)`\n\
             As a reminder, you're using offline mode (--offline) which can sometimes cause \
             surprising resolution failures, if this error is too confusing you may wish to \
             retry without `--offline`.",
        ] {
            assert!(offline(stderr), "{stderr}");
        }
        // The same line without `--offline` is a real version conflict.
        assert!(!offline(
            "error: failed to select a version for `leaf`.\n    ... required by package `x \
             v0.0.0 (/w/x)`\nversions that meet the requirements `^1` are: 1.0.0\n\nall \
             possible versions conflict with previously selected packages."
        ));
        // A compile error that mentions "offline" is not a missing
        // dependency, wherever the word appears.
        assert!(!offline(
            "error[E0425]: cannot find value `offline_mode` in this scope\nerror: could not \
             compile `consumer` (lib) due to 1 previous error"
        ));
        assert!(!offline("warning: offline mode is noted in a comment"));
        // Rendered to stderr: a compile error whose message looks like one
        // of Cargo's lines, followed by Cargo's compile-failure line.
        assert!(!offline(
            "error: failed to get the configuration\n --> src/lib.rs:1:1\nerror: could not \
             compile `consumer` (lib) due to 1 previous error"
        ));
        // A failing build script's output, which Cargo shows indented, is
        // not Cargo's own line, nor is a cause line on its own.
        assert!(!offline(
            "error: failed to run custom build command for `x v0.0.0`\n\nCaused by:\n  \
             process didn't exit successfully: `build-script-build` (exit status: 1)\n  --- \
             stderr\n  error: failed to download the model\n  attempting to make an HTTP \
             request, but --offline was specified"
        ));
    }

    #[test]
    fn offline_failure_note_mentions_staged_lockfile_and_remedies() {
        let tmp = TempDir::new().expect("tempdir");
        let root_manifest = tmp.path().join("lihaaf-suite-workspace/Cargo.toml");
        let source_lock = tmp.path().join("Cargo.lock");
        let plan = super::Synthesis {
            root_manifest,
            collector_manifest: tmp.path().join("collector/Cargo.toml"),
            staged_dylib_manifest: tmp.path().join("dylib/Cargo.toml"),
            staged_path_dep_manifests: Vec::new(),
            copied_lockfile: Some(source_lock.clone()),
        };
        let mut stderr =
            "error: no matching package named `serde` found in offline mode".to_string();

        super::append_offline_lockfile_note(&mut stderr, &plan);

        assert!(stderr.contains("copied the workspace Cargo.lock"));
        assert!(stderr.contains(source_lock.to_str().expect("utf8 path")));
        assert!(stderr.contains("Warm Cargo"));
        assert!(stderr.contains("build_targets"));
    }

    /// A staged suite's dev_deps entry that is a dependency of the dylib
    /// is pointed at extern_crates; a renamed dev-dependency's library is
    /// imported under its key; an inherited entry says where it came from
    /// and offers a list the configuration accepts.
    #[test]
    fn missing_dev_dependency_advice_follows_what_the_entry_is() {
        let tmp = TempDir::new().expect("tempdir");
        let manifest = tmp.path().join("Cargo.toml");
        write(
            &manifest,
            r#"
[package]
name = "core"
version = "0.1.0"
edition = "2021"

[dependencies]
leaf = { path = "leaf" }

[target.'cfg(unix)'.dependencies]
unixonly = { path = "unixonly" }

[dev-dependencies]
alias = { package = "pkg-a", path = "pkg-a" }
"#,
        );
        write(&tmp.path().join("src/lib.rs"), "");
        write(
            &tmp.path().join("pkg-a/Cargo.toml"),
            "[package]\nname = \"pkg-a\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[lib]\nname = \"liba\"\n",
        );
        write(&tmp.path().join("pkg-a/src/lib.rs"), "");
        for name in ["leaf", "unixonly"] {
            write(
                &tmp.path().join(format!("{name}/Cargo.toml")),
                &format!("[package]\nname = \"{name}\"\nversion = \"0.1.0\"\nedition = \"2021\"\n"),
            );
            write(&tmp.path().join(format!("{name}/src/lib.rs")), "");
        }

        for (entry, expected) in [
            (
                "leaf",
                "`leaf` is a dependency of `core` (`leaf` in its [dependencies]); move it from \
                 dev_deps to extern_crates",
            ),
            (
                "unixonly",
                "`unixonly` is a dependency of `core` (`unixonly` in its [dependencies])",
            ),
            (
                "liba",
                "`liba` is the library of the [dev-dependencies] entry `alias`; list \"alias\" \
                 instead (fixtures import it as `alias`)",
            ),
            (
                "elsewhere",
                "move the entry to extern_crates if `core` depends on the crate",
            ),
        ] {
            let message = config_invalid_message(
                synthesize("core", &suite(&[entry]), &manifest, tmp.path()).unwrap_err(),
            );
            assert!(message.contains(expected), "{entry}: {message}");
            assert!(
                !message.contains("inherits the top-level"),
                "{entry}: {message}"
            );
            // The suite's only dev_deps entry: moving or removing it also
            // means dropping build_targets.
            assert!(
                message.contains(&format!(
                    "\"{entry}\" is suite \"default\"'s only dev_deps entry; when you move or \
                     remove it, also drop build_targets from the suite"
                )),
                "{entry}: {message}"
            );
        }

        let mut inherited = suite(&["leaf"]);
        inherited.name = "staged".into();
        inherited.inherited.dev_deps = true;
        let message = config_invalid_message(
            synthesize("core", &inherited, &manifest, tmp.path()).unwrap_err(),
        );
        assert!(
            message.contains(
                "Note: suite \"staged\" has no dev_deps of its own and inherits the top-level"
            ),
            "{message}"
        );
        assert!(
            message.contains("needs at least one), or drop build_targets from the suite"),
            "{message}"
        );
    }

    /// The packages of a staged workspace's `staged-path-deps/`, by name.
    fn staged_dirs(out: &Synthesis) -> Vec<String> {
        let dir = out.root_manifest.parent().unwrap().join("staged-path-deps");
        let mut names: Vec<String> = std::fs::read_dir(dir)
            .map(|entries| {
                entries
                    .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
                    .collect()
            })
            .unwrap_or_default();
        names.sort();
        names
    }

    /// A package `name` at `dir` (relative to `root`) with an empty library.
    fn package_at(root: &Path, dir: &str, name: &str, extra: &str) {
        write(
            &root.join(dir).join("Cargo.toml"),
            &format!(
                "[package]\nname = \"{name}\"\nversion = \"0.1.0\"\nedition = \"2021\"\n{extra}"
            ),
        );
        write(&root.join(dir).join("src/lib.rs"), "");
    }

    /// An entry naming a package renamed under two keys collects both: its
    /// `@<version>` chooses between them once Cargo has resolved their
    /// versions (it used to collect the first alias only, so `leaf@2`
    /// failed against the version-1 alias).
    #[test]
    fn every_alias_an_entry_names_is_collected() {
        let tmp = TempDir::new().unwrap();
        package_at(
            tmp.path(),
            ".",
            "core",
            "\n[dev-dependencies]\nleaf_one = { package = \"leaf\", version = \"1\" }\n\
             leaf_two = { package = \"leaf\", version = \"2\" }\nother = \"1\"\n",
        );
        let out = synthesize(
            "core",
            &suite(&["leaf@2"]),
            &tmp.path().join("Cargo.toml"),
            tmp.path(),
        )
        .unwrap();
        let collector = read_toml(&out.collector_manifest);
        let deps = table(&collector, "dependencies");
        assert_eq!(
            deps.keys().cloned().collect::<Vec<_>>(),
            ["leaf_one", "leaf_two"]
        );
    }

    /// A `{ workspace = true }` dev-dependency that the workspace renames
    /// (`alias = { package = "realpkg" }` under `[workspace.dependencies]`)
    /// is found by its package name: Cargo reports the inherited rename.
    #[test]
    fn an_inherited_renamed_dev_dependency_is_found_by_its_package() {
        let tmp = TempDir::new().unwrap();
        write(
            &tmp.path().join("Cargo.toml"),
            "[workspace]\nmembers = [\"core\"]\n\n[workspace.dependencies]\n\
             alias = { package = \"realpkg\", path = \"realpkg\" }\n",
        );
        package_at(
            tmp.path(),
            "core",
            "core",
            "\n[dev-dependencies]\nalias = { workspace = true }\n",
        );
        package_at(tmp.path(), "realpkg", "realpkg", "");
        let out = synthesize(
            "core",
            &suite(&["realpkg"]),
            &tmp.path().join("core/Cargo.toml"),
            tmp.path(),
        )
        .unwrap();
        let collector = read_toml(&out.collector_manifest);
        let alias = dep_table(&collector, "dependencies", "alias");
        assert_eq!(
            alias.get("workspace").and_then(toml::Value::as_bool),
            Some(true)
        );
        assert_eq!(staged_dirs(&out).len(), 1, "{:?}", staged_dirs(&out));
    }

    /// One inherited path dependency referred to from both the dylib's
    /// `[dependencies]` and a collected dev-dependency is staged once:
    /// each `[workspace.dependencies]` entry is rewritten from the original
    /// (rewriting the rewritten entry staged the staged copy again).
    #[test]
    fn a_repeated_inherited_reference_is_staged_once() {
        let tmp = TempDir::new().unwrap();
        write(
            &tmp.path().join("Cargo.toml"),
            "[package]\nname = \"core\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n\
             [dependencies]\nhelper = { workspace = true }\n\n\
             [dev-dependencies]\nhelper = { workspace = true }\n\n\
             [workspace]\n\n[workspace.dependencies]\nhelper = { path = \"helper\" }\n",
        );
        write(&tmp.path().join("src/lib.rs"), "");
        package_at(tmp.path(), "helper", "helper", "");
        let out = synthesize(
            "core",
            &suite(&["helper"]),
            &tmp.path().join("Cargo.toml"),
            tmp.path(),
        )
        .unwrap();
        assert_eq!(staged_dirs(&out).len(), 1, "{:?}", staged_dirs(&out));
        let root = read_toml(&out.root_manifest);
        let helper = root["workspace"]["dependencies"]["helper"]["path"]
            .as_str()
            .unwrap()
            .to_string();
        assert_staged_dir(Some(&helper), "staged-path-deps/helper-");
    }

    /// A staged package builds no tests: its platform-specific
    /// dev-dependencies go with its top-level ones.
    #[test]
    fn platform_specific_dev_dependencies_are_not_staged() {
        let tmp = TempDir::new().unwrap();
        package_at(
            tmp.path(),
            ".",
            "core",
            "\n[dependencies]\nleaf = { path = \"leaf\" }\n\n[dev-dependencies]\nhelper = \"1\"\n\n\
             [target.'cfg(unix)'.dependencies]\nlibc = \"0.2\"\n\n\
             [target.'cfg(unix)'.dev-dependencies]\nunix-helper = \"1\"\n\n\
             [target.'cfg(windows)'.dev-dependencies]\nwin-helper = \"1\"\n",
        );
        package_at(tmp.path(), "leaf", "leaf", "");
        let out = synthesize(
            "core",
            &suite(&["helper"]),
            &tmp.path().join("Cargo.toml"),
            tmp.path(),
        )
        .unwrap();
        let dylib = read_toml(&out.staged_dylib_manifest);
        let targets = table(&dylib, "target");
        assert!(
            targets.contains_key("cfg(unix)") && !targets.contains_key("cfg(windows)"),
            "{targets:#?}"
        );
        let unix = targets["cfg(unix)"].as_table().unwrap();
        assert!(unix.contains_key("dependencies") && !unix.contains_key("dev-dependencies"));
    }

    /// A path dependency that is another package named like `dylib_crate`
    /// is not taken for the dylib (it was, by name, and the build used the
    /// staged dylib in its place): it cannot be staged beside it.
    #[test]
    fn a_package_named_like_the_dylib_is_not_taken_for_it() {
        let tmp = TempDir::new().unwrap();
        package_at(
            tmp.path(),
            ".",
            "core",
            "\n[dev-dependencies]\nnamesake = { path = \"other\", package = \"core\" }\n",
        );
        package_at(tmp.path(), "other", "core", "");
        let message = config_invalid_message(
            synthesize(
                "core",
                &suite(&["namesake"]),
                &tmp.path().join("Cargo.toml"),
                tmp.path(),
            )
            .unwrap_err(),
        );
        assert!(
            message.contains("is a package named `core` — dylib_crate's name — but not the dylib"),
            "{message}"
        );
        assert!(
            message.contains("\nFix: rename one of the two packages"),
            "{message}"
        );
    }

    /// Staged directory names carry the package's source: two packages
    /// whose names differ only in letter case get directories that differ
    /// in more than case, so a case-insensitive filesystem keeps them apart.
    #[test]
    fn staged_directories_of_packages_differing_in_case_stay_apart() {
        let tmp = TempDir::new().unwrap();
        package_at(
            tmp.path(),
            ".",
            "core",
            "\n[dependencies]\nupper = { path = \"upper\", package = \"Leaf\" }\n\
             lower = { path = \"lower\", package = \"leaf\" }\n\n\
             [dev-dependencies]\nhelper = \"1\"\n",
        );
        package_at(tmp.path(), "upper", "Leaf", "");
        package_at(tmp.path(), "lower", "leaf", "");
        let out = synthesize(
            "core",
            &suite(&["helper"]),
            &tmp.path().join("Cargo.toml"),
            tmp.path(),
        )
        .unwrap();
        let dirs = staged_dirs(&out);
        assert_eq!(dirs.len(), 2, "{dirs:?}");
        assert_ne!(dirs[0].to_ascii_lowercase(), dirs[1].to_ascii_lowercase());
    }

    /// A package named like lihaaf's dev-dependency collector would make the
    /// staged workspace hold two packages of one name.
    #[test]
    fn a_member_named_like_the_collector_is_config_invalid() {
        let tmp = TempDir::new().unwrap();
        write(
            &tmp.path().join("Cargo.toml"),
            "[workspace]\nmembers = [\"core\", \"collector\"]\n",
        );
        package_at(
            tmp.path(),
            "core",
            "core",
            "\n[dev-dependencies]\nhelper = \"1\"\n",
        );
        package_at(tmp.path(), "collector", super::COLLECTOR_PACKAGE, "");
        let message = config_invalid_message(
            synthesize(
                "core",
                &suite(&["helper"]),
                &tmp.path().join("core/Cargo.toml"),
                tmp.path(),
            )
            .unwrap_err(),
        );
        assert!(
            message.contains("the name of the package lihaaf writes to collect"),
            "{message}"
        );
        assert!(message.contains("\nFix: rename the package."), "{message}");
    }

    /// A path dependency from another workspace inherits from that
    /// workspace's tables, which the staged workspace does not have: here
    /// workspace `b`'s `leaf`, while the configuration package's workspace
    /// `a` declares a different `leaf` under the same key. Staging resolved
    /// it against `a`'s table and built `a`'s leaf in its place; such a
    /// manifest is now `CONFIG_INVALID` naming every inherited value — its
    /// dependencies of any table, its `[package]` fields, its `[lints]`.
    #[test]
    fn a_path_dependency_inheriting_from_another_workspace_is_config_invalid() {
        let tmp = TempDir::new().unwrap();
        let a = tmp.path().join("a");
        let b = tmp.path().join("b");
        write(
            &a.join("Cargo.toml"),
            "[workspace]\nmembers = [\"consumer\"]\n\n[workspace.dependencies]\n\
             leaf = { path = \"leaf\" }\n",
        );
        package_at(
            &a,
            "consumer",
            "core",
            "\n[dependencies]\nleaf = { workspace = true }\n\n\
             [dev-dependencies]\nhelper = { path = \"../../b/helper\" }\n",
        );
        package_at(&a, "leaf", "leaf", "");
        write(
            &b.join("Cargo.toml"),
            "[workspace]\nmembers = [\"helper\"]\n\n[workspace.package]\nversion = \"2.0.0\"\n\n\
             [workspace.lints.rust]\nunsafe_code = \"forbid\"\n\n\
             [workspace.dependencies]\nleaf = { path = \"leaf\" }\n",
        );
        write(
            &b.join("helper/Cargo.toml"),
            "[package]\nname = \"helper\"\nversion.workspace = true\nedition = \"2021\"\n\n\
             [lints]\nworkspace = true\n\n[dependencies]\nleaf = { workspace = true }\n\n\
             [target.'cfg(unix)'.build-dependencies]\nleaf = { workspace = true }\n",
        );
        write(&b.join("helper/src/lib.rs"), "");
        package_at(&b, "leaf", "leaf", "");

        let message = config_invalid_message(
            synthesize(
                "core",
                &suite(&["helper"]),
                &a.join("consumer/Cargo.toml"),
                tmp.path(),
            )
            .unwrap_err(),
        );
        for needle in [
            "b/helper/Cargo.toml`, which inherits `package.version`, `[lints]`, `leaf` in \
             [dependencies], `leaf` in [target.'cfg(unix)'.build-dependencies]",
            "is not a member of the workspace at",
            "\nFix: make the package a member of that workspace",
        ] {
            assert!(message.contains(needle), "{needle:?} not in: {message}");
        }
    }

    /// Inheriting is fine for a package of the configuration package's
    /// own workspace — the staged root carries its tables — and a path
    /// dependency from elsewhere stages as before when it inherits
    /// nothing.
    #[test]
    fn workspace_members_inherit_and_foreign_packages_need_not() {
        let tmp = TempDir::new().unwrap();
        let a = tmp.path().join("a");
        write(
            &a.join("Cargo.toml"),
            "[workspace]\nmembers = [\"consumer\", \"leaf\"]\n\n[workspace.dependencies]\n\
             leaf = { path = \"leaf\" }\n",
        );
        package_at(
            &a,
            "consumer",
            "core",
            "\n[dev-dependencies]\nhelper = { path = \"../../elsewhere/helper\" }\n\
             member-dep = { path = \"../member-dep\" }\n",
        );
        package_at(&a, "leaf", "leaf", "");
        // An implicit member (a path dependency under the root) that
        // inherits, and a package of no workspace that does not.
        package_at(
            &a,
            "member-dep",
            "member-dep",
            "\n[dependencies]\nleaf = { workspace = true }\n",
        );
        package_at(tmp.path(), "elsewhere/helper", "helper", "");
        let out = synthesize(
            "core",
            &suite(&["helper", "member-dep"]),
            &a.join("consumer/Cargo.toml"),
            tmp.path(),
        )
        .unwrap();
        let root = read_toml(&out.root_manifest);
        assert_staged_dir(
            root["workspace"]["dependencies"]["leaf"]["path"].as_str(),
            "staged-path-deps/leaf-",
        );
        assert_eq!(staged_dirs(&out).len(), 3, "{:?}", staged_dirs(&out));
    }

    /// The staged root is a virtual workspace, whose default resolver is
    /// 1, so it names the resolver the configuration package's workspace
    /// builds with: `[workspace] resolver`, else a root package's
    /// `[package] resolver` or the one its edition implies. A root package
    /// (on its own, or with `[workspace]`) used to stage under resolver 1
    /// whatever its edition.
    #[test]
    fn the_staged_root_names_the_workspaces_resolver() {
        let resolver = |manifest: &str, member: Option<&str>| {
            let tmp = TempDir::new().unwrap();
            write(&tmp.path().join("Cargo.toml"), manifest);
            write(&tmp.path().join("src/lib.rs"), "");
            let config = match member {
                Some(dir) => {
                    package_at(
                        tmp.path(),
                        dir,
                        "core",
                        "\n[dev-dependencies]\nhelper = \"1\"\n",
                    );
                    tmp.path().join(dir).join("Cargo.toml")
                }
                None => tmp.path().join("Cargo.toml"),
            };
            let out = synthesize("core", &suite(&["helper"]), &config, tmp.path()).unwrap();
            read_toml(&out.root_manifest)["workspace"]["resolver"]
                .as_str()
                .map(str::to_string)
        };
        let package = |extra: &str| {
            format!(
                "[package]\nname = \"core\"\nversion = \"0.1.0\"\n{extra}\n\
                 [dev-dependencies]\nhelper = \"1\"\n"
            )
        };
        let cases: [(String, Option<&str>, &str); 8] = [
            (package("edition = \"2021\"\n"), None, "2"),
            (package("edition = \"2024\"\n"), None, "3"),
            (package("edition = \"2018\"\n"), None, "1"),
            (package(""), None, "1"),
            (package("edition = \"2021\"\nresolver = \"1\"\n"), None, "1"),
            (package("edition = \"2021\"\n\n[workspace]\n"), None, "2"),
            (
                "[workspace]\nmembers = [\"core\"]\n".to_string(),
                Some("core"),
                "1",
            ),
            (
                "[workspace]\nmembers = [\"core\"]\nresolver = \"2\"\n".to_string(),
                Some("core"),
                "2",
            ),
        ];
        for (manifest, member, expected) in cases {
            assert_eq!(
                resolver(&manifest, member).as_deref(),
                Some(expected),
                "{manifest}"
            );
        }
    }

    /// An edition whose resolver lihaaf does not know, with no resolver
    /// named, is refused rather than guessed (Cargo rejects such an
    /// edition first today, so this checks the root context directly).
    #[test]
    fn an_edition_without_a_known_resolver_is_config_invalid() {
        let context = |manifest: &str| super::WorkspaceContext {
            manifest: PathBuf::from("/w/Cargo.toml"),
            dir: PathBuf::from("/w"),
            table: toml::from_str(manifest).unwrap(),
            declares_workspace: false,
        };
        let message = config_invalid_message(
            super::effective_resolver(&context("[package]\nname = \"core\"\nedition = \"2031\"\n"))
                .unwrap_err(),
        );
        assert!(message.contains("the edition \"2031\""), "{message}");
        assert_eq!(
            super::effective_resolver(&context(
                "[package]\nname = \"core\"\nedition.workspace = true\n\n\
                 [workspace.package]\nedition = \"2024\"\n",
            ))
            .unwrap(),
            "3",
            "an inherited edition is the workspace's"
        );
    }

    /// A package outside any workspace is its own root: its
    /// `[profile.*]`, `[patch.*]`, and `[replace]` apply, so the staged
    /// root carries them (paths made absolute). They used to be dropped —
    /// the profile — or refused as a member's — the patch and replacement.
    /// A patch of the dylib package itself is still refused.
    #[test]
    fn a_lone_packages_root_settings_are_carried() {
        // Cargo takes `[patch]` or `[replace]` in one manifest, not both.
        for (overrides, table, key) in [
            (
                "[patch.crates-io]\nhelper = { path = \"vendor/helper\" }\n",
                "patch",
                "crates-io",
            ),
            (
                "[replace]\n\"other:1.0.0\" = { path = \"vendor/other\" }\n",
                "replace",
                "other:1.0.0",
            ),
        ] {
            let tmp = TempDir::new().unwrap();
            package_at(
                tmp.path(),
                ".",
                "core",
                &format!(
                    "\n[dev-dependencies]\nhelper = \"1\"\n\n[profile.release]\n\
                     debug-assertions = true\n\n{overrides}"
                ),
            );
            package_at(tmp.path(), "vendor/helper", "helper", "");
            package_at(tmp.path(), "vendor/other", "other", "");
            let out = synthesize(
                "core",
                &suite(&["helper"]),
                &tmp.path().join("Cargo.toml"),
                tmp.path(),
            )
            .unwrap();
            let root = read_toml(&out.root_manifest);
            assert_eq!(
                root["profile"]["release"]["debug-assertions"].as_bool(),
                Some(true),
                "{table}"
            );
            let entry = &root[table][key];
            let path = entry
                .get("path")
                .or_else(|| entry.get("helper").and_then(|helper| helper.get("path")))
                .and_then(toml::Value::as_str)
                .map(PathBuf::from)
                .unwrap_or_else(|| panic!("{table}: {root:#?}"));
            assert!(path.is_absolute(), "{table}: {path:?}");
            assert!(
                path.canonicalize()
                    .unwrap()
                    .starts_with(tmp.path().canonicalize().unwrap()),
                "{table}: {path:?}"
            );
            let dylib = read_toml(&out.staged_dylib_manifest);
            assert!(dylib.get("patch").is_none() && dylib.get("replace").is_none());
        }

        let self_patch = TempDir::new().unwrap();
        package_at(
            self_patch.path(),
            ".",
            "core",
            "\n[dev-dependencies]\nhelper = \"1\"\n\n[patch.crates-io]\ncore = { path = \".\" }\n",
        );
        let message = config_invalid_message(
            synthesize(
                "core",
                &suite(&["helper"]),
                &self_patch.path().join("Cargo.toml"),
                self_patch.path(),
            )
            .unwrap_err(),
        );
        assert!(
            message.contains("[patch] entry `core` names dylib_crate `core`"),
            "{message}"
        );
    }
}
