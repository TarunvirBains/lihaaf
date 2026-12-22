//! `--bless` and `LIHAAF_OVERWRITE=1` record only rustc output that is an
//! account of a fixture's source. Output lihaaf cannot use — malformed or
//! blank, from a compiler that did not finish or that contradicts itself,
//! past the size ceiling, showing a broken environment, or rustc refusing
//! the crate name it takes from the fixture's file name — is never written
//! over an existing snapshot nor into a missing one, by either mechanism.
//! Fixtures whose file names are no crate names compile as themselves.
//!
//! A `rustc` wrapper placed first on `PATH` runs the real compiler for
//! Cargo's builds and scripts each fixture's run by the fixture's name.
//! With `RUSTC` unset, `lihaaf::run` runs `rustc` from the process `PATH`
//! and hands the same program to Cargo. This test sets the process
//! environment (`PATH`, `LIHAAF_OVERWRITE`); it is the only test in this
//! binary, so no other test can observe it. Like the other end-to-end
//! tests it runs only when `LIHAAF_RUN_CARGO_BUILD_TESTS` is set.

#![cfg(unix)]

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;

fn write(root: &Path, name: &str, contents: &str) {
    let path = root.join(name);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, contents).unwrap();
}

/// One rustc JSON diagnostic line.
fn diagnostic(level: &str, message: &str, spans: bool) -> String {
    rendered_as(level, message, spans, &format!("{level}: {message}\\n"))
}

/// [`diagnostic`] with the rendered text (JSON-escaped) given.
fn rendered_as(level: &str, message: &str, spans: bool, rendered: &str) -> String {
    let span = if spans { "[{}]" } else { "[]" };
    format!(
        "{{\"$message_type\":\"diagnostic\",\"message\":\"{message}\",\"code\":null,\
         \"level\":\"{level}\",\"spans\":{span},\"children\":[],\
         \"rendered\":\"{rendered}\"}}\n"
    )
}

/// The verdict label and snapshot bytes the run left for `fixture`.
fn outcome(report: &lihaaf::Report, root: &Path, fixture: &str) -> (String, Option<String>) {
    let verdict = report
        .results
        .iter()
        .find(|result| result.relative_path == format!("fixtures/{fixture}.rs"))
        .unwrap_or_else(|| panic!("no result for {fixture}: {:?}", report.results))
        .verdict
        .label()
        .to_string();
    let snapshot = fs::read_to_string(root.join(format!("fixtures/{fixture}.stderr"))).ok();
    (verdict, snapshot)
}

