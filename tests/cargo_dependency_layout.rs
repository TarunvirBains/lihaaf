//! Exercise both Cargo build paths against real, relocated library artifacts.

use std::fs;
use std::process::Command;

#[test]
fn ordinary_and_staged_suites_resolve_dependencies_outside_the_target_directory() {
    if std::env::var_os("LIHAAF_RUN_CARGO_BUILD_TESTS").is_none() {
        return;
    }

    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let write = |name: &str, contents: &str| {
        let path = root.join(name);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, contents).unwrap();
    };
    write(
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
    write("src/lib.rs", "pub use leaf::Marker;");
    for (path, package) in [("leaf", "leaf"), ("helper", "fixture-helper")] {
        write(
            &format!("{path}/Cargo.toml"),
            &format!("[package]\nname = '{package}'\nversion = '0.0.0'\nedition = '2021'\n"),
        );
        write(&format!("{path}/src/lib.rs"), "pub struct Marker;");
    }
    write(
        "ordinary/link.rs",
        "fn main() { let _ = consumer::Marker; }",
    );
    write(
        "staged/link.rs",
        "fn main() { let _ = (consumer::Marker, fixture_helper::Marker); }",
    );

    // The second run exercises cached compiler-artifact messages.
    for _ in 0..2 {
        let output = Command::new(env!("CARGO_BIN_EXE_cargo-lihaaf"))
            .current_dir(root)
            .env("CARGO_TARGET_DIR", root.join("target"))
            .env("CARGO_BUILD_BUILD_DIR", root.join("build cache"))
            .env("CARGO_NET_OFFLINE", "true")
            .arg("lihaaf")
            .output()
            .unwrap();
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(output.status.success(), "{stderr}");
        assert!(stderr.contains("2 ok, 0 failed"), "{stderr}");
    }
}
