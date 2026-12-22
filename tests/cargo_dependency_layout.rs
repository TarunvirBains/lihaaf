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
/// relocated build dir, offline, and without the caller's compiler flags
/// (tests that need flags pass them in `env`).
fn run_lihaaf(root: &Path, args: &[&str], env: &[(&str, &std::ffi::OsStr)]) -> Output {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_cargo-lihaaf"));
    cmd.current_dir(root)
        .env("CARGO_TARGET_DIR", root.join("target"))
        .env("CARGO_BUILD_BUILD_DIR", root.join("build cache"))
        .env("CARGO_NET_OFFLINE", "true")
        .env_remove("RUSTFLAGS")
        .env_remove("CARGO_ENCODED_RUSTFLAGS")
        .arg("lihaaf")
        .args(args);
    for (key, value) in env {
        cmd.env(key, value);
    }
    cmd.output().unwrap()
}

/// `dylib_crate` must name a member of the configuration package's
/// workspace: a path dependency outside it, or a mistyped name, is
/// CONFIG_INVALID listing the members, before anything is built.
#[test]
fn a_dylib_crate_outside_the_workspace_is_config_invalid_before_any_build() {
    if !cargo_build_tests_enabled() {
        return;
    }

    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("ws");
    let manifest = |dylib: &str| {
        format!(
            r#"[package]
name = "consumer-tests"
version = "0.0.0"
edition = "2021"

[dependencies]
other = {{ path = "../other" }}

[workspace]

[package.metadata.lihaaf]
dylib_crate = "{dylib}"
extern_crates = ["{dylib}"]
fixture_dirs = ["fixtures"]
"#
        )
    };
    write(&root, "src/lib.rs", "");
    write_marker_package(dir.path(), "other", "other");
    write(
        &root,
        "fixtures/uses_other.rs",
        "fn main() { let _ = other::Marker; }",
    );
    for dylib in ["other", "consumer-test"] {
        write(&root, "Cargo.toml", &manifest(dylib));
        let output = run_lihaaf(&root, &[], &[]);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.status.code(), Some(64), "{dylib}: {stderr}");
        assert!(
            stderr.contains(&format!(
                "dylib_crate `{dylib}` names no member of the workspace at {} (its members: \
                 `consumer-tests`).",
                root.display()
            )),
            "{dylib}: {stderr}"
        );
        assert!(
            !root.join("target/lihaaf-build").exists(),
            "{dylib}: nothing was built"
        );
    }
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

/// A declaration the build does not compile never receives a library
/// another dependency builds: `mid` builds `leaf` and `winonly`, while
/// `consumer` declares `leaf` as the optional `local`, left off, and
/// `winonly` only for Windows. Each entry used to receive `mid`'s build —
/// a fixture importing `local::LEAF` compiled — and now each is
/// `CONFIG_INVALID` saying why the build leaves it out. The Unix-only
/// declaration of `unixonly`, which this host builds, is passed: its
/// fixture compiles against its own export.
#[cfg(unix)]
#[test]
fn declarations_the_build_does_not_compile_never_receive_another_edges_build() {
    if !cargo_build_tests_enabled() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let manifest = |entry: &str| {
        format!(
            r#"[package]
name = "consumer"
version = "0.0.0"
edition = "2021"

[dependencies]
mid = {{ path = "mid" }}
local = {{ package = "leaf", path = "leaf", optional = true }}

[target.'cfg(windows)'.dependencies]
winonly = {{ path = "winonly" }}

[target.'cfg(unix)'.dependencies]
unixonly = {{ path = "unixonly" }}

[workspace]

[package.metadata.lihaaf]
dylib_crate = "consumer"
extern_crates = ["consumer", "{entry}"]
fixture_dirs = ["fixtures"]
"#
        )
    };
    write(root, "src/lib.rs", "pub use mid::uses;\n");
    for (dir, name, export) in [
        ("leaf", "leaf", "pub const LEAF: u8 = 1;"),
        ("winonly", "winonly", "pub const WINONLY: u8 = 2;"),
        ("unixonly", "unixonly", "pub const UNIXONLY: u8 = 3;"),
    ] {
        write(
            root,
            &format!("{dir}/Cargo.toml"),
            &format!("[package]\nname = '{name}'\nversion = '0.0.0'\nedition = '2021'\n"),
        );
        write(root, &format!("{dir}/src/lib.rs"), export);
    }
    write(
        root,
        "mid/Cargo.toml",
        "[package]\nname = 'mid'\nversion = '0.0.0'\nedition = '2021'\n\n\
         [dependencies]\nleaf = { path = '../leaf' }\nwinonly = { path = '../winonly' }\n",
    );
    write(
        root,
        "mid/src/lib.rs",
        "pub fn uses() -> u8 { leaf::LEAF + winonly::WINONLY }\n",
    );

    for (entry, fixture, cause) in [
        (
            "local",
            "fn main() { let _ = local::LEAF; }",
            "`local` is an optional dependency of `consumer`",
        ),
        (
            "winonly",
            "fn main() { let _ = winonly::WINONLY; }",
            "`winonly` is declared in [target.'cfg(windows)'.dependencies] of `consumer`, and \
             Cargo did not build it for this host",
        ),
    ] {
        write(root, "Cargo.toml", &manifest(entry));
        write(root, "fixtures/uses_it.rs", fixture);
        let output = run_lihaaf(root, &[], &[]);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.status.code(), Some(64), "{entry}: {stderr}");
        assert!(stderr.contains(cause), "{entry}: {stderr}");
    }

    write(root, "Cargo.toml", &manifest("unixonly"));
    write(
        root,
        "fixtures/uses_it.rs",
        "fn main() { assert_eq!(unixonly::UNIXONLY, 3); }",
    );
    let output = run_lihaaf(root, &[], &[]);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{stderr}");
    assert!(stderr.contains("1 ok, 0 failed"), "{stderr}");
}

/// A staged suite builds with the feature resolver and the release
/// profile of the workspace it stages, which here is `consumer` itself:
/// on its own (no `[workspace]` table, so its `[profile.release]` and its
/// edition's resolver are the root's) and as a package+workspace root
/// that names no resolver. The staged virtual root dropped the lone
/// package's profile and, for both, defaulted to resolver 1, which turns
/// on a feature a Windows-only declaration asks for on every host. One
/// fixture checks the dylib was built with the profile's debug
/// assertions, the other that the Windows-only feature stayed off.
#[test]
fn a_staged_suite_builds_with_the_root_packages_resolver_and_profile() {
    if !cargo_build_tests_enabled() {
        return;
    }
    for workspace_table in ["", "\n[workspace]\n"] {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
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

[target.'cfg(windows)'.dependencies]
leaf = {{ path = "leaf", features = ["windows-only"] }}

[dev-dependencies]
fixture-helper = {{ path = "helper" }}

[profile.release]
debug-assertions = true
{workspace_table}
[package.metadata.lihaaf]
dylib_crate = "consumer"
extern_crates = ["consumer"]
build_targets = ["tests"]
dev_deps = ["fixture-helper"]
fixture_dirs = ["fixtures"]
"#
            ),
        );
        write(
            root,
            "src/lib.rs",
            "pub const DEBUG_ASSERTIONS: bool = cfg!(debug_assertions);\n\
             pub const LEAF_WINDOWS_ONLY: bool = leaf::WINDOWS_ONLY;\n",
        );
        write(
            root,
            "leaf/Cargo.toml",
            "[package]\nname = 'leaf'\nversion = '0.0.0'\nedition = '2021'\n\n\
             [features]\nwindows-only = []\n",
        );
        write(
            root,
            "leaf/src/lib.rs",
            "pub const WINDOWS_ONLY: bool = cfg!(feature = \"windows-only\");",
        );
        write_marker_package(root, "helper", "fixture-helper");
        write(
            root,
            "fixtures/profile.rs",
            "const _: () = assert!(consumer::DEBUG_ASSERTIONS, \"built without the profile\");\n\
             fn main() {}\n",
        );
        write(
            root,
            "fixtures/resolver.rs",
            "const _: () = assert!(!consumer::LEAF_WINDOWS_ONLY, \"built under resolver 1\");\n\
             fn main() {}\n",
        );
        let output = run_lihaaf(root, &[], &[]);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(output.status.success(), "{workspace_table:?}: {stderr}");
        assert!(
            stderr.contains("2 ok, 0 failed"),
            "{workspace_table:?}: {stderr}"
        );
    }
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

/// `leaf` 0.1.0 in `leaf1/` (with `pub struct One;`) and `leaf` 0.2.0 in
/// `leaf2/` (with `pub struct Two;`), both with `pub struct Shared;`: one
/// package name, two packages.
fn write_two_leaf_versions(root: &Path) {
    write(
        root,
        "leaf1/Cargo.toml",
        "[package]\nname = 'leaf'\nversion = '0.1.0'\nedition = '2021'\n",
    );
    write(
        root,
        "leaf1/src/lib.rs",
        "pub struct One;\npub struct Shared;\n",
    );
    write(
        root,
        "leaf2/Cargo.toml",
        "[package]\nname = 'leaf'\nversion = '0.2.0'\nedition = '2021'\n",
    );
    write(
        root,
        "leaf2/src/lib.rs",
        "pub struct Two;\npub struct Shared;\n",
    );
}

/// True when the library file at `path` was compiled from the package in
/// the directory named `package_dir`: rustc records the source file paths
/// in a library's metadata.
fn built_from(path: &Path, package_dir: &str) -> bool {
    let bytes = fs::read(path).unwrap();
    let needle = format!("{package_dir}/src/lib.rs");
    bytes
        .windows(needle.len())
        .any(|window| window == needle.as_bytes())
}

/// Two renamed dependencies of one package name (`leaf_one`, `leaf_two`)
/// are two declarations, each resolved from its own directory: the key
/// reaches fixtures as itself, a version contradicting the key's build is
/// CONFIG_INVALID before anything is blessed, and the bare package name
/// asks for a key.
#[test]
fn renamed_dependencies_of_one_package_resolve_by_their_keys() {
    if !cargo_build_tests_enabled() {
        return;
    }

    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let manifest = |dev_dep: &str, fixtures: &str| {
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
fixture_dirs = ["{fixtures}"]
"#
        )
    };
    write(root, "src/lib.rs", "pub use leaf_two::Two;\n");
    write_two_leaf_versions(root);
    write(
        root,
        "fixtures/compile_pass/uses_two.rs",
        "fn main() { let _: consumer::Two = leaf_two::Two; }",
    );
    write(
        root,
        "fixtures/compile_fail/wrong_type.rs",
        "fn main() { let _: u8 = leaf_two::Two; }",
    );

    write(
        root,
        "Cargo.toml",
        &manifest("leaf_two", "fixtures/compile_pass"),
    );
    let output = run_lihaaf(root, &["--verbose", "-j", "1"], &[]);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{stderr}");
    assert!(stderr.contains("1 ok, 0 failed"), "{stderr}");
    let externs = externs(&stderr);
    assert_eq!(externs.len(), 2, "{stderr}");
    let (name, path) = &externs[1];
    assert_eq!(name, "leaf_two");
    assert_eq!(
        path.parent(),
        Some(root.join("target/lihaaf/deps").as_path())
    );
    assert!(built_from(path, "leaf2"), "{}", path.display());
    assert!(!built_from(path, "leaf1"), "{}", path.display());

    // A version the key's build does not have names the declaration and
    // the key that has it; nothing runs, nothing is blessed.
    write(
        root,
        "Cargo.toml",
        &manifest("leaf_two@0.1", "fixtures/compile_fail"),
    );
    let output = run_lihaaf(root, &["--bless"], &[]);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(64), "{stderr}");
    for expected in [
        "dev_deps entry \"leaf_two@0.1\" does not resolve: it names version 0.1",
        "`leaf_two` in [dependencies] of `consumer` is leaf@0.2.0",
        "list \"leaf_one\"",
    ] {
        assert!(stderr.contains(expected), "{expected}: {stderr}");
    }
    assert!(
        !root
            .join("fixtures/compile_fail/wrong_type.stderr")
            .exists()
    );

    // The bare package name names both declarations.
    write(
        root,
        "Cargo.toml",
        &manifest("leaf", "fixtures/compile_fail"),
    );
    let output = run_lihaaf(root, &["--bless"], &[]);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(64), "{stderr}");
    assert!(
        stderr.contains("list the key fixtures import: \"leaf_one\" or \"leaf_two\""),
        "{stderr}"
    );
    assert!(
        !root
            .join("fixtures/compile_fail/wrong_type.stderr")
            .exists()
    );
}

