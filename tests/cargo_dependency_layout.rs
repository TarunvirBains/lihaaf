//! Exercise both Cargo build paths against real, relocated library
//! artifacts, and the session's handling of dependency resolution
//! failures.
//!
//! Every test here runs real `cargo` builds of a tiny temp project, so
//! they only run when `LIHAAF_RUN_CARGO_BUILD_TESTS` is set (CI sets it).

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

fn cargo_build_tests_enabled() -> bool {
    std::env::var_os("LIHAAF_RUN_CARGO_BUILD_TESTS").is_some()
}

/// Write `contents` to `root/name`, creating parent directories.
fn write(root: &Path, name: &str, contents: &str) {
    let path = root.join(name);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, contents).unwrap();
}

/// A path-dependency package with one `pub struct Marker;`.
fn write_marker_package(root: &Path, dir: &str, package: &str) {
    write(
        root,
        &format!("{dir}/Cargo.toml"),
        &format!("[package]\nname = '{package}'\nversion = '0.0.0'\nedition = '2021'\n"),
    );
    write(root, &format!("{dir}/src/lib.rs"), "pub struct Marker;");
}

/// Run `cargo lihaaf <args>` in `root` with a private target dir and a
/// relocated build dir, offline.
fn run_lihaaf(root: &Path, args: &[&str], env: &[(&str, &std::ffi::OsStr)]) -> Output {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_cargo-lihaaf"));
    cmd.current_dir(root)
        .env("CARGO_TARGET_DIR", root.join("target"))
        .env("CARGO_BUILD_BUILD_DIR", root.join("build cache"))
        .env("CARGO_NET_OFFLINE", "true")
        .arg("lihaaf")
        .args(args);
    for (key, value) in env {
        cmd.env(key, value);
    }
    cmd.output().unwrap()
}

/// Both build paths resolve dependencies when the adopter's environment
/// configures its own Cargo build directory (`run_lihaaf` sets
/// `CARGO_BUILD_BUILD_DIR` to `build cache`). lihaaf pins the build
/// directory of its own builds, so nothing lands there.
#[test]
fn ordinary_and_staged_suites_resolve_dependencies_despite_a_configured_build_dir() {
    if !cargo_build_tests_enabled() {
        return;
    }

    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    write(
        root,
        "Cargo.toml",
        r#"[package]
name = "consumer"
version = "0.0.0"
edition = "2021"

[dependencies]
leaf = { path = "leaf" }

[dev-dependencies]
fixture-helper = { path = "helper" }

[package.metadata.lihaaf]
dylib_crate = "consumer"
extern_crates = ["consumer"]
fixture_dirs = ["ordinary"]

[[package.metadata.lihaaf.suite]]
name = "staged"
build_targets = ["tests"]
dev_deps = ["fixture-helper"]
fixture_dirs = ["staged"]
"#,
    );
    write(root, "src/lib.rs", "pub use leaf::Marker;");
    write_marker_package(root, "leaf", "leaf");
    write_marker_package(root, "helper", "fixture-helper");
    write(
        root,
        "ordinary/link.rs",
        "fn main() { let _ = consumer::Marker; }",
    );
    write(
        root,
        "staged/link.rs",
        "fn main() { let _ = (consumer::Marker, fixture_helper::Marker); }",
    );

    // The second run exercises cached compiler-artifact messages.
    for _ in 0..2 {
        let output = run_lihaaf(root, &[], &[]);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(output.status.success(), "{stderr}");
        assert!(stderr.contains("2 ok, 0 failed"), "{stderr}");
    }
    assert!(
        !root.join("build cache").exists(),
        "lihaaf's builds must not use the adopter's build directory"
    );
}

/// The probe shape that makes Cargo build a crate twice: `consumer`
/// (dylib) depends on `leaf` and on the proc macro `consumer-macros`,
/// which depends on `leaf` too — once compiled for the target (the copy
/// the dylib links), once for the host (the proc macro's copy). The
/// fixture names `leaf` in `dev_deps` and needs the dylib's copy: with
/// the other one, `leaf::Marker` and the dylib's re-export are different
/// types. `profile` is appended to `Cargo.toml`.
fn write_shared_leaf_consumer(root: &Path, profile: &str) {
    write(
        root,
        "Cargo.toml",
        &format!(
            r#"[package]
name = "consumer"
version = "0.0.0"
edition = "2021"

[dependencies]
leaf = {{ path = "leaf" }}
consumer-macros = {{ path = "macros" }}

[package.metadata.lihaaf]
dylib_crate = "consumer"
extern_crates = ["consumer", "consumer-macros"]
dev_deps = ["leaf"]
fixture_dirs = ["fixtures/compile_pass"]
{profile}"#
        ),
    );
    write(
        root,
        "src/lib.rs",
        "pub use consumer_macros::passthrough;\npub use leaf::Marker;\n",
    );
    write_marker_package(root, "leaf", "leaf");
    write(
        root,
        "macros/Cargo.toml",
        r#"[package]
name = "consumer-macros"
version = "0.0.0"
edition = "2021"

[lib]
proc-macro = true

[dependencies]
leaf = { path = "../leaf" }
"#,
    );
    write(
        root,
        "macros/src/lib.rs",
        "use proc_macro::TokenStream;\n\
         #[proc_macro]\n\
         pub fn passthrough(input: TokenStream) -> TokenStream {\n\
             let _ = leaf::Marker;\n\
             input\n\
         }\n",
    );
    write(
        root,
        "fixtures/compile_pass/same_leaf.rs",
        "fn main() {\n\
             let marker: consumer::Marker = leaf::Marker;\n\
             let _ = consumer_macros::passthrough!(marker);\n\
         }\n",
    );
}

