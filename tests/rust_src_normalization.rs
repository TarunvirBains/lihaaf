//! A diagnostic that points into the standard library names its source
//! file by the sysroot path when the toolchain has the `rust-src`
//! component, and by rustc's virtual `/rustc/<commit-hash>/` path when it
//! does not. Both must normalize to the same `$RUST/...` pointer, and the
//! commit hash — which changes with every toolchain — must never reach a
//! snapshot.
//!
//! The test compiles one probe with the real rustc twice: against the
//! toolchain's sysroot, and against a copy of the sysroot's layout that
//! leaves out `lib/rustlib/src` (so rustc cannot find `rust-src`). When
//! the toolchain itself has no `rust-src`, both runs see the virtual path;
//! CI installs the component so the test compares the two forms. Only
//! rustc runs here, so the test needs no `LIHAAF_RUN_CARGO_BUILD_TESTS`.

#![cfg(unix)]

use std::path::{Path, PathBuf};
use std::process::Command;

/// `vec![NotOrd].sort()`: "required by a bound" points into
/// `library/alloc/src/slice.rs`.
const PROBE: &str =
    "struct NotOrd;\nfn main() {\n    let mut v = vec![NotOrd, NotOrd];\n    v.sort();\n}\n";

fn rustc() -> Command {
    Command::new(std::env::var_os("RUSTC").unwrap_or_else(|| "rustc".into()))
}

fn rustc_output(args: &[&str]) -> String {
    let output = rustc().args(args).output().unwrap();
    assert!(output.status.success(), "{output:?}");
    String::from_utf8(output.stdout).unwrap()
}

/// The probe's diagnostics, with `--sysroot <sysroot>` when given.
fn probe_stderr(dir: &Path, sysroot: Option<&Path>) -> String {
    let source = dir.join("probe.rs");
    std::fs::write(&source, PROBE).unwrap();
    let mut cmd = rustc();
    if let Some(sysroot) = sysroot {
        cmd.arg("--sysroot").arg(sysroot);
    }
    let output = cmd
        .args(["--edition", "2021", "--crate-type=bin", "--emit=metadata"])
        .args(["--color", "never", "-o"])
        .arg(dir.join("probe"))
        .arg(&source)
        .output()
        .unwrap();
    assert!(!output.status.success(), "the probe must not compile");
    String::from_utf8(output.stderr).unwrap()
}

/// The `-->` line of the "required by a bound" note, normalized.
fn bound_pointer(normalized: &str) -> String {
    let mut lines = normalized.lines();
    lines
        .find(|line| line.starts_with("note: required by a bound in"))
        .and_then(|_| lines.next())
        .map(|line| line.trim_start().to_string())
        .unwrap_or_else(|| panic!("no bound note in:\n{normalized}"))
}

#[test]
fn std_source_paths_normalize_the_same_with_and_without_rust_src() {
    let sysroot = PathBuf::from(rustc_output(&["--print", "sysroot"]).trim());
    let verbose = rustc_output(&["-vV"]);
    let field = |key: &str| {
        verbose
            .lines()
            .find_map(|line| line.strip_prefix(key))
            .map(str::trim)
            .unwrap_or_default()
            .to_string()
    };
    let (host, hash) = (field("host:"), field("commit-hash:"));
    assert!(
        !hash.is_empty(),
        "an official toolchain reports its commit hash"
    );

    let tmp = tempfile::tempdir().unwrap();
    let ctx = lihaaf::NormalizationContext::new(tmp.path().to_path_buf(), sysroot.clone())
        .with_rust_commit_hash(&hash);
    let expected = "--> $RUST/lib/rustlib/src/rust/library/alloc/src/slice.rs";

    // A sysroot without `lib/rustlib/src`: rustc cannot find rust-src.
    let bare = tmp.path().join("bare-sysroot");
    let target_libs = bare.join("lib/rustlib");
    std::fs::create_dir_all(&target_libs).unwrap();
    std::os::unix::fs::symlink(
        sysroot.join("lib/rustlib").join(&host),
        target_libs.join(&host),
    )
    .unwrap();
    let without_src = probe_stderr(tmp.path(), Some(&bare));
    assert!(
        without_src.contains(&format!("/rustc/{hash}/library/alloc/src/slice.rs")),
        "rustc names an unreadable std source by its virtual path:\n{without_src}"
    );
    let normalized_without = lihaaf::normalize(&without_src, &ctx, tmp.path());
    assert!(
        !normalized_without.contains("/rustc/"),
        "{normalized_without}"
    );
    assert_eq!(bound_pointer(&normalized_without), expected);

    let has_rust_src = sysroot
        .join("lib/rustlib/src/rust/library/std/src/lib.rs")
        .is_file();
    let with_toolchain = probe_stderr(tmp.path(), None);
    let normalized_with = lihaaf::normalize(&with_toolchain, &ctx, tmp.path());
    assert_eq!(bound_pointer(&normalized_with), expected);
    if has_rust_src {
        assert!(
            with_toolchain.contains("lib/rustlib/src/rust/library/alloc/src/slice.rs"),
            "with rust-src, rustc names the source by its sysroot path:\n{with_toolchain}"
        );
    } else {
        eprintln!(
            "note: this toolchain has no rust-src component; both runs exercised the virtual path"
        );
    }
}