/// The dylib declares `leaf` 0.2 directly while one of its dependencies
/// links `leaf` 0.1: the declared key is not ambiguous, and a version
/// that contradicts the declaration is CONFIG_INVALID — before, it handed
/// fixtures the other `leaf` under the dylib's name for it.
#[test]
fn a_declared_dependency_resolves_past_a_transitive_version() {
    if !cargo_build_tests_enabled() {
        return;
    }

    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let manifest = |dev_dep: &str, fixtures: &str| {
        format!(
            r#"[package]
name = "consumer"
version = "0.0.0"
edition = "2021"

[dependencies]
leaf = {{ path = "leaf2" }}
mid = {{ path = "mid" }}

[package.metadata.lihaaf]
dylib_crate = "consumer"
extern_crates = ["consumer"]
dev_deps = ["{dev_dep}"]
fixture_dirs = ["{fixtures}"]
"#
        )
    };
    write(
        root,
        "src/lib.rs",
        "pub use leaf::Two;\npub use mid::One;\n",
    );
    write_two_leaf_versions(root);
    write(
        root,
        "mid/Cargo.toml",
        "[package]\nname = 'mid'\nversion = '0.1.0'\nedition = '2021'\n\n\
         [dependencies]\nleaf = { path = '../leaf1' }\n",
    );
    write(root, "mid/src/lib.rs", "pub use leaf::One;");
    write(
        root,
        "fixtures/compile_pass/uses_two.rs",
        "fn main() { let _: consumer::Two = leaf::Two; }",
    );
    write(
        root,
        "fixtures/compile_fail/mix.rs",
        "fn main() { let _: consumer::Two = leaf::One; }",
    );

    write(
        root,
        "Cargo.toml",
        &manifest("leaf", "fixtures/compile_pass"),
    );
    let output = run_lihaaf(root, &["--verbose", "-j", "1"], &[]);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{stderr}");
    assert!(stderr.contains("1 ok, 0 failed"), "{stderr}");
    let externs = externs(&stderr);
    assert_eq!(externs[1].0, "leaf");
    assert!(built_from(&externs[1].1, "leaf2"), "{externs:?}");

    write(
        root,
        "Cargo.toml",
        &manifest("leaf@0.1", "fixtures/compile_fail"),
    );
    let output = run_lihaaf(root, &["--bless"], &[]);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(64), "{stderr}");
    assert!(
        stderr.contains("`leaf` in [dependencies] of `consumer` is leaf@0.2.0"),
        "{stderr}"
    );
    assert!(!stderr.contains("BLESSED"), "{stderr}");
    assert!(!root.join("fixtures/compile_fail/mix.stderr").exists());
}

/// Two versions of a crate the dylib does not declare (each linked by one
/// of its dependencies): a bare entry is CONFIG_INVALID naming both
/// versions, and `name@version` picks one.
#[test]
fn two_versions_of_an_undeclared_crate_need_a_version_selector() {
    if !cargo_build_tests_enabled() {
        return;
    }

    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    write_two_versions_through_two_dependencies(root, "leaf", "fixtures/compile_pass");
    write(
        root,
        "fixtures/compile_pass/uses_two.rs",
        "fn main() { let _: consumer::Two = leaf::Two; }",
    );

    let output = run_lihaaf(root, &[], &[]);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(64), "{stderr}");
    assert!(stderr.contains("leaf@0.1.0"), "{stderr}");
    assert!(stderr.contains("leaf@0.2.0"), "{stderr}");
    assert!(
        stderr.contains("\"leaf@0.1\" or \"leaf@0.2\""),
        "the fix names selectors: {stderr}"
    );

    write_two_versions_through_two_dependencies(root, "leaf@0.2", "fixtures/compile_pass");
    let output = run_lihaaf(root, &[], &[]);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{stderr}");
    assert!(stderr.contains("1 ok, 0 failed"), "{stderr}");
}

/// A dylib `consumer` that links `leaf` 0.1 through `mid1` and `leaf` 0.2
/// through `mid2` (re-exporting `leaf::Two` as `consumer::Two`), with
/// `dev_deps = [dev_dep]`.
fn write_two_versions_through_two_dependencies(root: &Path, dev_dep: &str, fixtures: &str) {
    write(
        root,
        "Cargo.toml",
        &format!(
            r#"[package]
name = "consumer"
version = "0.0.0"
edition = "2021"

[dependencies]
mid1 = {{ path = "mid1" }}
mid2 = {{ path = "mid2" }}

[package.metadata.lihaaf]
dylib_crate = "consumer"
extern_crates = ["consumer"]
dev_deps = ["{dev_dep}"]
fixture_dirs = ["{fixtures}"]
"#
        ),
    );
    write(
        root,
        "src/lib.rs",
        "pub use mid1::One;\npub use mid2::{Shared, Two};\n",
    );
    write_two_leaf_versions(root);
    for (mid, leaf, item) in [("mid1", "leaf1", "One"), ("mid2", "leaf2", "{Shared, Two}")] {
        write(
            root,
            &format!("{mid}/Cargo.toml"),
            &format!(
                "[package]\nname = '{mid}'\nversion = '0.1.0'\nedition = '2021'\n\n\
                 [dependencies]\nleaf = {{ path = '../{leaf}' }}\n"
            ),
        );
        write(
            root,
            &format!("{mid}/src/lib.rs"),
            &format!("pub use leaf::{item};"),
        );
    }
}

/// A version selector that hands fixtures the other build of a crate
/// the dylib links: when the fixture mixes the two, the session stops
/// with CRATE_LOAD_FAILED, blesses nothing, and the advice names the
/// entry, the build it selected, and the version to select instead —
/// not a rebuild.
#[test]
fn a_selected_version_that_meets_the_dylibs_build_names_the_entry() {
    if !cargo_build_tests_enabled() {
        return;
    }

    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    write_two_versions_through_two_dependencies(root, "leaf@0.1", "fixtures/compile_fail");
    write(
        root,
        "fixtures/compile_fail/mix.rs",
        "fn main() { let _: consumer::Shared = leaf::Shared; }",
    );

    let output = run_lihaaf(root, &["--bless", "-j", "1"], &[]);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(68), "{stderr}");
    for expected in [
        "two different builds of crate `leaf`",
        "fixtures received `leaf` 0.1.0, the build the entry \"leaf@0.1\" selects",
        "for example \"leaf@0.2\".",
    ] {
        assert!(stderr.contains(expected), "{expected}: {stderr}");
    }
    assert!(!stderr.contains("--no-cache"), "{stderr}");
    assert!(!root.join("fixtures/compile_fail/mix.stderr").exists());

    // Following the advice literally: the fixture's error is now its own.
    write_two_versions_through_two_dependencies(root, "leaf@0.2", "fixtures/compile_fail");
    write(
        root,
        "fixtures/compile_fail/mix.rs",
        "fn main() { let _: consumer::Shared = leaf::Two; }",
    );
    let output = run_lihaaf(root, &["--bless", "-j", "1"], &[]);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{stderr}");
    let blessed = fs::read_to_string(root.join("fixtures/compile_fail/mix.stderr")).unwrap();
    assert!(blessed.contains("mismatched types"), "{blessed}");
    assert!(
        !blessed.contains("multiple different versions"),
        "{blessed}"
    );
}

/// A named suite inheriting an extern_crates entry it cannot build is
/// told to give itself a list the configuration accepts — one starting
/// with the dylib crate, never an empty one — and following that works.
#[test]
fn inherited_extern_crates_advice_validates_when_followed() {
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
extern_crates = ["consumer", "extra"]
features = ["with-extra"]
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
        stderr.contains("give the suite its own extern_crates (extern_crates = [\"consumer\"]"),
        "{stderr}"
    );
    assert!(!stderr.contains("extern_crates = []"), "{stderr}");

    let fixed = fs::read_to_string(root.join("Cargo.toml"))
        .unwrap()
        .replace(
            "fixture_dirs = [\"fixtures/lean\"]",
            "fixture_dirs = [\"fixtures/lean\"]\nextern_crates = [\"consumer\"]",
        );
    write(root, "Cargo.toml", &fixed);
    let output = run_lihaaf(root, &[], &[]);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{stderr}");
    assert!(stderr.contains("2 ok, 0 failed"), "{stderr}");
}

/// The advice to collect a dev-dependency with build_targets = ["tests"]
/// also says to move the dev_deps entries such a suite would reject —
/// dependencies of the dylib — to extern_crates; following both works.
#[test]
fn build_targets_advice_moves_dylib_dependencies_to_extern_crates() {
    if !cargo_build_tests_enabled() {
        return;
    }

    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let manifest = |lists: &str| {
        format!(
            r#"[package]
name = "consumer"
version = "0.0.0"
edition = "2021"

[dependencies]
leaf = {{ path = "leaf" }}

[dev-dependencies]
helper = {{ path = "helper" }}

[package.metadata.lihaaf]
dylib_crate = "consumer"
fixture_dirs = ["fixtures"]
{lists}
"#
        )
    };
    write(
        root,
        "Cargo.toml",
        &manifest("extern_crates = [\"consumer\"]\ndev_deps = [\"leaf\", \"helper\"]"),
    );
    write(root, "src/lib.rs", "pub use leaf::Marker;");
    write_marker_package(root, "leaf", "leaf");
    write_marker_package(root, "helper", "helper");
    write(
        root,
        "fixtures/uses.rs",
        "fn main() { let _ = (consumer::Marker, leaf::Marker, helper::Marker); }",
    );

    let output = run_lihaaf(root, &[], &[]);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(64), "{stderr}");
    assert!(
        stderr.contains(
            "set build_targets = [\"tests\"] on suite \"default\" so lihaaf builds the \
             [dev-dependencies] listed in dev_deps, and move `leaf` from dev_deps to extern_crates"
        ),
        "{stderr}"
    );

    write(
        root,
        "Cargo.toml",
        &manifest(
            "extern_crates = [\"consumer\", \"leaf\"]\ndev_deps = [\"helper\"]\n\
             build_targets = [\"tests\"]",
        ),
    );
    let output = run_lihaaf(root, &[], &[]);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{stderr}");
    assert!(stderr.contains("1 ok, 0 failed"), "{stderr}");
}

/// The configuration lives in a package other than the dylib, and the
/// entry names that package's optional dependency: the suite's features
/// apply to the dylib, so the advice is to collect the crate as a
/// dev-dependency — not to enable a feature the dylib does not have —
/// and following it works.
#[test]
fn a_configuration_package_dependency_gets_advice_that_builds() {
    if !cargo_build_tests_enabled() {
        return;
    }

    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    write(
        root,
        "Cargo.toml",
        "[workspace]\nmembers = [\"consumer\", \"tests-pkg\", \"extra\"]\nresolver = \"2\"\n",
    );
    write_marker_package(root, "consumer", "consumer");
    write_marker_package(root, "extra", "extra");
    let manifest = |dev_dependencies: &str, build_targets: &str| {
        format!(
            r#"[package]
name = "consumer-tests"
version = "0.0.0"
edition = "2021"

[features]
with-extra = ["dep:extra"]

[dependencies]
consumer = {{ path = "../consumer" }}
extra = {{ path = "../extra", optional = true }}
{dev_dependencies}
[package.metadata.lihaaf]
dylib_crate = "consumer"
extern_crates = ["consumer"]
dev_deps = ["extra"]
fixture_dirs = ["fixtures"]
{build_targets}
"#
        )
    };
    write(root, "tests-pkg/Cargo.toml", &manifest("", ""));
    write(root, "tests-pkg/src/lib.rs", "");
    write(
        root,
        "tests-pkg/fixtures/uses.rs",
        "fn main() { let _ = (consumer::Marker, extra::Marker); }",
    );

    let pkg = root.join("tests-pkg");
    let output = run_lihaaf(&pkg, &[], &[]);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(64), "{stderr}");
    assert!(!stderr.contains("with-extra"), "{stderr}");
    assert!(
        stderr.contains(
            "declare it in [dev-dependencies] of `consumer-tests`, list it in dev_deps, and set \
             build_targets = [\"tests\"] on suite \"default\""
        ),
        "{stderr}"
    );

    write(
        root,
        "tests-pkg/Cargo.toml",
        &manifest(
            "\n[dev-dependencies]\nextra = { path = \"../extra\" }\n",
            "build_targets = [\"tests\"]",
        ),
    );
    let output = run_lihaaf(&pkg, &[], &[]);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{stderr}");
    assert!(stderr.contains("1 ok, 0 failed"), "{stderr}");
}