/// Run the shared-leaf probe with `profile` settings and require the
/// fixture to receive the dylib's copy of `leaf`.
fn assert_fixture_gets_the_dylibs_copy(profile: &str) {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    write_shared_leaf_consumer(root, profile);
    let output = run_lihaaf(root, &[], &[]);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{profile}\n{stderr}");
    assert!(stderr.contains("1 ok, 0 failed"), "{stderr}");
    assert!(
        !stderr.contains("multiple different versions"),
        "the fixture received the proc macro's copy of `leaf`: {stderr}"
    );
}

#[test]
fn dev_dep_resolves_to_the_copy_the_dylib_links() {
    if !cargo_build_tests_enabled() {
        return;
    }
    assert_fixture_gets_the_dylibs_copy("");
}

/// A per-package override gives both builds of `leaf` a profile that
/// differs from the dylib's (debuginfo 2 on both copies, opt-level 3 on
/// the target copy and 0 on the host copy), so no profile comparison can
/// pick the dylib's copy. The build layout still separates them.
#[test]
fn dev_dep_resolves_to_the_dylibs_copy_under_a_per_package_profile() {
    if !cargo_build_tests_enabled() {
        return;
    }
    assert_fixture_gets_the_dylibs_copy("\n[profile.release.package.leaf]\ndebug = 2\n");
}

/// The dylib (a workspace member) gets debuginfo while every other
/// package, `leaf` included, does not: again neither copy of `leaf`
/// shares the dylib's profile.
#[test]
fn dev_dep_resolves_to_the_dylibs_copy_under_a_wildcard_package_profile() {
    if !cargo_build_tests_enabled() {
        return;
    }
    assert_fixture_gets_the_dylibs_copy(
        "\n[profile.release]\ndebug = true\n\n[profile.release.package.\"*\"]\ndebug = false\n",
    );
}

/// Two semver-incompatible versions of one package in the dylib's graph:
/// a bare entry is CONFIG_INVALID naming both versions (lihaaf does not
/// guess), and `name@version` picks one.
#[test]
fn several_versions_of_a_dev_dep_need_a_version_selector() {
    if !cargo_build_tests_enabled() {
        return;
    }

    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let manifest = |dev_dep: &str| {
        format!(
            r#"[package]
name = "consumer"
version = "0.0.0"
edition = "2021"

[dependencies]
leaf_one = {{ package = "leaf", path = "leaf1" }}
leaf_two = {{ package = "leaf", path = "leaf2" }}

[package.metadata.lihaaf]
dylib_crate = "consumer"
extern_crates = ["consumer"]
dev_deps = ["{dev_dep}"]
fixture_dirs = ["fixtures/compile_pass"]
"#
        )
    };
    write(root, "src/lib.rs", "pub use leaf_two::Two;\n");
    write(
        root,
        "leaf1/Cargo.toml",
        "[package]\nname = 'leaf'\nversion = '0.1.0'\nedition = '2021'\n",
    );
    write(root, "leaf1/src/lib.rs", "pub struct One;");
    write(
        root,
        "leaf2/Cargo.toml",
        "[package]\nname = 'leaf'\nversion = '0.2.0'\nedition = '2021'\n",
    );
    write(root, "leaf2/src/lib.rs", "pub struct Two;");
    write(
        root,
        "fixtures/compile_pass/uses_two.rs",
        "fn main() { let _: consumer::Two = leaf::Two; }",
    );

    write(root, "Cargo.toml", &manifest("leaf"));
    let output = run_lihaaf(root, &[], &[]);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(64), "{stderr}");
    assert!(stderr.contains("leaf@0.1.0"), "{stderr}");
    assert!(stderr.contains("leaf@0.2.0"), "{stderr}");
    assert!(
        stderr.contains("\"leaf@0.1\" or \"leaf@0.2\""),
        "the fix names selectors: {stderr}"
    );

    write(root, "Cargo.toml", &manifest("leaf@0.2"));
    let output = run_lihaaf(root, &[], &[]);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{stderr}");
    assert!(stderr.contains("1 ok, 0 failed"), "{stderr}");
}

