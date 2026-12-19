//! A compat run reaches its inner lihaaf session's fixtures.
//!
//! The compat driver writes the converted trybuild fixtures where the
//! inner session — whose crate root is the staged overlay package — can
//! discover them. Discovery accepts fixture directories only inside the
//! crate root, and the converted tree used to sit beside the overlay
//! (`<crate>/target/lihaaf-compat-converted/`), so every inner session
//! stopped with `CONFIG_INVALID` ("zero existing directories") and the
//! report counted no lihaaf verdicts at all.
//!
//! Runs a real compat session (the baseline step is a no-op command, so
//! no trybuild install is needed); like the other end-to-end tests it
//! runs only when `LIHAAF_RUN_CARGO_BUILD_TESTS` is set.

use std::fs;
use std::path::Path;
use std::process::Command;

fn write(root: &Path, name: &str, contents: &str) {
    let path = root.join(name);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, contents).unwrap();
}

fn git(root: &Path, args: &[&str]) {
    let status = Command::new("git")
        .current_dir(root)
        .args([
            "-c",
            "user.email=lihaaf@example.invalid",
            "-c",
            "user.name=lihaaf",
        ])
        .args(args)
        .status()
        .unwrap();
    assert!(status.success(), "git {args:?}");
}

#[test]
fn compat_inner_session_runs_the_converted_fixtures() {
    if std::env::var_os("LIHAAF_RUN_CARGO_BUILD_TESTS").is_none() {
        return;
    }

    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    write(
        root,
        "Cargo.toml",
        "[package]\nname = \"compatprobe\"\nversion = \"0.0.0\"\nedition = \"2021\"\n",
    );
    write(root, "src/lib.rs", "pub struct Marker;\n");
    write(
        root,
        "tests/trybuild.rs",
        "#[test]\nfn ui() {\n    let t = trybuild::TestCases::new();\n    \
         t.compile_fail(\"tests/ui/*.rs\");\n    t.pass(\"tests/pass/*.rs\");\n}\n",
    );
    // No snapshot: the inner session reports SNAPSHOT_MISSING, a failing
    // verdict, which is enough to show the fixture ran.
    write(
        root,
        "tests/ui/mismatch.rs",
        "fn main() { let _: u8 = compatprobe::Marker; }\n",
    );
    write(
        root,
        "tests/pass/uses_marker.rs",
        "fn main() { let _ = compatprobe::Marker; }\n",
    );
    write(root, ".gitignore", "target/\n");
    git(root, &["init", "-q"]);
    git(root, &["add", "-A"]);
    git(root, &["commit", "-q", "-m", "fixture crate"]);

    let report = root.join("target/compat-report.json");
    let output = Command::new(env!("CARGO_BIN_EXE_cargo-lihaaf"))
        .current_dir(root)
        .env("CARGO_NET_OFFLINE", "true")
        .env_remove("CARGO_TARGET_DIR")
        .args(["lihaaf", "--compat", "--compat-root"])
        .arg(root)
        .arg("--compat-report")
        .arg(&report)
        // The baseline (`cargo test` with trybuild) is not under test.
        .args(["--compat-cargo-test-argv", r#"["true"]"#])
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{stderr}");

    let envelope: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&report).unwrap()).unwrap();
    let lihaaf = &envelope["results"]["lihaaf"];
    let errors = &envelope["errors"];
    assert_eq!(
        (lihaaf["pass"].as_u64(), lihaaf["fail"].as_u64()),
        (Some(1), Some(1)),
        "both converted fixtures ran: {lihaaf}\nerrors: {errors}\n{stderr}"
    );
    assert_ne!(lihaaf["exit_code"].as_i64(), Some(64), "{errors}");
    assert_eq!(
        errors.as_array().map(Vec::len),
        Some(0),
        "no inner-session failure: {errors}"
    );
}