/// A weak dependency feature (`extra?/std`) does not enable the optional
/// dependency, so the advice names only the feature that does — and
/// enabling it works.
#[test]
fn optional_dependency_advice_names_only_features_that_enable_it() {
    if !cargo_build_tests_enabled() {
        return;
    }

    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let manifest = |features: &str| {
        format!(
            r#"[package]
name = "consumer"
version = "0.0.0"
edition = "2021"

[features]
with-extra = ["dep:extra"]
extra-std = ["extra?/std"]

[dependencies]
extra = {{ path = "extra", optional = true }}

[package.metadata.lihaaf]
dylib_crate = "consumer"
extern_crates = ["consumer"]
dev_deps = ["extra"]
fixture_dirs = ["fixtures"]
features = [{features}]
"#
        )
    };
    write(root, "Cargo.toml", &manifest("\"extra-std\""));
    write(root, "src/lib.rs", "pub struct Marker;");
    write(
        root,
        "extra/Cargo.toml",
        "[package]\nname = 'extra'\nversion = '0.0.0'\nedition = '2021'\n\n[features]\nstd = []\n",
    );
    write(root, "extra/src/lib.rs", "pub struct Extra;");
    write(
        root,
        "fixtures/uses.rs",
        "fn main() { let _ = (consumer::Marker, extra::Extra); }",
    );

    let output = run_lihaaf(root, &[], &[]);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(64), "{stderr}");
    assert!(
        stderr.contains("`consumer` enables `extra` through feature `with-extra`."),
        "{stderr}"
    );

    write(root, "Cargo.toml", &manifest("\"with-extra\""));
    let output = run_lihaaf(root, &[], &[]);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{stderr}");
    assert!(stderr.contains("1 ok, 0 failed"), "{stderr}");
}

/// Each `features` entry is one Cargo feature, read the same way by the
/// dylib build and by the fixtures, in both build paths: a feature of the
/// dylib package (bare or qualified with its name) reaches the dylib and
/// every fixture's `cfg`, and a dependency's feature (`extra/std`) reaches
/// the dependency — the staged build used to qualify it a second time
/// (`consumer/extra/std`), which Cargo rejects. The fixture's
/// `compile_error!` branches prove which features it compiled with. An
/// entry that lists several features is refused before anything builds.
#[test]
fn suite_features_reach_the_dylib_and_its_fixtures_in_both_build_paths() {
    if !cargo_build_tests_enabled() {
        return;
    }

    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let manifest = |features: &str| {
        format!(
            r#"[package]
name = "consumer"
version = "0.0.0"
edition = "2021"

[features]
a = []
b = []

[dependencies]
extra = {{ path = "extra", optional = true }}

[dev-dependencies]
fixture-helper = {{ path = "helper" }}

[package.metadata.lihaaf]
dylib_crate = "consumer"
extern_crates = ["consumer"]
fixture_dirs = ["ordinary"]
features = [{features}]

[[package.metadata.lihaaf.suite]]
name = "staged"
build_targets = ["tests"]
dev_deps = ["fixture-helper"]
fixture_dirs = ["staged"]
features = [{features}]
"#
        )
    };
    write(
        root,
        "Cargo.toml",
        &manifest(r#""a", "consumer/b", "extra/std""#),
    );
    write(
        root,
        "src/lib.rs",
        "#[cfg(feature = \"a\")]\npub const A: u8 = 1;\n\
         #[cfg(feature = \"b\")]\npub const B: u8 = 2;\n\
         #[cfg(feature = \"extra\")]\npub use extra::STD;\n",
    );
    write(
        root,
        "extra/Cargo.toml",
        "[package]\nname = 'extra'\nversion = '0.0.0'\nedition = '2021'\n\n[features]\nstd = []\n",
    );
    write(
        root,
        "extra/src/lib.rs",
        "#[cfg(feature = \"std\")]\npub const STD: bool = true;\n",
    );
    write_marker_package(root, "helper", "fixture-helper");
    let fixture = "#[cfg(not(feature = \"a\"))]\n\
                   compile_error!(\"the fixture was compiled without feature `a`\");\n\
                   #[cfg(not(feature = \"b\"))]\n\
                   compile_error!(\"the fixture was compiled without feature `b`\");\n\
                   fn main() { let _ = (consumer::A, consumer::B, consumer::STD); }\n";
    write(root, "ordinary/features.rs", fixture);
    write(root, "staged/features.rs", fixture);

    let output = run_lihaaf(root, &[], &[]);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{stderr}");
    assert!(stderr.contains("2 ok, 0 failed"), "{stderr}");

    // Cargo would enable both, while fixtures would see one `cfg` naming
    // neither.
    write(root, "Cargo.toml", &manifest(r#""a,b""#));
    let output = run_lihaaf(root, &[], &[]);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(64), "{stderr}");
    assert!(
        stderr.contains("default.features entry \"a,b\" lists several features")
            && stderr
                .contains("Fix: list each feature as its own entry: features = [\"a\", \"b\"]."),
        "{stderr}"
    );
    assert!(!stderr.contains("built consumer dylib"), "{stderr}");
}

/// A consumer whose dylib exports `PROBE` only when built with
/// `--cfg lihaaf_probe`, and whose proc macro reports whether it saw the
/// cfg: two suites, so a once-per-session message is visible as such.
/// Documented, so flags that reject undocumented code can apply.
fn write_rustflags_probe(root: &Path) {
    write(
        root,
        "Cargo.toml",
        r#"[package]
name = "consumer"
version = "0.0.0"
edition = "2021"

[dependencies]
consumer-macros = { path = "macros" }

[lints.rust]
unexpected_cfgs = { level = "allow" }

[package.metadata.lihaaf]
dylib_crate = "consumer"
extern_crates = ["consumer"]
fixture_dirs = ["fixtures/compile_pass"]

[[package.metadata.lihaaf.suite]]
name = "second"
fixture_dirs = ["fixtures/second"]
"#,
    );
    write(
        root,
        "src/lib.rs",
        "//! Consumer.\npub use consumer_macros::flavor;\n#[cfg(lihaaf_probe)]\n/// Probe.\n\
         pub const PROBE: bool = true;\n",
    );
    write(
        root,
        "macros/Cargo.toml",
        "[package]\nname = 'consumer-macros'\nversion = '0.0.0'\nedition = '2021'\n\n\
         [lib]\nproc-macro = true\n\n[lints.rust]\nunexpected_cfgs = { level = 'allow' }\n",
    );
    write(
        root,
        "macros/src/lib.rs",
        "use proc_macro::TokenStream;\n\
         #[proc_macro]\n\
         pub fn flavor(_input: TokenStream) -> TokenStream {\n\
             if cfg!(lihaaf_probe) { \"true\" } else { \"false\" }.parse().unwrap()\n\
         }\n",
    );
    write(
        root,
        "fixtures/compile_pass/probe.rs",
        "fn main() { let _: bool = consumer::PROBE; }",
    );
    write(
        root,
        "fixtures/second/probe.rs",
        "fn main() { let _: bool = consumer::PROBE; }",
    );
}

/// RUSTFLAGS reaches the crates the dylib links but, under lihaaf's
/// explicit `--target`, not proc macros: the session says so once.
#[test]
fn rustflags_reach_the_dylib_and_the_session_warns_once() {
    if !cargo_build_tests_enabled() {
        return;
    }

    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    write_rustflags_probe(root);
    let flags = std::ffi::OsString::from("--cfg lihaaf_probe");
    let output = run_lihaaf(root, &[], &[("RUSTFLAGS", flags.as_os_str())]);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{stderr}");
    assert!(stderr.contains("2 ok, 0 failed"), "{stderr}");
    assert_eq!(
        stderr
            .matches(
                "lihaaf: warning: RUSTFLAGS is set; lihaaf builds each suite with an \
                      explicit `--target`"
            )
            .count(),
        1,
        "{stderr}"
    );
}

/// Every form a configured `--cfg lihaaf_probe` can take: an array or a
/// space-separated string, in `build.rustflags`, `target.<host>.rustflags`,
/// or a matching `target.<cfg>.rustflags` — plus flags that reject
/// undocumented code (`-D missing-docs`).
fn rustflags_configs() -> Vec<String> {
    let mut configs = Vec::new();
    for table in [
        "build".to_string(),
        format!("target.{}", host_triple()),
        "target.'cfg(all())'".to_string(),
    ] {
        configs.push(format!(
            "[{table}]\nrustflags = [\"--cfg\", \"lihaaf_probe\"]\n"
        ));
        configs.push(format!("[{table}]\nrustflags = \"--cfg lihaaf_probe\"\n"));
    }
    configs.push(
        "[build]\nrustflags = [\"--cfg\", \"lihaaf_probe\", \"-D\", \"missing-docs\"]\n"
            .to_string(),
    );
    configs
}

/// [`write_rustflags_probe`] with the second suite on the staged path: a
/// documented dev-dependency the fixture imports, collected with
/// `build_targets = ["tests"]`.
fn write_staged_rustflags_probe(root: &Path) {
    write_rustflags_probe(root);
    let manifest = fs::read_to_string(root.join("Cargo.toml")).unwrap();
    let manifest = manifest
        .replace(
            "[lints.rust]",
            "[dev-dependencies]\nhelper = { path = \"helper\" }\n\n[lints.rust]",
        )
        .replace(
            "name = \"second\"\n",
            "name = \"second\"\nbuild_targets = [\"tests\"]\ndev_deps = [\"helper\"]\n",
        );
    write(root, "Cargo.toml", &manifest);
    write(
        root,
        "helper/Cargo.toml",
        "[package]\nname = 'helper'\nversion = '0.0.0'\nedition = '2021'\n",
    );
    write(
        root,
        "helper/src/lib.rs",
        "//! Helper.\n/// Marker.\npub struct Marker;\n",
    );
    write(
        root,
        "fixtures/second/probe.rs",
        "fn main() { let _: (bool, helper::Marker) = (consumer::PROBE, helper::Marker); }",
    );
}

/// Rustflags configured in `.cargo/config.toml` reach the dylib build
/// together with lihaaf's `-C prefer-dynamic` — every table and form, in
/// the default and the staged build path. lihaaf used to set `RUSTFLAGS`
/// for its builds, which made Cargo ignore every configured flag, and then
/// passed `--config <key>=[...]`, which Cargo cannot join with a string
/// value and which a `-D missing-docs` probe library failed.
#[test]
fn configured_rustflags_reach_the_dylib_in_both_build_paths() {
    if !cargo_build_tests_enabled() {
        return;
    }

    for config in rustflags_configs() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        write_staged_rustflags_probe(root);
        write(root, ".cargo/config.toml", &config);

        let output = run_lihaaf(root, &["-j", "1"], &[]);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(output.status.success(), "{config}\n{stderr}");
        assert!(stderr.contains("2 ok, 0 failed"), "{config}\n{stderr}");
        assert!(
            !stderr.contains("RUSTFLAGS"),
            "no flag variable is set, so nothing to warn about: {stderr}"
        );
    }
}

/// Flags from either variable reach both build paths too, over a
/// configuration Cargo then ignores.
#[test]
fn rustflags_variables_reach_the_dylib_in_both_build_paths() {
    if !cargo_build_tests_enabled() {
        return;
    }

    for (variable, value) in [
        ("RUSTFLAGS", "--cfg lihaaf_probe"),
        ("CARGO_ENCODED_RUSTFLAGS", "--cfg\u{1f}lihaaf_probe"),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        write_staged_rustflags_probe(root);
        write(
            root,
            ".cargo/config.toml",
            "[build]\nrustflags = \"--cfg ignored_while_a_variable_is_set\"\n",
        );
        let value = std::ffi::OsString::from(value);
        let output = run_lihaaf(root, &["-j", "1"], &[(variable, value.as_os_str())]);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(output.status.success(), "{variable}\n{stderr}");
        assert!(stderr.contains("2 ok, 0 failed"), "{variable}\n{stderr}");
        assert_eq!(
            stderr
                .matches(&format!("lihaaf: warning: {variable} is set;"))
                .count(),
            1,
            "{stderr}"
        );
    }
}

/// With a flag variable set, Cargo reads it and ignores configured
/// rustflags — for lihaaf's builds exactly as for the adopter's own.
#[test]
fn a_rustflags_variable_hides_configured_rustflags_as_in_cargo() {
    if !cargo_build_tests_enabled() {
        return;
    }

    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    write_rustflags_probe(root);
    write(
        root,
        ".cargo/config.toml",
        "[build]\nrustflags = [\"--cfg\", \"lihaaf_probe\"]\n",
    );
    let flags = std::ffi::OsString::from("--cfg unrelated");
    let output = run_lihaaf(root, &["-j", "1"], &[("RUSTFLAGS", flags.as_os_str())]);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!output.status.success(), "{stderr}");
    assert!(stderr.contains("EXPECTED_PASS_BUT_FAILED"), "{stderr}");
    assert!(
        stderr.contains("Cargo also ignores `build.rustflags`"),
        "the warning names what the variable hides: {stderr}"
    );
}