/// A staged dev-dependency that depends on the dylib crate makes rustc
/// load the dylib crate as a dependency of that library, not through its
/// `--extern`. Every copy rustc can find must be lihaaf's: the managed
/// dylib in the fixture dependency directory, never Cargo's own build
/// output. The fixture that names only the helper exercises that path.
#[test]
fn fixtures_load_only_lihaafs_copies_of_the_dylib_and_its_dependencies() {
    if !cargo_build_tests_enabled() {
        return;
    }

    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    write(
        root,
        "Cargo.toml",
        r#"[package]
name = "consumer"
version = "0.0.0"
edition = "2021"

[dev-dependencies]
helper = { path = "helper" }

[package.metadata.lihaaf]
dylib_crate = "consumer"
extern_crates = ["consumer"]
dev_deps = ["helper"]
build_targets = ["tests"]
fixture_dirs = ["staged"]
"#,
    );
    write(root, "src/lib.rs", "pub struct Marker;");
    write(
        root,
        "helper/Cargo.toml",
        "[package]\nname = 'helper'\nversion = '0.0.0'\nedition = '2021'\n\n\
         [dependencies]\nconsumer = { path = '..' }\n",
    );
    write(
        root,
        "helper/src/lib.rs",
        "pub fn make() -> consumer::Marker { consumer::Marker }",
    );
    write(
        root,
        "staged/helper_only.rs",
        "fn main() { let _m = helper::make(); }",
    );
    write(
        root,
        "staged/uses_both.rs",
        "fn main() { let _m: consumer::Marker = helper::make(); }",
    );

    let output = run_lihaaf(root, &["--verbose", "-j", "1"], &[]);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{stderr}");
    assert!(stderr.contains("2 ok, 0 failed"), "{stderr}");

    let dependency_dir = root.join("target/lihaaf/deps");
    let invocations: Vec<&str> = stderr
        .lines()
        .skip_while(|line| !line.contains("rustc invocation"))
        .filter(|line| line.contains("\"rustc\""))
        .collect();
    assert_eq!(invocations.len(), 2, "{stderr}");
    for invocation in invocations {
        assert!(
            invocation.contains(&format!("dependency={}", dependency_dir.display())),
            "{invocation}"
        );
        assert_eq!(
            invocation.matches("dependency=").count(),
            1,
            "the dependency directory is the only search path: {invocation}"
        );
        assert!(
            !invocation.contains("lihaaf-build"),
            "no Cargo build directory may reach a fixture: {invocation}"
        );
    }
    let managed = dependency_dir.join(format!("libconsumer.{}", dylib_extension()));
    assert!(managed.is_file(), "{}", managed.display());
}

/// The platform dynamic-library extension.
fn dylib_extension() -> &'static str {
    if cfg!(target_os = "macos") {
        "dylib"
    } else if cfg!(windows) {
        "dll"
    } else {
        "so"
    }
}

/// The host triple of the active toolchain, as `rustc -vV` reports it.
fn host_triple() -> String {
    let output = Command::new("rustc").arg("-vV").output().unwrap();
    assert!(output.status.success());
    String::from_utf8(output.stdout)
        .unwrap()
        .lines()
        .find_map(|line| line.strip_prefix("host: "))
        .expect("rustc -vV reports the host")
        .to_string()
}

/// `(name, path)` of every `--extern` flag in the rustc invocations a
/// `--verbose` run printed, in order.
fn externs(stderr: &str) -> Vec<(String, PathBuf)> {
    const FLAG: &str = "\"--extern\" \"";
    let mut found = Vec::new();
    for line in stderr.lines().filter(|line| line.contains("\"rustc\"")) {
        let mut rest = line;
        while let Some(at) = rest.find(FLAG) {
            rest = &rest[at + FLAG.len()..];
            let end = rest.find('"').expect("a quoted --extern value");
            let (name, path) = rest[..end].split_once('=').expect("name=path");
            found.push((name.to_string(), PathBuf::from(path)));
            rest = &rest[end..];
        }
    }
    found
}

/// The file names in `dir` that start with `prefix`.
fn files_starting_with(dir: &Path, prefix: &str) -> Vec<String> {
    let mut names: Vec<String> = fs::read_dir(dir)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|name| name.starts_with(prefix))
        .collect();
    names.sort();
    names
}