#[test]
fn blessing_records_only_output_that_describes_the_fixture() {
    if std::env::var_os("LIHAAF_RUN_CARGO_BUILD_TESTS").is_none() {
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
fixture_dirs = ["fixtures/compile_fail", "fixtures/compile_pass"]
"#,
    );
    write(root, "src/lib.rs", "pub struct Marker;");

    let sysroot = Command::new("rustc")
        .args(["--print", "sysroot"])
        .output()
        .unwrap();
    assert!(sysroot.status.success());
    let real_rustc =
        PathBuf::from(String::from_utf8(sysroot.stdout).unwrap().trim()).join("bin/rustc");
    let bin = root.join("fake-bin");
    write(
        root,
        "fake-bin/genuine.json",
        &format!(
            "{}{}",
            diagnostic("error", "the fixture's own error", true),
            diagnostic("error", "aborting due to 1 previous error", false)
        ),
    );
    write(
        root,
        "fake-bin/ice.json",
        &diagnostic("error: internal compiler error", "unexpected panic", false),
    );
    write(
        root,
        "fake-bin/summary.json",
        &diagnostic("error", "aborting due to 1 previous error", false),
    );
    // An error whose rendered text is blank: it would add nothing to what
    // a snapshot is compared with.
    write(
        root,
        "fake-bin/blank.json",
        &format!(
            "{}{}",
            rendered_as("error", "the fixture's own error", true, "  \\n"),
            diagnostic("error", "aborting due to 1 previous error", false)
        ),
    );
    write(
        root,
        "fake-bin/rustc",
        "#!/bin/sh\n\
             out=\n\
             for arg in \"$@\"; do\n\
               case \"$arg\" in\n\
                 -o*) out=\"${arg#-o}\" ;;\n\
                 */fixtures/compile_fail/genuine_*) cat \"$LIHAAF_TEST_DIR/fake-bin/genuine.json\" >&2; exit 1 ;;\n\
                 */fixtures/compile_fail/malformed_*) echo '{not json' >&2; cat \"$LIHAAF_TEST_DIR/fake-bin/genuine.json\" >&2; exit 1 ;;\n\
                 */fixtures/compile_fail/ice_*) cat \"$LIHAAF_TEST_DIR/fake-bin/genuine.json\" \"$LIHAAF_TEST_DIR/fake-bin/ice.json\" >&2; exit 1 ;;\n\
                 */fixtures/compile_fail/huge_*) yes 'a line of output' | head -n 100001 >&2; cat \"$LIHAAF_TEST_DIR/fake-bin/genuine.json\" >&2; exit 1 ;;\n\
                 */fixtures/compile_fail/blank_*) cat \"$LIHAAF_TEST_DIR/fake-bin/blank.json\" >&2; exit 1 ;;\n\
                 */fixtures/compile_fail/summary_*) cat \"$LIHAAF_TEST_DIR/fake-bin/summary.json\" >&2; exit 1 ;;\n\
                 */fixtures/compile_pass/summary_success.rs) cat \"$LIHAAF_TEST_DIR/fake-bin/summary.json\" >&2; printf binary > \"$out\"; exit 0 ;;\n\
                 */fixtures/compile_pass/no_binary.rs) exit 0 ;;\n\
               esac\n\
             done\n\
             exec \"$LIHAAF_TEST_REAL_RUSTC\" \"$@\"\n",
    );
    fs::set_permissions(bin.join("rustc"), fs::Permissions::from_mode(0o755)).unwrap();
    let mut path = std::ffi::OsString::from(&bin);
    path.push(":");
    path.push(std::env::var_os("PATH").unwrap_or_default());
    // SAFETY: this binary holds exactly one test, which runs on one
    // thread; no other thread reads or writes the environment while these
    // variables change.
    unsafe {
        std::env::set_var("PATH", &path);
        // Neither may name a compiler, or lihaaf would run it instead of
        // the wrapper on `PATH`.
        std::env::remove_var("RUSTC");
        std::env::remove_var("CARGO_BUILD_RUSTC");
        std::env::set_var("CARGO_TARGET_DIR", root.join("target"));
        std::env::set_var("CARGO_NET_OFFLINE", "true");
        // The wrapper's payloads and the real compiler, passed to it
        // through the environment rather than written into the script.
        std::env::set_var("LIHAAF_TEST_DIR", root);
        std::env::set_var("LIHAAF_TEST_REAL_RUSTC", &real_rustc);
        std::env::remove_var("LIHAAF_OVERWRITE");
    }

    const STALE: &str = "error: recorded earlier\n";
    let unusable = [
        ("malformed", "MALFORMED_DIAGNOSTIC"),
        ("blank", "MALFORMED_DIAGNOSTIC"),
        ("ice", "WORKER_CRASHED"),
        ("huge", "SNAPSHOT_DIFF_TOO_LARGE"),
        // The real compiler: `mentions.name_*.rs` only mentions
        // `crate_name`, so lihaaf names its crate, and its passing body
        // passes. It used to meet rustc's refusal of the file name
        // (`WORKER_CRASHED`). Nothing is blessed either way.
        ("mentions.name", "EXPECTED_FAIL_BUT_PASSED"),
    ];
    // Fixtures the real compiler runs (the wrapper passes them through),
    // under file names that are no crate names.
    const TYPE_ERROR: &str = "fn main() {\n    let _: u8 = consumer::Marker;\n}\n";
    const PASSING: &str = "fn main() {\n    let _ = consumer::Marker;\n}\n";
    for mechanism in ["--bless", "LIHAAF_OVERWRITE=1"] {
        // Fresh fixtures and snapshots for this mechanism.
        let fixtures = root.join("fixtures");
        if fixtures.exists() {
            fs::remove_dir_all(&fixtures).unwrap();
        }
        for kind in [
            "genuine",
            "malformed",
            "blank",
            "ice",
            "huge",
            "summary",
            "real.dotted",
            "mentions.name",
        ] {
            let body = match kind {
                "real.dotted" => TYPE_ERROR,
                "mentions.name" => {
                    "// crate_name is mentioned, but no attribute sets it.\n\
                                    fn main() {}\n"
                }
                _ => "fn main() {}\n",
            };
            for state in ["existing", "missing"] {
                write(
                    root,
                    &format!("fixtures/compile_fail/{kind}_{state}.rs"),
                    body,
                );
            }
            write(
                root,
                &format!("fixtures/compile_fail/{kind}_existing.stderr"),
                STALE,
            );
        }
        write(root, "fixtures/compile_pass/no_binary.rs", "fn main() {}\n");
        write(
            root,
            "fixtures/compile_pass/summary_success.rs",
            "fn main() {}\n",
        );
        for name in ["real.dotted", "spaced name", "-leading"] {
            write(root, &format!("fixtures/compile_pass/{name}.rs"), PASSING);
        }
        write(
            root,
            "fixtures/compile_pass/attributed.name.rs",
            &format!("#![crate_name = \"attributed\"]\n{PASSING}"),
        );
        write(
            root,
            "fixtures/compile_pass/mentions.name.rs",
            &format!("// crate_name is mentioned, but no attribute sets it.\n{PASSING}"),
        );

        let run = |filters: &[&str]| {
            let mut argv = vec![
                "cargo-lihaaf".to_string(),
                "--manifest-path".to_string(),
                root.join("Cargo.toml").to_string_lossy().into_owned(),
                "-j".to_string(),
                "1".to_string(),
                "--quiet".to_string(),
            ];
            for filter in filters {
                argv.push("--filter".to_string());
                argv.push((*filter).to_string());
            }
            if mechanism == "--bless" {
                argv.push("--bless".to_string());
            }
            lihaaf::run(lihaaf::cli::parse_from(argv).unwrap())
        };
        // SAFETY: as above.
        unsafe {
            if mechanism == "--bless" {
                std::env::remove_var("LIHAAF_OVERWRITE");
            } else {
                std::env::set_var("LIHAAF_OVERWRITE", "1");
            }
        }

        let report = run(&[
            "genuine_",
            "malformed_",
            "blank_",
            "ice_",
            "huge_",
            "no_binary",
            "summary_success",
            "real.dotted",
            "mentions.name",
            "spaced name",
            "leading",
            "attributed.name",
        ])
        .unwrap_or_else(|error| panic!("{mechanism}: {error}"));
        // Genuine diagnostics are blessed, from an existing snapshot and a
        // missing one alike.
        for state in ["existing", "missing"] {
            let (verdict, snapshot) =
                outcome(&report, root, &format!("compile_fail/genuine_{state}"));
            assert_eq!(verdict, "BLESSED", "{mechanism} genuine_{state}");
            assert_eq!(
                snapshot.as_deref(),
                Some("error: the fixture's own error\nerror: aborting due to 1 previous error\n"),
                "{mechanism} genuine_{state}"
            );
            // A file name that is no crate name: the real compiler's error
            // about the fixture's body is blessed, not its refusal of the
            // name.
            let (verdict, snapshot) =
                outcome(&report, root, &format!("compile_fail/real.dotted_{state}"));
            assert_eq!(verdict, "BLESSED", "{mechanism} real.dotted_{state}");
            let snapshot = snapshot.unwrap_or_default();
            assert!(
                snapshot.contains("mismatched types") && !snapshot.contains("crate name"),
                "{mechanism} real.dotted_{state}: {snapshot}"
            );
        }
        for name in [
            "real.dotted",
            "spaced name",
            "-leading",
            "attributed.name",
            "mentions.name",
        ] {
            let (verdict, _) = outcome(&report, root, &format!("compile_pass/{name}"));
            assert_eq!(verdict, "OK", "{mechanism} {name}");
        }
        let (verdict, _) = outcome(&report, root, "compile_pass/summary_success");
        assert_eq!(verdict, "WORKER_CRASHED", "{mechanism} summary_success");
        for (kind, expected) in unusable {
            let (verdict, snapshot) =
                outcome(&report, root, &format!("compile_fail/{kind}_existing"));
            assert_eq!(verdict, expected, "{mechanism} {kind}_existing");
            assert_eq!(
                snapshot.as_deref(),
                Some(STALE),
                "{mechanism} {kind}_existing"
            );
            let (verdict, snapshot) =
                outcome(&report, root, &format!("compile_fail/{kind}_missing"));
            assert_eq!(verdict, expected, "{mechanism} {kind}_missing");
            assert_eq!(snapshot, None, "{mechanism} {kind}_missing");
        }
        let (verdict, _) = outcome(&report, root, "compile_pass/no_binary");
        assert_eq!(verdict, "WORKER_CRASHED", "{mechanism} no_binary");
        assert_eq!(report.exit_code(), lihaaf::ExitCode::MalformedDiagnostic);

        // An environment failure stops the session before anything is
        // compared or blessed, whichever snapshot state it meets.
        for state in ["existing", "missing"] {
            let error = run(&[&format!("summary_{state}")])
                .expect_err("only rustc's closing summary is an environment failure");
            assert_eq!(
                error.exit_code(),
                lihaaf::ExitCode::CrateLoadFailed,
                "{mechanism} summary_{state}"
            );
        }
        assert_eq!(
            fs::read_to_string(root.join("fixtures/compile_fail/summary_existing.stderr")).unwrap(),
            STALE
        );
        assert!(
            !root
                .join("fixtures/compile_fail/summary_missing.stderr")
                .exists()
        );
    }
}