/// A `-sys`-style dependency whose build script compiles a native shared
/// library with the system C compiler and links it the way such crates
/// do (`cargo:rustc-link-search=native=` + `cargo:rustc-link-lib=dylib=`).
/// Compile-pass fixtures that use it — through the dylib, or directly as
/// an `extern_crates` entry — link against that library, so their rustc
/// needs the search path. Cargo passes it to every crate that links the
/// dependency; lihaaf did not, and the fixtures failed to link.
#[cfg(target_os = "linux")]
#[test]
fn build_script_native_libraries_link_into_fixtures() {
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
probe-sys = { path = "probe-sys" }

[package.metadata.lihaaf]
dylib_crate = "consumer"
extern_crates = ["consumer", "probe-sys"]
fixture_dirs = ["fixtures/compile_pass"]
"#,
    );
    write(
        root,
        "src/lib.rs",
        "pub fn answer() -> i32 { probe_sys::answer() }",
    );
    write(
        root,
        "probe-sys/Cargo.toml",
        "[package]\nname = 'probe-sys'\nversion = '0.0.0'\nedition = '2021'\n\
         links = 'nativeprobe'\n",
    );
    write(
        root,
        "probe-sys/build.rs",
        r#"use std::path::PathBuf;
use std::process::Command;

fn main() {
    let out = PathBuf::from(std::env::var_os("OUT_DIR").unwrap());
    let source = out.join("nativeprobe.c");
    std::fs::write(&source, "int nativeprobe_answer(void) { return 42; }\n").unwrap();
    let status = Command::new("cc")
        .args(["-shared", "-fPIC", "-o"])
        .arg(out.join("libnativeprobe.so"))
        .arg(&source)
        .status()
        .expect("a C compiler (`cc`) is required to build the native probe library");
    assert!(status.success());
    println!("cargo:rustc-link-search=native={}", out.display());
    println!("cargo:rustc-link-lib=dylib=nativeprobe");
    // Search paths a fixture must not receive as crate search paths: a
    // Rust-only kind, and `all=`, which fixtures get as native-only.
    println!("cargo:rustc-link-search=dependency={}", out.join("stale").display());
    println!("cargo:rustc-link-search=all={}", out.join("all").display());
}
"#,
    );
    write(
        root,
        "probe-sys/src/lib.rs",
        "unsafe extern \"C\" {\n    fn nativeprobe_answer() -> i32;\n}\n\
         pub fn answer() -> i32 {\n    unsafe { nativeprobe_answer() }\n}\n",
    );
    write(
        root,
        "fixtures/compile_pass/through_the_dylib.rs",
        "fn main() { let _: i32 = consumer::answer(); }",
    );
    write(
        root,
        "fixtures/compile_pass/through_the_sys_crate.rs",
        "fn main() { let _: i32 = probe_sys::answer(); }",
    );

    let output = run_lihaaf(root, &["-j", "1", "--verbose"], &[]);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{stderr}");
    assert!(stderr.contains("2 ok, 0 failed"), "{stderr}");
    // Every fixture gets exactly one crate search path, lihaaf's; the
    // build script's paths arrive native-only, and its Rust-only path is
    // named in a warning instead.
    for words in invocations(&stderr) {
        let searches: Vec<&String> = words.iter().filter(|w| w.starts_with("-L")).collect();
        assert_eq!(
            searches
                .iter()
                .filter(|w| w.starts_with("-Ldependency="))
                .count(),
            1,
            "{words:?}"
        );
        assert!(
            searches.iter().all(|w| w.starts_with("-Ldependency=")
                || w.starts_with("-Lnative=")
                || w.starts_with("-Lframework=")),
            "{words:?}"
        );
        assert!(
            searches
                .iter()
                .any(|w| w.starts_with("-Lnative=") && w.ends_with("/all")),
            "{words:?}"
        );
        assert!(!words.iter().any(|w| w.contains("/stale")), "{words:?}");
    }
    assert!(
        stderr.contains("search path `dependency=") && stderr.contains("a Rust crate search path"),
        "{stderr}"
    );
}

/// A staged suite's `$WORKSPACE` is the root of the workspace Cargo puts
/// the package in. Here the package is excluded from the workspace above
/// it, so Cargo treats it as its own workspace; lihaaf used to take the
/// first ancestor manifest with a `[workspace]` table instead, and
/// snapshots recorded the excluded package's paths under the outer
/// directory (`$WORKSPACE/consumer/src/lib.rs`).
#[test]
fn a_staged_suite_normalizes_against_the_workspace_cargo_reports() {
    if !cargo_build_tests_enabled() {
        return;
    }

    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    write(
        root,
        "Cargo.toml",
        "[workspace]\nmembers = []\nexclude = [\"consumer\"]\n",
    );
    write(
        root,
        "consumer/Cargo.toml",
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
fixture_dirs = ["fixtures/compile_fail"]
"#,
    );
    write(root, "consumer/src/lib.rs", "pub fn takes_u8(_: u8) {}\n");
    write_marker_package(root, "consumer/helper", "helper");
    write(
        root,
        "consumer/fixtures/compile_fail/mismatch.rs",
        "fn main() {\n    let _ = helper::Marker;\n    consumer::takes_u8(\"x\");\n}\n",
    );

    let output = run_lihaaf(
        root,
        &["--manifest-path", "consumer/Cargo.toml", "--bless"],
        &[],
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{stderr}");
    let snapshot =
        fs::read_to_string(root.join("consumer/fixtures/compile_fail/mismatch.stderr")).unwrap();
    assert!(
        snapshot.contains("$WORKSPACE/src/lib.rs"),
        "the excluded package is its own workspace root: {snapshot}"
    );
    assert!(!snapshot.contains("$WORKSPACE/consumer/"), "{snapshot}");
}

/// A staged build that fails to compile — here on source that mentions
/// "offline" — is not a dependency download failure, so its error carries
/// no offline-cache note. The note used to match the word anywhere.
#[test]
fn a_staged_compile_error_mentioning_offline_gets_no_offline_note() {
    if !cargo_build_tests_enabled() {
        return;
    }

    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    write(
        root,
        "Cargo.toml",
        "[package]\nname = \"consumer\"\nversion = \"0.0.0\"\nedition = \"2021\"\n\n\
         [dev-dependencies]\nhelper = { path = \"helper\" }\n\n\
         [package.metadata.lihaaf]\ndylib_crate = \"consumer\"\n\
         extern_crates = [\"consumer\"]\ndev_deps = [\"helper\"]\n\
         build_targets = [\"tests\"]\nfixture_dirs = [\"fixtures/compile_pass\"]\n",
    );
    write(root, "src/lib.rs", "pub fn mode() -> u8 { offline_mode }\n");
    write_marker_package(root, "helper", "helper");
    write(
        root,
        "fixtures/compile_pass/uses.rs",
        "fn main() { let _ = helper::Marker; }",
    );

    let output = run_lihaaf(root, &[], &[]);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(65), "{stderr}");
    assert!(stderr.contains("offline_mode"), "{stderr}");
    assert!(
        !stderr.contains("staged suite workspace note"),
        "a compile error is not an offline failure: {stderr}"
    );
}

/// The crates lihaaf writes itself — the staged suite's dev-dependency
/// collector and the flag probe every session builds — compile under the
/// lints an adopter denies for its own crates. The collector names its
/// dependencies and never uses them, which `-D unused-crate-dependencies`
/// rejects on toolchains that report the lint there (Rust 1.95, for one)
/// unless the collector allows it; `-D missing-docs` needs crate docs.
#[test]
fn crates_lihaaf_writes_compile_under_denied_lints() {
    if !cargo_build_tests_enabled() {
        return;
    }

    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    write(
        root,
        "Cargo.toml",
        "[package]\nname = \"consumer\"\nversion = \"0.0.0\"\nedition = \"2021\"\n\n\
         [dev-dependencies]\nhelper = { path = \"helper\" }\n\n\
         [package.metadata.lihaaf]\ndylib_crate = \"consumer\"\n\
         extern_crates = [\"consumer\"]\ndev_deps = [\"helper\"]\n\
         build_targets = [\"tests\"]\nfixture_dirs = [\"fixtures/compile_pass\"]\n",
    );
    write(
        root,
        "src/lib.rs",
        "//! Consumer.\n/// Marker.\npub struct Marker;\n",
    );
    write(
        root,
        "helper/Cargo.toml",
        "[package]\nname = \"helper\"\nversion = \"0.0.0\"\nedition = \"2021\"\n",
    );
    write(
        root,
        "helper/src/lib.rs",
        "//! Helper.\n/// Marker.\npub struct Marker;\n",
    );
    write(
        root,
        "fixtures/compile_pass/uses.rs",
        "fn main() { let _ = (consumer::Marker, helper::Marker); }",
    );
    write(
        root,
        ".cargo/config.toml",
        "[build]\nrustflags = [\"-D\", \"unused-crate-dependencies\", \"-D\", \"warnings\", \
         \"-D\", \"missing-docs\", \"-D\", \"unsafe-code\"]\n",
    );

    let output = run_lihaaf(root, &[], &[]);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{stderr}");
    assert!(stderr.contains("1 OK"), "{stderr}");
}

/// An optional dependency declared for another platform, with the feature
/// that enables it on: the features are not what keeps it out of the build,
/// so the advice names the platform rather than the feature. Following the
/// advice (removing the entry) validates.
#[test]
fn an_enabled_optional_dependency_for_another_platform_gets_platform_advice() {
    if !cargo_build_tests_enabled() {
        return;
    }

    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let manifest = |dev_deps: &str| {
        format!(
            r#"[package]
name = "consumer"
version = "0.0.0"
edition = "2021"

[features]
with-extra = ["dep:extra"]

[target.'cfg(any())'.dependencies]
extra = {{ path = "extra", optional = true }}

[package.metadata.lihaaf]
dylib_crate = "consumer"
extern_crates = ["consumer"]
dev_deps = [{dev_deps}]
features = ["with-extra"]
fixture_dirs = ["fixtures"]
"#
        )
    };
    write(root, "Cargo.toml", &manifest("\"extra\""));
    write(root, "src/lib.rs", "pub struct Marker;");
    write(
        root,
        "extra/Cargo.toml",
        "[package]\nname = 'extra'\nversion = '0.0.0'\nedition = '2021'\n",
    );
    write(root, "extra/src/lib.rs", "pub struct Extra;");
    write(
        root,
        "fixtures/plain.rs",
        "fn main() { let _ = consumer::Marker; }",
    );

    let output = run_lihaaf(root, &[], &[]);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(64), "{stderr}");
    assert!(
        stderr.contains("Cargo did not build it for this host")
            && stderr.contains("Fix: remove the entry, or run the suite on a host"),
        "{stderr}"
    );
    assert!(
        !stderr.contains("add the feature that enables"),
        "the feature is already on: {stderr}"
    );

    write(root, "Cargo.toml", &manifest(""));
    let output = run_lihaaf(root, &[], &[]);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{stderr}");
    assert!(stderr.contains("1 ok, 0 failed"), "{stderr}");
}

/// A staged suite whose only `dev_deps` entry is a dependency of the
/// dylib: the advice moves it to `extern_crates` and, since that empties
/// `dev_deps`, also drops `build_targets`. Following both validates.
#[test]
fn moving_a_staged_suites_only_dev_dep_also_drops_build_targets() {
    if !cargo_build_tests_enabled() {
        return;
    }

    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let manifest = |lists: &str| {
        format!(
            "[package]\nname = \"consumer\"\nversion = \"0.0.0\"\nedition = \"2021\"\n\n\
             [dependencies]\nleaf = {{ path = \"leaf\" }}\n\n\
             [package.metadata.lihaaf]\ndylib_crate = \"consumer\"\n{lists}\n\
             fixture_dirs = [\"fixtures\"]\n"
        )
    };
    write(
        root,
        "Cargo.toml",
        &manifest(
            "extern_crates = [\"consumer\"]\ndev_deps = [\"leaf\"]\nbuild_targets = [\"tests\"]",
        ),
    );
    write(root, "src/lib.rs", "pub use leaf::L;");
    write(
        root,
        "leaf/Cargo.toml",
        "[package]\nname = 'leaf'\nversion = '0.1.0'\nedition = '2021'\n",
    );
    write(root, "leaf/src/lib.rs", "pub struct L;");
    write(
        root,
        "fixtures/uses.rs",
        "fn main() { let _: consumer::L = leaf::L; }",
    );

    let output = run_lihaaf(root, &[], &[]);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(64), "{stderr}");
    assert!(
        stderr.contains("move it from dev_deps to extern_crates")
            && stderr.contains("also drop build_targets from the suite"),
        "{stderr}"
    );

    write(
        root,
        "Cargo.toml",
        &manifest("extern_crates = [\"consumer\", \"leaf\"]"),
    );
    let output = run_lihaaf(root, &[], &[]);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{stderr}");
    assert!(stderr.contains("1 ok, 0 failed"), "{stderr}");
}