/// A proc macro collected as a dev-dependency that itself depends on the
/// dylib crate: Cargo builds the dylib crate a second time, for the host,
/// to link into the proc macro. That build never reaches the fixture
/// dependency directory — the proc macro links it statically, and its
/// dynamic library would take the managed copy's file name — so the only
/// `libconsumer` there is the managed copy.
#[test]
fn a_proc_macro_dev_dependency_on_the_dylib_crate_loads_only_the_managed_copy() {
    if !cargo_build_tests_enabled() {
        return;
    }

    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    write(
        root,
        "Cargo.toml",
        r#"[package]
name = "consumer"
version = "0.0.0"
edition = "2021"

[dev-dependencies]
helper-macros = { path = "helper-macros" }

[package.metadata.lihaaf]
dylib_crate = "consumer"
extern_crates = ["consumer"]
dev_deps = ["helper-macros"]
build_targets = ["tests"]
fixture_dirs = ["fixtures/compile_pass"]
"#,
    );
    write(
        root,
        "src/lib.rs",
        "pub struct Marker;\npub const N: u32 = 3;\n",
    );
    write(
        root,
        "helper-macros/Cargo.toml",
        r#"[package]
name = "helper-macros"
version = "0.0.0"
edition = "2021"

[lib]
proc-macro = true

[dependencies]
consumer = { path = ".." }
"#,
    );
    write(
        root,
        "helper-macros/src/lib.rs",
        "use proc_macro::TokenStream;\n\
         #[proc_macro]\n\
         pub fn make(_input: TokenStream) -> TokenStream {\n\
             format!(\"{}u32\", consumer::N).parse().unwrap()\n\
         }\n",
    );
    write(
        root,
        "fixtures/compile_pass/uses_macro.rs",
        "fn main() { let _n: u32 = helper_macros::make!(); let _ = consumer::Marker; }",
    );

    let output = run_lihaaf(root, &["--verbose", "-j", "1"], &[]);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{stderr}");
    assert!(stderr.contains("1 ok, 0 failed"), "{stderr}");

    let dependency_dir = root.join("target/lihaaf/deps");
    let ext = dylib_extension();
    let externs = externs(&stderr);
    assert_eq!(externs.len(), 2, "{stderr}");
    assert_eq!(
        externs[0],
        (
            "consumer".to_string(),
            dependency_dir.join(format!("libconsumer.{ext}"))
        )
    );
    assert_eq!(externs[1].0, "helper_macros");
    assert_eq!(externs[1].1.parent(), Some(dependency_dir.as_path()));
    assert!(
        externs[1]
            .1
            .file_name()
            .unwrap()
            .to_string_lossy()
            .starts_with("libhelper_macros-"),
        "{externs:?}"
    );
    assert_eq!(
        files_starting_with(&dependency_dir, "libconsumer"),
        [format!("libconsumer.{ext}")],
        "only the managed copy of the dylib crate is in the directory"
    );
}

/// A path dependency with both `rlib` and `dylib` crate types, used by
/// the dylib and by the dylib's proc macro, is built once per side and
/// each build has a `libcommon` dynamic library of the same name. The
/// proc macro links its build statically, so the directory holds the
/// target side's — the one the dylib links — and the fixture runs.
#[test]
fn a_dylib_crate_type_dependency_of_the_dylib_and_its_proc_macro_resolves() {
    if !cargo_build_tests_enabled() {
        return;
    }

    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    write(
        root,
        "Cargo.toml",
        r#"[package]
name = "consumer"
version = "0.0.0"
edition = "2021"

[dependencies]
common = { path = "common" }
consumer-macros = { path = "macros" }

[package.metadata.lihaaf]
dylib_crate = "consumer"
extern_crates = ["consumer"]
fixture_dirs = ["fixtures/compile_pass"]
"#,
    );
    write(
        root,
        "src/lib.rs",
        "pub use consumer_macros::make;\npub use common::Shared;\n",
    );
    write(
        root,
        "common/Cargo.toml",
        "[package]\nname = 'common'\nversion = '0.0.0'\nedition = '2021'\n\n\
         [lib]\ncrate-type = ['rlib', 'dylib']\n",
    );
    write(
        root,
        "common/src/lib.rs",
        "pub struct Shared;\npub const N: u32 = 3;\n",
    );
    write(
        root,
        "macros/Cargo.toml",
        r#"[package]
name = "consumer-macros"
version = "0.0.0"
edition = "2021"

[lib]
proc-macro = true

[dependencies]
common = { path = "../common" }
"#,
    );
    write(
        root,
        "macros/src/lib.rs",
        "use proc_macro::TokenStream;\n\
         #[proc_macro]\n\
         pub fn make(_input: TokenStream) -> TokenStream {\n\
             format!(\"{}u32\", common::N).parse().unwrap()\n\
         }\n",
    );
    write(
        root,
        "fixtures/compile_pass/uses_macro.rs",
        "fn main() { let _n: u32 = consumer::make!(); let _ = consumer::Shared; }",
    );

    let output = run_lihaaf(root, &[], &[]);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{stderr}");
    assert!(stderr.contains("1 ok, 0 failed"), "{stderr}");

    let ext = dylib_extension();
    let dependency_dir = root.join("target/lihaaf/deps");
    let placed = dependency_dir.join(format!("libcommon.{ext}"));
    let target_side = root
        .join("target/lihaaf-build")
        .join(host_triple())
        .join(format!("release/libcommon.{ext}"));
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        assert_eq!(
            fs::metadata(&placed).unwrap().ino(),
            fs::metadata(&target_side).unwrap().ino(),
            "the placed libcommon is the target-side build"
        );
    }
    assert_eq!(fs::read(&placed).unwrap(), fs::read(&target_side).unwrap());
}

/// A dependency renamed in `Cargo.toml` (`alias = { package = "realpkg" }`)
/// is listed by its key and reaches fixtures under it, as Cargo would
/// pass it.
#[test]
fn renamed_dependency_reaches_fixtures_under_its_key() {
    if !cargo_build_tests_enabled() {
        return;
    }

    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    write(
        root,
        "Cargo.toml",
        r#"[package]
name = "consumer"
version = "0.0.0"
edition = "2021"

[dependencies]
alias = { package = "realpkg", path = "realpkg" }

[package.metadata.lihaaf]
dylib_crate = "consumer"
extern_crates = ["consumer"]
dev_deps = ["alias"]
fixture_dirs = ["fixtures/compile_pass"]
"#,
    );
    write(root, "src/lib.rs", "pub use alias::R;");
    write_marker_package(root, "realpkg", "realpkg");
    write(root, "realpkg/src/lib.rs", "pub struct R;");
    write(
        root,
        "fixtures/compile_pass/uses_alias.rs",
        "fn main() { let _: consumer::R = alias::R; }",
    );

    let output = run_lihaaf(root, &[], &[]);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{stderr}");
    assert!(stderr.contains("1 ok, 0 failed"), "{stderr}");
}

/// In a `build_targets = ["tests"]` suite, a dev-dependency whose library
/// name differs from its package name (`pkg-a` with `[lib] name = "liba"`)
/// is listed by its key and imported by fixtures as `liba`; listing the
/// library name gets a precise hint.
#[test]
fn staged_dev_dep_is_listed_by_key_and_imported_by_library_name() {
    if !cargo_build_tests_enabled() {
        return;
    }

    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let manifest = |dev_dep: &str| {
        format!(
            r#"[package]
name = "consumer"
version = "0.0.0"
edition = "2021"

[dev-dependencies]
pkg-a = {{ path = "pkg-a" }}

[package.metadata.lihaaf]
dylib_crate = "consumer"
extern_crates = ["consumer"]
dev_deps = ["{dev_dep}"]
build_targets = ["tests"]
fixture_dirs = ["staged"]
"#
        )
    };
    write(root, "src/lib.rs", "pub struct Marker;");
    write(
        root,
        "pkg-a/Cargo.toml",
        "[package]\nname = 'pkg-a'\nversion = '0.0.0'\nedition = '2021'\n\n[lib]\nname = 'liba'\n",
    );
    write(root, "pkg-a/src/lib.rs", "pub struct A;");
    write(
        root,
        "staged/uses_liba.rs",
        "fn main() { let _ = (consumer::Marker, liba::A); }",
    );

    write(root, "Cargo.toml", &manifest("pkg-a"));
    let output = run_lihaaf(root, &[], &[]);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{stderr}");
    assert!(stderr.contains("1 ok, 0 failed"), "{stderr}");

    write(root, "Cargo.toml", &manifest("liba"));
    let output = run_lihaaf(root, &[], &[]);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(64), "{stderr}");
    assert!(
        stderr.contains("`liba` is the library of the [dev-dependencies] entry `pkg-a`"),
        "{stderr}"
    );
}