/// lihaaf builds under the target directory Cargo uses for the package:
/// here a workspace member with `build.target-dir` set in
/// `.cargo/config.toml` and no `CARGO_TARGET_DIR`. It used to build under
/// `<member>/target`, beside the directory Cargo uses.
#[test]
fn builds_land_in_the_target_directory_cargo_reports() {
    if !cargo_build_tests_enabled() {
        return;
    }

    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    write(
        root,
        "Cargo.toml",
        "[workspace]\nmembers = [\"consumer\"]\n",
    );
    write(
        root,
        "consumer/Cargo.toml",
        "[package]\nname = \"consumer\"\nversion = \"0.0.0\"\nedition = \"2021\"\n\n\
         [package.metadata.lihaaf]\ndylib_crate = \"consumer\"\n\
         extern_crates = [\"consumer\"]\nfixture_dirs = [\"fixtures\"]\n",
    );
    write(root, "consumer/src/lib.rs", "pub struct Marker;");
    write(
        root,
        "consumer/fixtures/uses.rs",
        "fn main() { let _ = consumer::Marker; }",
    );
    write(
        root,
        ".cargo/config.toml",
        "[build]\ntarget-dir = \"configured-target\"\n",
    );

    let output = Command::new(env!("CARGO_BIN_EXE_cargo-lihaaf"))
        .current_dir(root)
        .env_remove("CARGO_TARGET_DIR")
        .env_remove("CARGO_BUILD_TARGET_DIR")
        .env("CARGO_NET_OFFLINE", "true")
        .env_remove("RUSTFLAGS")
        .env_remove("CARGO_ENCODED_RUSTFLAGS")
        .args(["lihaaf", "--manifest-path", "consumer/Cargo.toml"])
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{stderr}");
    assert!(
        root.join("configured-target/lihaaf-build").is_dir(),
        "{stderr}"
    );
    assert!(
        root.join("configured-target/lihaaf/manifest.json")
            .is_file()
    );
    assert!(!root.join("consumer/target").exists(), "{stderr}");
}

/// A `cargo metadata` failure stops the session before any build, with
/// exit 65 and Cargo's own message: here a workspace lists a member that
/// does not exist, which lihaaf's configuration load (it reads only the
/// package's manifest) cannot notice.
#[test]
fn a_cargo_metadata_failure_stops_the_session_before_any_build() {
    if !cargo_build_tests_enabled() {
        return;
    }

    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    write(
        root,
        "Cargo.toml",
        "[package]\nname = \"consumer\"\nversion = \"0.0.0\"\nedition = \"2021\"\n\n\
         [package.metadata.lihaaf]\ndylib_crate = \"consumer\"\n\
         extern_crates = [\"consumer\"]\nfixture_dirs = [\"fixtures\"]\n\n\
         [workspace]\nmembers = [\"absent\"]\n",
    );
    write(root, "src/lib.rs", "pub struct Marker;");
    write(
        root,
        "fixtures/uses.rs",
        "fn main() { let _ = consumer::Marker; }",
    );

    let output = Command::new(env!("CARGO_BIN_EXE_cargo-lihaaf"))
        .current_dir(root)
        .env("CARGO_TARGET_DIR", root.join("target"))
        .env("CARGO_NET_OFFLINE", "true")
        .args(["lihaaf", "--manifest-path", "Cargo.toml"])
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(65), "{stderr}");
    assert!(stderr.contains("`cargo metadata` failed"), "{stderr}");
    assert!(stderr.contains("absent"), "{stderr}");
    assert!(!root.join("target/lihaaf-build").exists(), "{stderr}");
}

/// Write an executable `sh` script at `root/name` that appends its
/// arguments to `log` and then runs `program` with them.
#[cfg(unix)]
/// The wrapper logs to `$LIHAAF_TEST_<tag>_LOG` and runs
/// `$LIHAAF_TEST_<tag>_PROGRAM`, which the caller sets in lihaaf's
/// environment: no path is written into the script.
fn write_logging_wrapper(root: &Path, name: &str, tag: &str) -> PathBuf {
    use std::os::unix::fs::PermissionsExt;

    let path = root.join(name);
    write(
        root,
        name,
        &format!(
            "#!/bin/sh\nprintf '%s\\n' \"$*\" >> \"$LIHAAF_TEST_{tag}_LOG\"\n\
             exec \"$LIHAAF_TEST_{tag}_PROGRAM\" \"$@\"\n",
        ),
    );
    fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
    path
}

/// `RUSTC` and `CARGO` name the compiler and the Cargo of the whole
/// session: toolchain capture and every fixture run the `RUSTC` compiler,
/// and Cargo — the `CARGO` program — builds the dylib with it. Before,
/// fixtures and toolchain capture ran `rustc` from `PATH` and the build ran
/// `cargo` from `PATH`, whatever the variables said.
#[cfg(unix)]
#[test]
fn rustc_and_cargo_variables_name_the_programs_of_the_whole_session() {
    if !cargo_build_tests_enabled() {
        return;
    }

    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    write(
        root,
        "Cargo.toml",
        "[package]\nname = \"consumer\"\nversion = \"0.0.0\"\nedition = \"2021\"\n\n\
         [package.metadata.lihaaf]\ndylib_crate = \"consumer\"\n\
         extern_crates = [\"consumer\"]\nfixture_dirs = [\"fixtures/compile_pass\"]\n",
    );
    write(root, "src/lib.rs", "pub struct Marker;");
    write(
        root,
        "fixtures/compile_pass/uses_marker.rs",
        "fn main() { let _ = consumer::Marker; }",
    );

    let sysroot = Command::new("rustc")
        .args(["--print", "sysroot"])
        .output()
        .unwrap();
    assert!(sysroot.status.success());
    let real_rustc =
        PathBuf::from(String::from_utf8(sysroot.stdout).unwrap().trim()).join("bin/rustc");
    let real_cargo =
        std::env::var_os("CARGO").map_or_else(|| PathBuf::from("cargo"), PathBuf::from);
    let rustc_log = root.join("rustc.log");
    let cargo_log = root.join("cargo.log");
    let rustc = write_logging_wrapper(root, "bin/logging-rustc", "RUSTC");
    let cargo = write_logging_wrapper(root, "bin/logging-cargo", "CARGO");

    let output = run_lihaaf(
        root,
        &["-j", "1"],
        &[
            ("RUSTC", rustc.as_os_str()),
            ("CARGO", cargo.as_os_str()),
            ("LIHAAF_TEST_RUSTC_LOG", rustc_log.as_os_str()),
            ("LIHAAF_TEST_RUSTC_PROGRAM", real_rustc.as_os_str()),
            ("LIHAAF_TEST_CARGO_LOG", cargo_log.as_os_str()),
            ("LIHAAF_TEST_CARGO_PROGRAM", real_cargo.as_os_str()),
        ],
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{stderr}");
    assert!(stderr.contains("1 ok, 0 failed"), "{stderr}");

    let rustc_calls = fs::read_to_string(&rustc_log).unwrap();
    assert!(
        rustc_calls.lines().any(|l| l == "--version --verbose"),
        "toolchain capture: {rustc_calls}"
    );
    assert!(
        rustc_calls
            .lines()
            .any(|l| l.contains("--crate-name consumer") && l.contains("--crate-type dylib")),
        "Cargo's dylib build: {rustc_calls}"
    );
    assert!(
        rustc_calls
            .lines()
            .any(|l| l.contains("fixtures/compile_pass/uses_marker.rs")),
        "the fixture: {rustc_calls}"
    );
    let cargo_calls = fs::read_to_string(&cargo_log).unwrap();
    assert!(
        cargo_calls
            .lines()
            .any(|l| l.starts_with("rustc -p consumer --lib")),
        "the suite build: {cargo_calls}"
    );
}

/// A `build.rustc` in `.cargo/config.toml` names a compiler that cannot
/// build anything. lihaaf's builds pass its own compiler as `RUSTC`, so the
/// session still runs: the flag probe, which first runs as a plain `cargo`
/// command would, is built once more with lihaaf's compiler, and a warning
/// says the two compilers were not compared. A probe that failed used to
/// stop the session.
#[cfg(unix)]
#[test]
fn a_configured_build_rustc_that_cannot_build_skips_the_comparison() {
    use std::os::unix::fs::PermissionsExt;

    if !cargo_build_tests_enabled() {
        return;
    }

    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    write(
        root,
        "Cargo.toml",
        "[package]\nname = \"consumer\"\nversion = \"0.0.0\"\nedition = \"2021\"\n\n\
         [package.metadata.lihaaf]\ndylib_crate = \"consumer\"\n\
         extern_crates = [\"consumer\"]\nfixture_dirs = [\"fixtures/compile_pass\"]\n",
    );
    write(root, "src/lib.rs", "pub struct Marker;");
    write(
        root,
        "fixtures/compile_pass/uses_marker.rs",
        "fn main() { let _ = consumer::Marker; }",
    );
    let broken = root.join("bin/broken-rustc");
    write(
        root,
        "bin/broken-rustc",
        "#!/bin/sh\necho 'broken-rustc: not a compiler' >&2\nexit 1\n",
    );
    fs::set_permissions(&broken, fs::Permissions::from_mode(0o755)).unwrap();
    write(
        root,
        ".cargo/config.toml",
        &format!("[build]\nrustc = \"{}\"\n", broken.display()),
    );

    let output = run_lihaaf(root, &[], &[]);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{stderr}");
    assert!(stderr.contains("1 ok, 0 failed"), "{stderr}");
    assert!(
        stderr.contains(
            "lihaaf: warning: The compiler Cargo resolves here on its own could not build \
             lihaaf's probe"
        ) && stderr.contains("did not compare the two")
            && stderr.contains("broken-rustc: not a compiler"),
        "{stderr}"
    );
}

/// A `build.rustc` in `.cargo/config.toml` names a compiler that differs
/// from lihaaf's (here: the same rustc reporting another commit hash).
/// lihaaf keeps one compiler for the dylib and the fixtures — its own,
/// passed to its builds as `RUSTC` — and warns that plain `cargo` commands
/// there use the other, naming both and saying to set `RUSTC`.
#[cfg(unix)]
#[test]
fn a_configured_build_rustc_that_differs_is_named_in_a_warning() {
    use std::os::unix::fs::PermissionsExt;

    if !cargo_build_tests_enabled() {
        return;
    }

    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    write(
        root,
        "Cargo.toml",
        "[package]\nname = \"consumer\"\nversion = \"0.0.0\"\nedition = \"2021\"\n\n\
         [package.metadata.lihaaf]\ndylib_crate = \"consumer\"\n\
         extern_crates = [\"consumer\"]\nfixture_dirs = [\"fixtures/compile_pass\"]\n",
    );
    write(root, "src/lib.rs", "pub struct Marker;");
    write(
        root,
        "fixtures/compile_pass/uses_marker.rs",
        "fn main() { let _ = consumer::Marker; }",
    );
    let real = real_rustc();
    let log = root.join("configured-rustc.log");
    let configured = root.join("bin/configured-rustc");
    write(
        root,
        "bin/configured-rustc",
        "#!/bin/sh\nprintf '%s\\n' \"$*\" >> \"$LIHAAF_TEST_LOG\"\n\
             if [ \"$1\" = \"-vV\" ] || [ \"$1 $2\" = \"--version --verbose\" ]; then\n\
               \"$LIHAAF_TEST_REAL_RUSTC\" -vV | sed 's/^commit-hash: .*/commit-hash: \
             0000000000000000000000000000000000000000/'\n  exit 0\nfi\n\
             exec \"$LIHAAF_TEST_REAL_RUSTC\" \"$@\"\n",
    );
    fs::set_permissions(&configured, fs::Permissions::from_mode(0o755)).unwrap();
    write(
        root,
        ".cargo/config.toml",
        &format!("[build]\nrustc = \"{}\"\n", configured.display()),
    );

    let output = run_lihaaf(
        root,
        &["-j", "1"],
        &[
            ("LIHAAF_TEST_LOG", log.as_os_str()),
            ("LIHAAF_TEST_REAL_RUSTC", real.as_os_str()),
        ],
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{stderr}");
    assert!(stderr.contains("1 ok, 0 failed"), "{stderr}");
    assert!(
        stderr.contains(&format!(
            "lihaaf: warning: Cargo resolves its compiler here to `{}`",
            configured.display()
        )) && stderr.contains("Set RUSTC"),
        "{stderr}"
    );
    // The configured compiler served only the probe that found it; the
    // dylib was built with lihaaf's compiler.
    let calls = fs::read_to_string(&log).unwrap();
    assert!(calls.contains("lihaaf_cargo_probe"), "{calls}");
    assert!(!calls.contains("--crate-name consumer"), "{calls}");
}

/// With CARGO_ENCODED_RUSTFLAGS set, Cargo ignores RUSTFLAGS, so lihaaf's
/// `-C prefer-dynamic` must join the encoded flags — without it the dylib
/// links the standard library statically and no fixture can use it.
#[test]
fn encoded_rustflags_keep_prefer_dynamic() {
    if !cargo_build_tests_enabled() {
        return;
    }

    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    write_rustflags_probe(root);
    let flags = std::ffi::OsString::from("--cfg\u{1f}lihaaf_probe");
    let output = run_lihaaf(
        root,
        &["--verbose", "-j", "1"],
        &[("CARGO_ENCODED_RUSTFLAGS", flags.as_os_str())],
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{stderr}");
    assert!(stderr.contains("2 ok, 0 failed"), "{stderr}");
    assert!(
        stderr.contains("lihaaf: warning: CARGO_ENCODED_RUSTFLAGS is set;"),
        "{stderr}"
    );
}

/// A renamed dev-dependency collected by a staged suite and listed by its
/// package name reaches fixtures under its key, as Cargo passes it to
/// the package's own tests — before, it arrived as `--extern realpkg=`,
/// and a compile_fail fixture blessed "cannot find crate `alias`".
#[test]
fn a_staged_renamed_dev_dependency_listed_by_package_reaches_fixtures_under_its_key() {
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
alias = { package = "realpkg", path = "realpkg" }

[package.metadata.lihaaf]
dylib_crate = "consumer"
extern_crates = ["consumer"]
dev_deps = ["realpkg"]
build_targets = ["tests"]
fixture_dirs = ["staged/compile_pass", "staged/compile_fail"]
"#,
    );
    write(root, "src/lib.rs", "pub struct Marker;");
    write_marker_package(root, "realpkg", "realpkg");
    write(root, "realpkg/src/lib.rs", "pub struct R;");
    write(
        root,
        "staged/compile_pass/uses_alias.rs",
        "fn main() { let _ = (consumer::Marker, alias::R); }",
    );
    write(
        root,
        "staged/compile_fail/type_error.rs",
        "fn main() { let _: u8 = alias::R; }",
    );

    let output = run_lihaaf(root, &["--verbose", "-j", "1", "--bless"], &[]);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{stderr}");
    assert!(stderr.contains("2 ok, 0 failed"), "{stderr}");
    let externs = externs(&stderr);
    assert!(
        externs
            .iter()
            .all(|(name, _)| name == "consumer" || name == "alias"),
        "{externs:?}"
    );
    assert!(externs.iter().any(|(name, path)| {
        name == "alias"
            && path
                .file_name()
                .unwrap()
                .to_string_lossy()
                .starts_with("librealpkg")
    }));
    let blessed = fs::read_to_string(root.join("staged/compile_fail/type_error.stderr")).unwrap();
    assert!(blessed.contains("mismatched types"), "{blessed}");
    assert!(!blessed.contains("cannot find"), "{blessed}");
    assert!(
        files_starting_with(&root.join("target/lihaaf/deps"), "lib__lihaaf").is_empty(),
        "the staged workspace's collector is not a fixture dependency"
    );

    // A version the collected dev-dependency does not have is refused
    // before any fixture runs, naming the declaration.
    fs::remove_file(root.join("staged/compile_fail/type_error.stderr")).unwrap();
    let manifest = fs::read_to_string(root.join("Cargo.toml"))
        .unwrap()
        .replace("dev_deps = [\"realpkg\"]", "dev_deps = [\"realpkg@9\"]");
    write(root, "Cargo.toml", &manifest);
    let output = run_lihaaf(root, &["--bless"], &[]);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(64), "{stderr}");
    assert!(
        stderr.contains("`alias` in [dev-dependencies] of `consumer` is realpkg@0.0.0"),
        "{stderr}"
    );
    assert!(!root.join("staged/compile_fail/type_error.stderr").exists());
}

/// Outside a staged suite, the key of a renamed dev-dependency names a
/// package the suite build does not compile. A library elsewhere in the
/// dylib's graph that happens to share the key's name is a different
/// crate, so the entry is refused instead of matched to it.
#[test]
fn a_renamed_dev_dependency_key_is_not_matched_to_an_unrelated_library() {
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
mid = { path = "mid" }

[dev-dependencies]
alias = { package = "realpkg", path = "realpkg" }

[package.metadata.lihaaf]
dylib_crate = "consumer"
extern_crates = ["consumer"]
dev_deps = ["alias"]
fixture_dirs = ["fixtures/compile_fail"]
"#,
    );
    write(root, "src/lib.rs", "pub use mid::Marker;");
    write(
        root,
        "mid/Cargo.toml",
        "[package]\nname = 'mid'\nversion = '0.0.0'\nedition = '2021'\n\n\
         [dependencies]\nalias = { path = '../unrelated' }\n",
    );
    write(root, "mid/src/lib.rs", "pub use alias::Marker;");
    write_marker_package(root, "unrelated", "alias");
    write_marker_package(root, "realpkg", "realpkg");
    write(
        root,
        "fixtures/compile_fail/uses_alias.rs",
        "fn main() { let _: u8 = alias::Marker; }",
    );

    let output = run_lihaaf(root, &["--bless"], &[]);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(64), "{stderr}");
    assert!(
        stderr.contains(
            "`alias` is the key of a renamed [dev-dependencies] entry of `consumer` for the \
             package `realpkg`"
        ),
        "{stderr}"
    );
    assert!(
        !root
            .join("fixtures/compile_fail/uses_alias.stderr")
            .exists()
    );
}

/// A crate in a vendored copy of the registry, which Cargo resolves like
/// crates.io without network access: `vendor/<name>-<version>/`.
fn write_vendored_crate(root: &Path, name: &str, version: &str, source: &str) {
    let dir = format!("vendor/{name}-{version}");
    write(
        root,
        &format!("{dir}/Cargo.toml"),
        &format!("[package]\nname = '{name}'\nversion = '{version}'\nedition = '2021'\n"),
    );
    write(root, &format!("{dir}/src/lib.rs"), source);
    write(
        root,
        &format!("{dir}/.cargo-checksum.json"),
        r#"{"files":{},"package":null}"#,
    );
}

/// Make `root`'s Cargo resolve crates.io dependencies from `root/vendor`.
fn use_vendored_registry(root: &Path) {
    write(
        root,
        ".cargo/config.toml",
        &format!(
            "[source.crates-io]\nreplace-with = 'vendored'\n\n\
             [source.vendored]\ndirectory = '{}'\n",
            root.join("vendor").display()
        ),
    );
}

/// A registry crate the dylib and its dev-dependencies declare at major
/// version 2, while an optional dependency the staged suite's features
/// enable links major version 1: in both the plain and the staged suite,
/// the declared key resolves to version 2 without a selector.
#[test]
fn a_declared_registry_dependency_is_not_ambiguous_in_a_staged_suite() {
    if !cargo_build_tests_enabled() {
        return;
    }

    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    write_vendored_crate(root, "flagset", "1.0.0", "pub struct One;");
    write_vendored_crate(root, "flagset", "2.0.0", "pub struct Two;");
    use_vendored_registry(root);
    write(
        root,
        "Cargo.toml",
        r#"[package]
name = "consumer"
version = "0.0.0"
edition = "2021"

[features]
with-mid = ["dep:mid"]

[dependencies]
flagset = "2"
mid = { path = "mid", optional = true }

[dev-dependencies]
flagset = "2"

[package.metadata.lihaaf]
dylib_crate = "consumer"
extern_crates = ["consumer"]
dev_deps = ["flagset"]
fixture_dirs = ["fixtures/default"]

[[package.metadata.lihaaf.suite]]
name = "staged"
build_targets = ["tests"]
features = ["with-mid"]
fixture_dirs = ["fixtures/staged"]
"#,
    );
    write(root, "src/lib.rs", "pub use flagset::Two;\n");
    write(
        root,
        "mid/Cargo.toml",
        "[package]\nname = 'mid'\nversion = '0.1.0'\nedition = '2021'\n\n\
         [dependencies]\nflagset = '1'\n",
    );
    write(root, "mid/src/lib.rs", "pub use flagset::One;");
    for suite in ["default", "staged"] {
        write(
            root,
            &format!("fixtures/{suite}/uses_two.rs"),
            "fn main() { let _: consumer::Two = flagset::Two; }",
        );
    }

    let output = run_lihaaf(root, &[], &[]);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{stderr}");
    assert!(stderr.contains("2 ok, 0 failed"), "{stderr}");
}

/// A path package `leaf` 1.0.0 in `leafpath/` (with `pub const FROM: &str
/// = "path"`) and a `mid` package that depends on it.
fn write_mid_with_path_leaf(root: &Path) {
    write(
        root,
        "leafpath/Cargo.toml",
        "[package]\nname = 'leaf'\nversion = '1.0.0'\nedition = '2021'\n",
    );
    write(
        root,
        "leafpath/src/lib.rs",
        "pub const FROM: &str = \"path\";\npub struct Marker;\n",
    );
    write(
        root,
        "mid/Cargo.toml",
        "[package]\nname = 'mid'\nversion = '0.1.0'\nedition = '2021'\n\n\
         [dependencies]\nleaf = { path = '../leafpath' }\n",
    );
    write(root, "mid/src/lib.rs", "pub use leaf::FROM;\n");
}

/// An optional registry dependency the suite leaves off, renamed `alias`,
/// while another dependency brings a path package of the same name and
/// version: the entry is CONFIG_INVALID naming the optional dependency.
/// Binding the path package — what a name-and-version match picked —
/// would hand fixtures a crate the declaration does not name.
#[test]
fn an_optional_declaration_left_off_never_binds_another_package_of_its_name() {
    if !cargo_build_tests_enabled() {
        return;
    }

    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    write_vendored_crate(
        root,
        "leaf",
        "1.0.0",
        "pub const FROM: &str = \"registry\";\n",
    );
    use_vendored_registry(root);
    write_mid_with_path_leaf(root);
    write(
        root,
        "Cargo.toml",
        r#"[package]
name = "consumer"
version = "0.0.0"
edition = "2021"

[features]
with-alias = ["dep:alias"]

[dependencies]
alias = { package = "leaf", version = "1", optional = true }
mid = { path = "mid" }

[package.metadata.lihaaf]
dylib_crate = "consumer"
extern_crates = ["consumer"]
dev_deps = ["alias"]
fixture_dirs = ["fixtures/compile_pass"]
"#,
    );
    write(root, "src/lib.rs", "pub use mid::FROM;\n");
    write(
        root,
        "fixtures/compile_pass/registry_alias.rs",
        "fn main() { let _: &str = alias::FROM; }",
    );
    let output = run_lihaaf(root, &[], &[]);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(64), "{stderr}");
    assert!(
        stderr.contains("`alias` is an optional dependency of `consumer`"),
        "{stderr}"
    );
    assert!(
        stderr.contains("`consumer` enables `alias` through feature `with-alias`"),
        "{stderr}"
    );
}

/// A registry dependency `[patch]`ed to a path package, while another
/// dependency links an unpatched registry version: fixtures receive the
/// patch — the build the dylib links — under the declared name. Before,
/// the declared source picked the unpatched version, which the
/// requirement does not accept, and the entry did not resolve.
#[test]
fn a_patched_dependency_reaches_fixtures_beside_an_unpatched_version() {
    if !cargo_build_tests_enabled() {
        return;
    }

    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    write_vendored_crate(
        root,
        "leaf",
        "0.9.0",
        "pub const FROM: &str = \"registry\";\n",
    );
    write_vendored_crate(
        root,
        "leaf",
        "1.0.0",
        "pub const FROM: &str = \"registry\";\n",
    );
    use_vendored_registry(root);
    write(
        root,
        "mid/Cargo.toml",
        "[package]\nname = 'mid'\nversion = '0.1.0'\nedition = '2021'\n\n\
         [dependencies]\nleaf = '0.9'\n",
    );
    write(root, "mid/src/lib.rs", "pub use leaf::FROM;\n");
    write(
        root,
        "patched/Cargo.toml",
        "[package]\nname = 'leaf'\nversion = '1.1.5'\nedition = '2021'\n",
    );
    write(
        root,
        "patched/src/lib.rs",
        "pub const FROM: &str = \"patch\";\npub const PATCHED: bool = true;\npub struct Marker;\n",
    );
    write(
        root,
        "Cargo.toml",
        r#"[package]
name = "consumer"
version = "0.0.0"
edition = "2021"

[dependencies]
leaf = "1"
mid = { path = "mid" }

[patch.crates-io]
leaf = { path = "patched" }

[package.metadata.lihaaf]
dylib_crate = "consumer"
extern_crates = ["consumer"]
dev_deps = ["leaf"]
fixture_dirs = ["fixtures/compile_pass"]
"#,
    );
    write(
        root,
        "src/lib.rs",
        "pub use leaf::Marker;\npub const MID: &str = mid::FROM;\n",
    );
    write(
        root,
        "fixtures/compile_pass/uses_patch.rs",
        "fn main() { let _: consumer::Marker = leaf::Marker; let _: bool = leaf::PATCHED; }",
    );
    let output = run_lihaaf(root, &[], &[]);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{stderr}");
    assert!(stderr.contains("1 ok, 0 failed"), "{stderr}");
}