/// A named suite that inherits `dev_deps` naming an optional dependency
/// its own (non-inherited) features leave off is CONFIG_INVALID, and the
/// message names the inheritance, the feature, and both fixes. Skipping
/// the entry would hand that suite's fixtures an unresolved crate whose
/// errors `--bless` could record.
#[test]
fn inherited_entry_for_an_unbuilt_optional_dependency_is_explained() {
    if !cargo_build_tests_enabled() {
        return;
    }

    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    write(
        root,
        "Cargo.toml",
        r#"[package]
name = "consumer"
version = "0.0.0"
edition = "2021"

[features]
with-extra = ["dep:extra"]

[dependencies]
extra = { path = "extra", optional = true }

[package.metadata.lihaaf]
dylib_crate = "consumer"
extern_crates = ["consumer"]
features = ["with-extra"]
dev_deps = ["extra"]
fixture_dirs = ["fixtures/default"]

[[package.metadata.lihaaf.suite]]
name = "lean"
fixture_dirs = ["fixtures/lean"]
"#,
    );
    write(root, "src/lib.rs", "pub struct Marker;");
    write_marker_package(root, "extra", "extra");
    write(
        root,
        "fixtures/default/uses_extra.rs",
        "fn main() { let _ = (consumer::Marker, extra::Marker); }",
    );
    write(
        root,
        "fixtures/lean/plain.rs",
        "fn main() { let _ = consumer::Marker; }",
    );

    let output = run_lihaaf(root, &[], &[]);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(64), "{stderr}");
    assert!(
        !stderr.contains("fixtures/default/uses_extra.rs"),
        "no suite's fixtures run before every suite resolved: {stderr}"
    );
    for expected in [
        "suite \"lean\": dev_deps entry \"extra\" does not resolve",
        "`extra` is an optional dependency of `consumer`",
        "feature `with-extra`",
        "inherits the top-level [package.metadata.lihaaf] list",
        "dev_deps = []",
    ] {
        assert!(stderr.contains(expected), "{expected}: {stderr}");
    }

    // Following the fix: the suite gets its own list.
    let fixed = fs::read_to_string(root.join("Cargo.toml"))
        .unwrap()
        .replace(
            "fixture_dirs = [\"fixtures/lean\"]",
            "fixture_dirs = [\"fixtures/lean\"]\ndev_deps = []",
        );
    write(root, "Cargo.toml", &fixed);
    let output = run_lihaaf(root, &[], &[]);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{stderr}");
    assert!(stderr.contains("2 ok, 0 failed"), "{stderr}");
}

/// A dependency declared only for another platform is not built here;
/// the error names the platform table and the host.
#[cfg(not(windows))]
#[test]
fn platform_specific_dependency_for_another_host_is_explained() {
    if !cargo_build_tests_enabled() {
        return;
    }

    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    write(
        root,
        "Cargo.toml",
        r#"[package]
name = "consumer"
version = "0.0.0"
edition = "2021"

[target.'cfg(windows)'.dependencies]
winonly = { path = "winonly" }

[package.metadata.lihaaf]
dylib_crate = "consumer"
extern_crates = ["consumer"]
dev_deps = ["winonly"]
fixture_dirs = ["fixtures/compile_pass"]
"#,
    );
    write(root, "src/lib.rs", "pub struct Marker;");
    write_marker_package(root, "winonly", "winonly");
    write(
        root,
        "fixtures/compile_pass/plain.rs",
        "fn main() { let _ = consumer::Marker; }",
    );

    let output = run_lihaaf(root, &[], &[]);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(64), "{stderr}");
    assert!(
        stderr.contains("declared in [target.'cfg(windows)'.dependencies] of `consumer`"),
        "{stderr}"
    );
    assert!(
        stderr.contains("did not build it for this host"),
        "{stderr}"
    );
}

/// Two suites: `default` (a compile_fail fixture without a snapshot) and
/// `second`, configured by `second_suite`. Running with `--bless` would
/// create `fixtures/default/first.stderr` if the default suite's
/// fixtures ran.
fn write_two_suite_consumer(root: &Path, extra_package: &str, second_suite: &str) {
    write(
        root,
        "Cargo.toml",
        &format!(
            r#"[package]
name = "consumer"
version = "0.0.0"
edition = "2021"
{extra_package}
[package.metadata.lihaaf]
dylib_crate = "consumer"
extern_crates = ["consumer"]
fixture_dirs = ["fixtures/default"]

[[package.metadata.lihaaf.suite]]
name = "second"
{second_suite}
"#
        ),
    );
    write(root, "src/lib.rs", "pub struct Marker;");
    write(
        root,
        "fixtures/default/first.rs",
        "fn main() { let _: u8 = consumer::Marker; }",
    );
}

/// A configuration error that needs no build — here a named suite whose
/// fixture directory does not exist — stops the session before any suite
/// is built or any fixture runs, even when it is in a later suite.
#[test]
fn a_later_suites_static_error_stops_the_session_before_any_build() {
    if !cargo_build_tests_enabled() {
        return;
    }

    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    write_two_suite_consumer(root, "", "fixture_dirs = [\"fixtures/missing\"]");

    let output = run_lihaaf(root, &["--bless"], &[]);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(64), "{stderr}");
    assert!(
        stderr.contains("suite \"second\".fixture_dirs resolves to zero existing directories"),
        "{stderr}"
    );
    assert!(!stderr.contains("built consumer dylib"), "{stderr}");
    assert!(!root.join("fixtures/default/first.stderr").exists());
}

/// A resolution error in a later suite surfaces after every suite is
/// built but before any fixture runs: nothing is blessed.
#[test]
fn a_later_suites_resolution_error_stops_the_session_before_any_fixture() {
    if !cargo_build_tests_enabled() {
        return;
    }

    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    write_two_suite_consumer(
        root,
        "",
        "fixture_dirs = [\"fixtures/second\"]\ndev_deps = [\"absent\"]",
    );
    write(
        root,
        "fixtures/second/plain.rs",
        "fn main() { let _ = consumer::Marker; }",
    );

    let output = run_lihaaf(root, &["--bless"], &[]);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(64), "{stderr}");
    assert!(
        stderr.contains("suite \"second\": dev_deps entry \"absent\" does not resolve"),
        "{stderr}"
    );
    assert!(!stderr.contains("BLESSED"), "{stderr}");
    assert!(!root.join("fixtures/default/first.stderr").exists());
}

/// A `dev_deps` entry the build graph does not contain stops the session
/// with CONFIG_INVALID before any fixture runs, instead of handing
/// fixtures a crate-resolution error to compare or bless.
#[test]
fn dev_dep_missing_from_the_graph_is_config_invalid() {
    if !cargo_build_tests_enabled() {
        return;
    }

    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    write(
        root,
        "Cargo.toml",
        r#"[package]
name = "consumer"
version = "0.0.0"
edition = "2021"

[package.metadata.lihaaf]
dylib_crate = "consumer"
extern_crates = ["consumer"]
dev_deps = ["absent"]
fixture_dirs = ["fixtures/compile_fail"]
"#,
    );
    write(root, "src/lib.rs", "pub struct Marker;");
    write(
        root,
        "fixtures/compile_fail/uses_absent.rs",
        "fn main() { let _ = absent::Thing; }",
    );

    let output = run_lihaaf(root, &["--bless"], &[]);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(64), "{stderr}");
    assert!(
        stderr.contains("dev_deps entry \"absent\" does not resolve: no dependency of `consumer` is named `absent`"),
        "{stderr}"
    );
    assert!(
        !root
            .join("fixtures/compile_fail/uses_absent.stderr")
            .exists(),
        "no snapshot may be blessed when resolution fails"
    );
}

/// The real rustc of the active toolchain (absolute path).
#[cfg(unix)]
fn real_rustc() -> PathBuf {
    let sysroot = Command::new("rustc")
        .args(["--print", "sysroot"])
        .output()
        .unwrap();
    assert!(sysroot.status.success());
    let rustc = PathBuf::from(String::from_utf8(sysroot.stdout).unwrap().trim()).join("bin/rustc");
    assert!(rustc.is_file(), "{}", rustc.display());
    rustc
}

/// Install a `rustc` wrapper at `root/fake-bin/rustc` and return the
/// environment that puts it first on `PATH`.
///
/// The wrapper runs `fixture_script` (POSIX shell) for every fixture
/// compile — the only rustc invocations with `--crate-type=bin` — and
/// hands everything else (toolchain capture, freshness checks) to the
/// real rustc. Cargo's own build uses the real rustc through `RUSTC`.
#[cfg(unix)]
fn fake_rustc_env(root: &Path, fixture_script: &str) -> Vec<(&'static str, std::ffi::OsString)> {
    use std::os::unix::fs::PermissionsExt;

    let real = real_rustc();
    let bin = root.join("fake-bin");
    write(
        root,
        "fake-bin/rustc",
        &format!(
            "#!/bin/sh\n\
             for arg in \"$@\"; do\n\
               if [ \"$arg\" = \"--crate-type=bin\" ]; then\n\
                 {fixture_script}\n\
               fi\n\
             done\n\
             exec '{real}' \"$@\"\n",
            real = real.display(),
        ),
    );
    fs::set_permissions(bin.join("rustc"), fs::Permissions::from_mode(0o755)).unwrap();
    let mut path = std::ffi::OsString::from(&bin);
    path.push(":");
    path.push(std::env::var_os("PATH").unwrap_or_default());
    vec![("PATH", path), ("RUSTC", real.into_os_string())]
}

/// `fake_rustc_env` in the borrowed shape `run_lihaaf` takes.
#[cfg(unix)]
fn env_refs<'a>(
    env: &'a [(&'static str, std::ffi::OsString)],
) -> Vec<(&'static str, &'a std::ffi::OsStr)> {
    env.iter().map(|(k, v)| (*k, v.as_os_str())).collect()
}

/// A single-crate consumer whose default suite holds the compile_fail
/// fixtures named in `fixtures` (each `fn main() { let _ = consumer::Marker; }`).
#[cfg(unix)]
fn write_single_crate_consumer(root: &Path, fixtures: &[&str]) {
    write(
        root,
        "Cargo.toml",
        r#"[package]
name = "consumer"
version = "0.0.0"
edition = "2021"

[package.metadata.lihaaf]
dylib_crate = "consumer"
extern_crates = ["consumer"]
fixture_dirs = ["fixtures/compile_fail"]
"#,
    );
    write(root, "src/lib.rs", "pub struct Marker;");
    for name in fixtures {
        write(
            root,
            &format!("fixtures/compile_fail/{name}.rs"),
            "fn main() { let _ = consumer::Marker; }",
        );
    }
}