/// The dylib declares the registry `leaf` 1.0.0 while another dependency
/// brings a path package `leaf` 1.0.0: one name, one version, two sources.
/// Fixtures receive the registry build — the declared one — whose items
/// only that build has.
#[test]
fn a_declared_registry_dependency_beats_a_path_package_of_the_same_version() {
    if !cargo_build_tests_enabled() {
        return;
    }

    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    write_vendored_crate(
        root,
        "leaf",
        "1.0.0",
        "pub const REGISTRY: bool = true;\npub struct Marker;\n",
    );
    use_vendored_registry(root);
    write_mid_with_path_leaf(root);
    write(
        root,
        "Cargo.toml",
        r#"[package]
name = "consumer"
version = "0.0.0"
edition = "2021"

[dependencies]
leaf = "1"
mid = { path = "mid" }

[package.metadata.lihaaf]
dylib_crate = "consumer"
extern_crates = ["consumer"]
dev_deps = ["leaf"]
fixture_dirs = ["fixtures/compile_pass"]
"#,
    );
    write(
        root,
        "src/lib.rs",
        "pub use leaf::Marker;\npub const MID: &str = mid::FROM;\n",
    );
    write(
        root,
        "fixtures/compile_pass/uses_registry.rs",
        "fn main() { let _: consumer::Marker = leaf::Marker; let _: bool = leaf::REGISTRY; }",
    );
    let output = run_lihaaf(root, &[], &[]);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{stderr}");
    assert!(stderr.contains("1 ok, 0 failed"), "{stderr}");
}

/// A staged suite whose `[dev-dependencies]` rename one registry package
/// under two keys at two major versions: the entry `leaf@2` collects both
/// keys, and after the build the version picks `leaf_two`'s, which fixtures
/// receive under that key. The bare package name names both keys.
#[test]
fn a_staged_entry_picks_one_of_two_aliases_by_version() {
    if !cargo_build_tests_enabled() {
        return;
    }

    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    write_vendored_crate(root, "leaf", "1.0.0", "pub const MAJOR: u32 = 1;\n");
    write_vendored_crate(
        root,
        "leaf",
        "2.0.0",
        "pub const MAJOR: u32 = 2;\npub fn two() {}\n",
    );
    use_vendored_registry(root);
    let manifest = |entry: &str| {
        format!(
            r#"[package]
name = "consumer"
version = "0.0.0"
edition = "2021"

[dev-dependencies]
leaf_one = {{ package = "leaf", version = "1" }}
leaf_two = {{ package = "leaf", version = "2" }}

[package.metadata.lihaaf]
dylib_crate = "consumer"
extern_crates = ["consumer"]
dev_deps = ["{entry}"]
build_targets = ["tests"]
fixture_dirs = ["fixtures/compile_pass"]
"#
        )
    };
    write(root, "src/lib.rs", "pub struct Marker;\n");
    write(
        root,
        "fixtures/compile_pass/uses_two.rs",
        "fn main() { leaf_two::two(); let _: [u8; 2] = [0; leaf_two::MAJOR as usize]; }",
    );
    write(root, "Cargo.toml", &manifest("leaf@2"));
    let output = run_lihaaf(root, &[], &[]);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{stderr}");
    assert!(stderr.contains("1 ok, 0 failed"), "{stderr}");

    write(root, "Cargo.toml", &manifest("leaf"));
    let output = run_lihaaf(root, &[], &[]);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(64), "{stderr}");
    assert!(
        stderr.contains("list the key fixtures import: \"leaf_one\" or \"leaf_two\""),
        "{stderr}"
    );
}

/// A package named `widget-tools` whose library is `widget_core`: the
/// configuration names the package, fixtures import the library — as any
/// crate depending on the package would. A fixture still importing the
/// package's name (what 0.2 passed) gets a warning saying so, also when
/// `--bless` records its error.
#[test]
fn fixtures_import_the_dylib_by_its_library_name() {
    if !cargo_build_tests_enabled() {
        return;
    }

    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    write(
        root,
        "Cargo.toml",
        r#"[package]
name = "widget-tools"
version = "0.0.0"
edition = "2021"

[lib]
name = "widget_core"

[package.metadata.lihaaf]
dylib_crate = "widget-tools"
extern_crates = ["widget-tools"]
fixture_dirs = ["fixtures/compile_pass", "fixtures/compile_fail"]
"#,
    );
    write(root, "src/lib.rs", "pub struct Widget;\n");
    write(
        root,
        "fixtures/compile_pass/by_library.rs",
        "use widget_core::Widget;\nfn main() { let _ = Widget; }\n",
    );
    write(
        root,
        "fixtures/compile_fail/by_package.rs",
        "use widget_tools::Widget;\nfn main() { let _ = Widget; }\n",
    );

    let output = run_lihaaf(root, &["--verbose", "-j", "1", "--bless"], &[]);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{stderr}");
    assert!(
        externs(&stderr)
            .iter()
            .all(|(name, _)| name == "widget_core"),
        "{stderr}"
    );
    assert!(
        stderr.contains(
            "lihaaf: warning: fixtures/compile_fail/by_package.rs: rustc cannot find \
             `widget_tools`: fixtures receive the dylib crate under its library name \
             `widget_core`, not its package name `widget-tools`"
        ),
        "{stderr}"
    );
    assert!(
        !stderr.contains("warning: fixtures/compile_pass/by_library.rs"),
        "{stderr}"
    );
    // `--verbose` also prints what rustc wrote, before normalization.
    assert!(
        stderr.contains("lihaaf: rustc stderr for fixtures/compile_fail/by_package.rs:\n{"),
        "{stderr}"
    );
}

/// lihaaf reads dependency declarations with `cargo metadata --no-deps`,
/// which needs no dependency sources. A full metadata run fails offline
/// when a dev-dependency's source was never downloaded — here a
/// registry dev-dependency whose package is listed in a local registry's
/// index but whose `.crate` file is absent — even though the builds,
/// which never compile it, succeed.
#[test]
fn declarations_are_read_without_dependency_sources() {
    if !cargo_build_tests_enabled() {
        return;
    }

    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    write(
        root,
        "registry/index/de/vo/devonly",
        concat!(
            r#"{"name":"devonly","vers":"1.0.0","deps":[],"#,
            r#""cksum":"0000000000000000000000000000000000000000000000000000000000000000","#,
            r#""features":{},"yanked":false}"#,
            "\n"
        ),
    );
    write(
        root,
        ".cargo/config.toml",
        &format!(
            "[source.crates-io]\nreplace-with = 'local'\n\n\
             [source.local]\nlocal-registry = '{}'\n",
            root.join("registry").display()
        ),
    );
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
devonly = "1"
helper = { path = "helper" }

[package.metadata.lihaaf]
dylib_crate = "consumer"
extern_crates = ["consumer"]
dev_deps = ["leaf"]
fixture_dirs = ["fixtures/default"]

[[package.metadata.lihaaf.suite]]
name = "staged"
build_targets = ["tests"]
dev_deps = ["helper"]
fixture_dirs = ["fixtures/staged"]
"#,
    );
    write(root, "src/lib.rs", "pub use leaf::Marker;");
    write_marker_package(root, "leaf", "leaf");
    write_marker_package(root, "helper", "helper");
    write(
        root,
        "fixtures/default/uses_leaf.rs",
        "fn main() { let _: consumer::Marker = leaf::Marker; }",
    );
    write(
        root,
        "fixtures/staged/uses_helper.rs",
        "fn main() { let _ = (consumer::Marker, helper::Marker); }",
    );

    let output = run_lihaaf(root, &[], &[]);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{stderr}");
    assert!(stderr.contains("2 ok, 0 failed"), "{stderr}");

    // The premise: a full `cargo metadata` cannot run here.
    let full = Command::new("cargo")
        .current_dir(root)
        .args(["metadata", "--format-version", "1"])
        .env("CARGO_NET_OFFLINE", "true")
        .output()
        .unwrap();
    assert!(!full.status.success());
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
    let invocations = invocations(&stderr);
    assert_eq!(invocations.len(), 2, "{stderr}");
    for words in invocations {
        let searches: Vec<&String> = words
            .iter()
            .filter(|word| word.starts_with("-L") && !word.starts_with("-Lnative="))
            .collect();
        assert_eq!(
            searches,
            [&format!("-Ldependency={}", dependency_dir.display())],
            "the dependency directory is the only Rust search path: {words:?}"
        );
        assert!(
            !words.iter().any(|word| word.contains("lihaaf-build")),
            "no Cargo build directory may reach a fixture: {words:?}"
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
/// `--verbose` run printed, in order. lihaaf passes each flag with its
/// value as one argument, `--extern=<name>=<path>`.
fn externs(stderr: &str) -> Vec<(String, PathBuf)> {
    let mut found = Vec::new();
    for words in invocations(stderr) {
        for word in words {
            if let Some(value) = word.strip_prefix("--extern=") {
                let (name, path) = value.split_once('=').expect("name=path");
                found.push((name.to_string(), PathBuf::from(path)));
            }
        }
    }
    found
}

/// The words of each rustc invocation a `--verbose` run printed: the line
/// after each `lihaaf: rustc invocation:`, a command for a POSIX shell.
fn invocations(stderr: &str) -> Vec<Vec<String>> {
    let mut lines = stderr.lines();
    let mut found = Vec::new();
    while let Some(line) = lines.next() {
        if line == "lihaaf: rustc invocation:" {
            let command = lines.next().expect("the invocation follows its header");
            found.push(shell_words(command.trim_start()));
        }
    }
    found
}

/// Split a command line for a POSIX shell into its words, reading the
/// quoting lihaaf writes: bare words, `'...'` (with `'\''` for a quote),
/// and `$'...'` with `\\`, `\'`, and `\xHH` escapes.
fn shell_words(line: &str) -> Vec<String> {
    let mut words = Vec::new();
    let mut word: Vec<u8> = Vec::new();
    let mut in_word = false;
    let bytes = line.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b' ' => {
                if in_word {
                    words.push(String::from_utf8_lossy(&word).into_owned());
                    word.clear();
                    in_word = false;
                }
                i += 1;
            }
            b'$' if bytes.get(i + 1) == Some(&b'\'') => {
                in_word = true;
                i += 2;
                while bytes[i] != b'\'' {
                    if bytes[i] == b'\\' {
                        match bytes[i + 1] {
                            b'x' => {
                                let hex = std::str::from_utf8(&bytes[i + 2..i + 4]).unwrap();
                                word.push(u8::from_str_radix(hex, 16).unwrap());
                                i += 4;
                            }
                            other => {
                                word.push(other);
                                i += 2;
                            }
                        }
                    } else {
                        word.push(bytes[i]);
                        i += 1;
                    }
                }
                i += 1;
            }
            b'\'' => {
                in_word = true;
                i += 1;
                while bytes[i] != b'\'' {
                    word.push(bytes[i]);
                    i += 1;
                }
                i += 1;
            }
            b'\\' => {
                in_word = true;
                word.push(bytes[i + 1]);
                i += 2;
            }
            other => {
                in_word = true;
                word.push(other);
                i += 1;
            }
        }
    }
    if in_word {
        words.push(String::from_utf8_lossy(&word).into_owned());
    }
    words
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
        stderr.contains("suite \"second\".fixture_dirs has entries that do not name a fixture")
            && stderr.contains("\"fixtures/missing\": does not exist"),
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
/// environment that names it as the session's compiler (`RUSTC`).
///
/// The wrapper runs `fixture_script` (POSIX shell) for every fixture
/// compile — the only rustc invocations with `--crate-type=bin` as one
/// argument — and hands everything else (toolchain capture, freshness
/// checks, and Cargo's own build, which lihaaf runs with the same
/// compiler) to the real rustc.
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
             exec \"$LIHAAF_TEST_REAL_RUSTC\" \"$@\"\n"
        ),
    );
    fs::set_permissions(bin.join("rustc"), fs::Permissions::from_mode(0o755)).unwrap();
    // The real compiler and the test's directory reach the script through
    // the environment; scripts name their files under `$LIHAAF_TEST_DIR`.
    vec![
        ("RUSTC", bin.join("rustc").into_os_string()),
        ("LIHAAF_TEST_REAL_RUSTC", real.into_os_string()),
        ("LIHAAF_TEST_DIR", root.as_os_str().to_os_string()),
    ]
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
        "cat \"$LIHAAF_TEST_DIR/fake-bin/e0463.json\" >&2; exit 1",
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
        "n=$(cat \"$LIHAAF_TEST_DIR/fake-bin/runs\" 2>/dev/null || echo 0); n=$((n + 1)); \
             echo $n > \"$LIHAAF_TEST_DIR/fake-bin/runs\"; \
             printf '{\"$message_type\":\"diagnostic\",\"message\":\"run %s\",\"code\":null,\
             \"level\":\"error\",\"spans\":[],\"children\":[],\"rendered\":\"error: run %s\\\\n\"}\\n' \
             $n $n >&2; exit 1",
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

/// Run `git` in `dir` with an identity of its own and without signing,
/// whatever the caller's configuration says.
fn git(dir: &Path, args: &[&str]) {
    let status = Command::new("git")
        .current_dir(dir)
        .args([
            "-c",
            "user.email=lihaaf@example.invalid",
            "-c",
            "user.name=lihaaf",
            "-c",
            "commit.gpgsign=false",
        ])
        .args(args)
        .status()
        .unwrap();
    assert!(status.success(), "git {args:?} in {}", dir.display());
}

/// A git repository at `dir` whose one commit, on `main`, holds the
/// package `leaf` at `version` with `lib` as its library; its `file://`
/// URL.
fn git_leaf(dir: &Path, version: &str, lib: &str) -> String {
    write(
        dir,
        "Cargo.toml",
        &format!("[package]\nname = 'leaf'\nversion = '{version}'\nedition = '2021'\n"),
    );
    write(dir, "src/lib.rs", lib);
    git(dir, &["init", "-q", "-b", "main"]);
    git(dir, &["add", "-A"]);
    git(dir, &["commit", "-q", "-m", "leaf"]);
    format!("file://{}", dir.display())
}

/// [`run_lihaaf`] allowed to fetch the test's local git repositories
/// (Cargo counts any git fetch as network access), with a Cargo home of
/// its own in `cargo_home`, so the checkouts stay in the test's directory.
fn run_lihaaf_fetching(root: &Path, cargo_home: &Path, args: &[&str]) -> Output {
    run_lihaaf(
        root,
        args,
        &[
            ("CARGO_NET_OFFLINE", std::ffi::OsStr::new("false")),
            ("CARGO_HOME", cargo_home.as_os_str()),
        ],
    )
}

/// `consumer` declares the package `leaf` under two keys requiring `1`,
/// `published` from `published_source` (a manifest fragment) and `forked`
/// from `forked_source`; a fixture uses each key's own export. Every
/// requirement accepts both builds, so only the source tells them apart:
/// each key reaches fixtures as its own declaration's build, and a version
/// naming the other declaration's build is CONFIG_INVALID — a fixture
/// importing the other build's export under the key used to compile.
fn assert_aliases_receive_their_own_builds(
    root: &Path,
    cargo_home: &Path,
    published_source: &str,
    forked_source: &str,
    (published_version, forked_version): (&str, &str),
) {
    let manifest = |dev_dep: &str| {
        format!(
            r#"[package]
name = "consumer"
version = "0.0.0"
edition = "2021"

[dependencies]
published = {{ package = "leaf", version = "1", {published_source} }}
forked = {{ package = "leaf", version = "1", {forked_source} }}

[workspace]

[package.metadata.lihaaf]
dylib_crate = "consumer"
extern_crates = ["consumer"]
dev_deps = [{dev_dep}]
fixture_dirs = ["fixtures"]
"#
        )
    };
    write(
        root,
        "src/lib.rs",
        "pub const BOTH: (u8, u8) = (published::PUBLISHED, forked::FORKED);\n",
    );
    write(root, "Cargo.toml", &manifest("\"published\", \"forked\""));
    write(
        root,
        "fixtures/uses_both.rs",
        "fn main() { assert_eq!((published::PUBLISHED, forked::FORKED), consumer::BOTH); }",
    );
    let output = run_lihaaf_fetching(root, cargo_home, &[]);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{stderr}");
    assert!(stderr.contains("1 ok, 0 failed"), "{stderr}");

    for (entry, fixture, own) in [
        (
            format!("published@{forked_version}"),
            "fn main() { let _ = published::FORKED; }",
            format!("`published` in [dependencies] of `consumer` is leaf@{published_version}"),
        ),
        (
            format!("forked@{published_version}"),
            "fn main() { let _ = forked::PUBLISHED; }",
            format!("`forked` in [dependencies] of `consumer` is leaf@{forked_version}"),
        ),
    ] {
        write(root, "Cargo.toml", &manifest(&format!("\"{entry}\"")));
        fs::remove_file(root.join("fixtures/uses_both.rs")).ok();
        write(root, "fixtures/uses_other.rs", fixture);
        let output = run_lihaaf_fetching(root, cargo_home, &[]);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.status.code(), Some(64), "{entry}: {stderr}");
        assert!(stderr.contains(&own), "{entry}: {stderr}");
    }
}

/// A crates.io package and a git fork of it, declared side by side.
#[test]
fn aliases_from_a_registry_and_git_receive_their_own_builds() {
    if !cargo_build_tests_enabled() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("ws");
    write_vendored_crate(&root, "leaf", "1.2.0", "pub const PUBLISHED: u8 = 1;\n");
    use_vendored_registry(&root);
    let fork = git_leaf(
        &dir.path().join("repos/fork"),
        "1.7.0",
        "pub const FORKED: u8 = 2;\n",
    );
    assert_aliases_receive_their_own_builds(
        &root,
        &dir.path().join("cargo-home"),
        "registry = \"crates-io\"",
        &format!("git = \"{fork}\""),
        ("1.2.0", "1.7.0"),
    );
}

/// Two git repositories of one package, declared side by side.
#[test]
fn aliases_from_two_repositories_receive_their_own_builds() {
    if !cargo_build_tests_enabled() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("ws");
    let one = git_leaf(
        &dir.path().join("repos/one"),
        "1.2.0",
        "pub const PUBLISHED: u8 = 1;\n",
    );
    let two = git_leaf(
        &dir.path().join("repos/two"),
        "1.7.0",
        "pub const FORKED: u8 = 2;\n",
    );
    assert_aliases_receive_their_own_builds(
        &root,
        &dir.path().join("cargo-home"),
        &format!("git = \"{one}\""),
        &format!("git = \"{two}\", branch = \"main\""),
        ("1.2.0", "1.7.0"),
    );
}

/// The crates.io `leaf` builds only a `cdylib`, so the git fork another
/// key declares is the only `leaf` library fixtures could link: the
/// crates.io key used to receive it, and a fixture importing the fork's
/// export under that key compiled. It is CONFIG_INVALID saying the
/// declaration's own build has no linkable library.
#[test]
fn a_declaration_whose_package_builds_only_a_cdylib_never_receives_a_fork() {
    if !cargo_build_tests_enabled() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("ws");
    write(
        &root,
        "vendor/leaf-1.2.0/Cargo.toml",
        "[package]\nname = 'leaf'\nversion = '1.2.0'\nedition = '2021'\n\n\
         [lib]\ncrate-type = ['cdylib']\n",
    );
    write(&root, "vendor/leaf-1.2.0/src/lib.rs", "");
    write(
        &root,
        "vendor/leaf-1.2.0/.cargo-checksum.json",
        r#"{"files":{},"package":null}"#,
    );
    use_vendored_registry(&root);
    let fork = git_leaf(
        &dir.path().join("repos/fork"),
        "1.7.0",
        "pub const FORKED: u8 = 2;\n",
    );
    write(
        &root,
        "Cargo.toml",
        &format!(
            r#"[package]
name = "consumer"
version = "0.0.0"
edition = "2021"

[dependencies]
published = {{ package = "leaf", version = "1" }}
forked = {{ package = "leaf", version = "1", git = "{fork}" }}

[workspace]

[package.metadata.lihaaf]
dylib_crate = "consumer"
extern_crates = ["consumer"]
dev_deps = ["published"]
fixture_dirs = ["fixtures"]
"#
        ),
    );
    write(
        &root,
        "src/lib.rs",
        "pub const FORKED: u8 = forked::FORKED;\n",
    );
    write(
        &root,
        "fixtures/uses_published.rs",
        "fn main() { let _ = published::FORKED; }",
    );
    let output = run_lihaaf_fetching(&root, &dir.path().join("cargo-home"), &[]);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(64), "{stderr}");
    assert!(
        stderr.contains("and Cargo built its library only as `cdylib`"),
        "{stderr}"
    );
}

/// A crates.io dependency `[replace]`d by a git build of the same version.
/// The lockfile names the replacement without the commit its own source
/// pins, which lihaaf used to read as no package at all; fixtures receive
/// the replacement.
#[test]
fn a_replaced_dependency_reaches_fixtures_as_its_replacement() {
    if !cargo_build_tests_enabled() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("ws");
    write_vendored_crate(
        &root,
        "leaf",
        "1.2.0",
        "pub const FROM: &str = \"registry\";\n",
    );
    use_vendored_registry(&root);
    let replacement = git_leaf(
        &dir.path().join("repos/replacement"),
        "1.2.0",
        "pub const FROM: &str = \"replacement\";\npub const REPLACED: bool = true;\n",
    );
    write(
        &root,
        "Cargo.toml",
        &format!(
            r#"[package]
name = "consumer"
version = "0.0.0"
edition = "2021"

[dependencies]
leaf = "1"

[replace]
"leaf:1.2.0" = {{ git = "{replacement}" }}

[workspace]

[package.metadata.lihaaf]
dylib_crate = "consumer"
extern_crates = ["consumer"]
dev_deps = ["leaf"]
fixture_dirs = ["fixtures"]
"#
        ),
    );
    write(&root, "src/lib.rs", "pub const FROM: &str = leaf::FROM;\n");
    write(
        &root,
        "fixtures/uses_replacement.rs",
        "fn main() { assert!(leaf::REPLACED); assert_eq!(consumer::FROM, \"replacement\"); }",
    );
    let output = run_lihaaf_fetching(&root, &dir.path().join("cargo-home"), &[]);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{stderr}");
    assert!(stderr.contains("1 ok, 0 failed"), "{stderr}");
}

/// A git branch with a `/` is spelled as written by `cargo metadata`, and
/// percent-encoded by package ids and a version 4 lockfile; a version 3
/// lockfile, which Cargo keeps as it is, writes it as written. The entry
/// resolves with either lockfile — with the version 3 one it used to find
/// no build of the declaration.
#[test]
fn a_git_branch_with_a_slash_resolves_with_either_lockfile_spelling() {
    if !cargo_build_tests_enabled() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("ws");
    let repo = dir.path().join("repos/leaf");
    let url = git_leaf(&repo, "1.7.0", "pub const BRANCH: &str = \"main\";\n");
    git(&repo, &["checkout", "-q", "-b", "feature/x"]);
    write(
        &repo,
        "src/lib.rs",
        "pub const BRANCH: &str = \"feature/x\";\n",
    );
    git(&repo, &["commit", "-q", "-a", "-m", "feature"]);
    write(
        &root,
        "Cargo.toml",
        &format!(
            r#"[package]
name = "consumer"
version = "0.0.0"
edition = "2021"

[dependencies]
leaf = {{ git = "{url}", branch = "feature/x" }}

[workspace]

[package.metadata.lihaaf]
dylib_crate = "consumer"
extern_crates = ["consumer"]
dev_deps = ["leaf"]
fixture_dirs = ["fixtures"]
"#
        ),
    );
    write(
        &root,
        "src/lib.rs",
        "pub const BRANCH: &str = leaf::BRANCH;\n",
    );
    write(
        &root,
        "fixtures/uses_branch.rs",
        "fn main() { assert_eq!(leaf::BRANCH, \"feature/x\"); }",
    );
    let cargo_home = dir.path().join("cargo-home");
    let output = run_lihaaf_fetching(&root, &cargo_home, &[]);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{stderr}");
    let lock = fs::read_to_string(root.join("Cargo.lock")).unwrap();
    assert!(
        lock.contains("version = 4") && lock.contains("?branch=feature%2Fx#"),
        "{lock}"
    );

    let older = lock
        .replace("version = 4", "version = 3")
        .replace("feature%2Fx", "feature/x");
    fs::write(root.join("Cargo.lock"), &older).unwrap();
    let output = run_lihaaf_fetching(&root, &cargo_home, &[]);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{stderr}");
    assert!(stderr.contains("1 ok, 0 failed"), "{stderr}");
    assert_eq!(
        fs::read_to_string(root.join("Cargo.lock")).unwrap(),
        older,
        "Cargo kept the version 3 lockfile"
    );
}

/// A staged suite builds in its own workspace, whose root carries the
/// workspace root's `[patch]`: a patched `[dev-dependencies]` entry reaches
/// fixtures as the patch the staged build compiled.
#[test]
fn a_staged_suite_follows_the_workspace_roots_patch() {
    if !cargo_build_tests_enabled() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    write_vendored_crate(
        root,
        "leaf",
        "1.0.0",
        "pub const FROM: &str = \"registry\";\n",
    );
    use_vendored_registry(root);
    write(
        root,
        "patched/Cargo.toml",
        "[package]\nname = 'leaf'\nversion = '1.1.5'\nedition = '2021'\n",
    );
    write(
        root,
        "patched/src/lib.rs",
        "pub const FROM: &str = \"patch\";\npub const PATCHED: bool = true;\n",
    );
    write(
        root,
        "Cargo.toml",
        r#"[package]
name = "consumer"
version = "0.0.0"
edition = "2021"

[dev-dependencies]
leaf = "1"

[patch.crates-io]
leaf = { path = "patched" }

[package.metadata.lihaaf]
dylib_crate = "consumer"
extern_crates = ["consumer"]
dev_deps = ["leaf"]
build_targets = ["tests"]
fixture_dirs = ["fixtures"]
"#,
    );
    write(root, "src/lib.rs", "pub struct Marker;\n");
    write(
        root,
        "fixtures/uses_patch.rs",
        "fn main() { assert!(leaf::PATCHED); }",
    );
    let output = run_lihaaf(root, &[], &[]);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{stderr}");
    assert!(stderr.contains("1 ok, 0 failed"), "{stderr}");
}