/// When rustc cannot load a crate lihaaf supplies, the session stops
/// with CRATE_LOAD_FAILED (exit 68) — in check mode even when the
/// committed snapshot recorded that very failure, and in bless mode
/// without touching any snapshot.
///
/// The broken environment is simulated by a `rustc` wrapper that answers
/// every fixture compile with an E0463 for the dylib crate.
#[cfg(unix)]
#[test]
fn crate_load_failures_stop_the_session_and_are_never_blessed() {
    if !cargo_build_tests_enabled() {
        return;
    }

    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    write_single_crate_consumer(root, &["a_recorded", "b_unrecorded"]);
    let recorded = "error[E0463]: can't find crate for `consumer`\n";
    write(root, "fixtures/compile_fail/a_recorded.stderr", recorded);
    write(
        root,
        "fake-bin/e0463.json",
        concat!(
            r#"{"$message_type":"diagnostic","message":"can't find crate for `consumer`","#,
            r#""code":{"code":"E0463","explanation":null},"level":"error","spans":[],"#,
            r#""children":[],"rendered":"error[E0463]: can't find crate for `consumer`\n"}"#,
            "\n",
        ),
    );
    let env = fake_rustc_env(
        root,
        &format!(
            "cat '{}' >&2; exit 1",
            root.join("fake-bin/e0463.json").display()
        ),
    );

    for args in [&["-j", "1"][..], &["-j", "1", "--bless"][..]] {
        let output = run_lihaaf(root, args, &env_refs(&env));
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.status.code(), Some(68), "{args:?}: {stderr}");
        assert!(stderr.contains("CRATE_LOAD_FAILED"), "{stderr}");
        assert!(
            stderr.contains("rustc could not find a crate lihaaf supplies"),
            "{stderr}"
        );
        assert!(
            stderr.contains("fixture fixtures/compile_fail/a_recorded.rs"),
            "{stderr}"
        );
        assert!(!stderr.contains("BLESSED"), "{stderr}");
        assert_eq!(
            fs::read_to_string(root.join("fixtures/compile_fail/a_recorded.stderr")).unwrap(),
            recorded
        );
        assert!(
            !root
                .join("fixtures/compile_fail/b_unrecorded.stderr")
                .exists()
        );
    }
}

/// A rustc run that fails without reporting any error diagnostic (here:
/// plain text about an unreadable argument, as rustc prints before its
/// JSON emitter is up) is an environment failure: exit 68, nothing
/// blessed, instead of a snapshot holding rustc's complaint.
#[cfg(unix)]
#[test]
fn rustc_failing_without_a_diagnostic_stops_the_session() {
    if !cargo_build_tests_enabled() {
        return;
    }

    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    write_single_crate_consumer(root, &["unrecorded"]);
    let env = fake_rustc_env(
        root,
        "echo 'error: Failed to load argument file: IO Error: missing' >&2; exit 1",
    );

    let output = run_lihaaf(root, &["-j", "1", "--bless"], &env_refs(&env));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(68), "{stderr}");
    assert!(
        stderr.contains("rustc failed without reporting a compiler diagnostic"),
        "{stderr}"
    );
    assert!(
        stderr.contains("Failed to load argument file"),
        "rustc's own output is shown: {stderr}"
    );
    assert!(
        !root
            .join("fixtures/compile_fail/unrecorded.stderr")
            .exists(),
        "{stderr}"
    );
}

/// `--bless` records the output of the rustc run that was classified and
/// never runs rustc a second time. The wrapper numbers its fixture runs,
/// so a second run would show up both in the snapshot and in the count.
#[cfg(unix)]
#[test]
fn bless_records_the_classified_run_without_rerunning_rustc() {
    if !cargo_build_tests_enabled() {
        return;
    }

    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    write_single_crate_consumer(root, &["drifted"]);
    write(
        root,
        "fixtures/compile_fail/drifted.stderr",
        "error: stale\n",
    );
    let counter = root.join("fake-bin/runs");
    let env = fake_rustc_env(
        root,
        &format!(
            "n=$(cat '{counter}' 2>/dev/null || echo 0); n=$((n + 1)); echo $n > '{counter}'; \
             printf '{{\"$message_type\":\"diagnostic\",\"message\":\"run %s\",\"code\":null,\
             \"level\":\"error\",\"spans\":[],\"children\":[],\"rendered\":\"error: run %s\\\\n\"}}\\n' \
             $n $n >&2; exit 1",
            counter = counter.display(),
        ),
    );

    let output = run_lihaaf(root, &["-j", "1", "--bless"], &env_refs(&env));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{stderr}");
    assert!(stderr.contains("BLESSED"), "{stderr}");
    assert_eq!(
        fs::read_to_string(root.join("fixtures/compile_fail/drifted.stderr")).unwrap(),
        "error: run 1\n"
    );
    assert_eq!(fs::read_to_string(&counter).unwrap().trim(), "1");
}
