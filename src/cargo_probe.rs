//! What Cargo resolves for a build of the host target, learned before any
//! suite builds: the compiler flags it applies to target crates and the
//! compiler it runs.
//!
//! ## Why a probe build
//!
//! Cargo reads target compiler flags from exactly one source — the first
//! that is set of `CARGO_ENCODED_RUSTFLAGS`, `RUSTFLAGS`, the matching
//! `target.<triple>.rustflags` / `target.<cfg>.rustflags` (joined), and
//! `build.rustflags` — and each configuration key may be an array or a
//! space-separated string. lihaaf must add `-C prefer-dynamic` to those
//! flags without dropping any, and stable Cargo has no command that prints
//! them (`cargo config get` and `cargo rustc --print` are unstable). But
//! Cargo tells every build script the flags it resolved for the package
//! (`CARGO_ENCODED_RUSTFLAGS`) and the compiler it runs (`RUSTC`). So
//! [`probe`] builds a dependency-free package for the host target whose
//! build script reports both, and reads them from Cargo's
//! `build-script-executed` message. Every suite build then passes exactly
//! those flags plus `-C prefer-dynamic` as `CARGO_ENCODED_RUSTFLAGS`, the
//! variable Cargo reads before every other source (see
//! [`SuiteRustflags`]).
//!
//! The probe runs once per session from the directory the suite builds
//! run from, where Cargo looks for its configuration, and without the
//! `RUSTC` lihaaf passes to its suite builds, so it also reports the
//! compiler plain `cargo` commands resolve there (see
//! [`CargoCompiler::warning`]). When that compiler cannot build the probe,
//! lihaaf builds it once more with its own compiler, which every suite
//! build uses anyway, and says that it could not compare the two.
//!
//! The probe is written for any toolchain that can build a suite: the 2018
//! edition, and only long-stable standard-library APIs.

use std::ffi::{OsStr, OsString};
use std::path::Path;
use std::process::Command;

use serde::Deserialize;

use crate::dylib::{self, BuildLayout};
use crate::error::{Error, Outcome};
use crate::managed_fs::ManagedDir;
use crate::toolchain::{self, RustcIdentity, Toolchain};

/// The probe package's name.
const PROBE_PACKAGE: &str = "lihaaf-cargo-probe";

/// The `cargo:rustc-env` key carrying the hex-encoded
/// `CARGO_ENCODED_RUSTFLAGS` the probe's build script saw.
const RUSTFLAGS_KEY: &str = "LIHAAF_PROBE_RUSTFLAGS";

/// The `cargo:rustc-env` key carrying the hex-encoded `RUSTC` the probe's
/// build script saw.
const RUSTC_KEY: &str = "LIHAAF_PROBE_RUSTC";

/// The probe's manifest. An empty `[workspace]` keeps Cargo from attaching
/// it to a workspace above it.
const PROBE_MANIFEST: &str = "[package]\nname = \"lihaaf-cargo-probe\"\nversion = \"0.0.0\"\n\
    edition = \"2018\"\npublish = false\nbuild = \"build.rs\"\n\n[lib]\npath = \"lib.rs\"\n\n\
    [workspace]\n";

/// The probe's build script: reports the flags and the compiler Cargo
/// resolved, hex-encoded so any byte survives the one-line `cargo:`
/// protocol. The single-colon form works with every supported Cargo. It
/// avoids inline format arguments and `OsStr::as_encoded_bytes`, which old
/// toolchains lack: a Unix value is reported byte for byte, any other only
/// when it is Unicode (lihaaf reads an empty report as none).
const PROBE_BUILD_SCRIPT: &str = r#"//! Reports the compiler flags and the compiler Cargo resolved to lihaaf.

use std::env;
use std::ffi::OsString;

fn main() {
    report("LIHAAF_PROBE_RUSTFLAGS", "CARGO_ENCODED_RUSTFLAGS");
    report("LIHAAF_PROBE_RUSTC", "RUSTC");
}

fn report(key: &str, variable: &str) {
    let bytes = match env::var_os(variable) {
        Some(value) => into_bytes(value),
        None => Vec::new(),
    };
    let mut hex = String::new();
    for byte in bytes {
        hex.push_str(&format!("{:02x}", byte));
    }
    println!("cargo:rustc-env={}={}", key, hex);
}

#[cfg(unix)]
fn into_bytes(value: OsString) -> Vec<u8> {
    use std::os::unix::ffi::OsStringExt;
    value.into_vec()
}

#[cfg(not(unix))]
fn into_bytes(value: OsString) -> Vec<u8> {
    value.into_string().map(String::into_bytes).unwrap_or_default()
}
"#;

/// The probe's library. Documented, and free of anything a caller's
/// `-D warnings` or `-D missing-docs` could reject.
const PROBE_LIB: &str = "//! Reports the compiler flags and the compiler Cargo resolves for a \
    build; lihaaf builds it before its own builds.\n";

/// What the probe learned.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CargoProbe {
    /// The target compiler flags Cargo resolved, separated by `\x1f` (the
    /// `CARGO_ENCODED_RUSTFLAGS` encoding); empty when there are none.
    pub(crate) rustflags: String,
    /// The compiler plain `cargo` commands resolve there.
    pub(crate) compiler: CargoCompiler,
}

/// The compiler Cargo resolves on its own, as far as the probe learned it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum CargoCompiler {
    /// Cargo named the compiler it runs.
    Named(OsString),
    /// Cargo ran the probe's build script but named no compiler there.
    Unnamed,
    /// The compiler Cargo resolves on its own could not build the probe,
    /// so lihaaf built it with its own compiler (`RUSTC`) instead and
    /// could not compare the two. `stderr` is that first build's output.
    Unbuildable {
        /// The first build's stderr.
        stderr: String,
    },
}

impl CargoCompiler {
    /// The warning a session prints about this compiler, or `None`: a
    /// named compiler that is not lihaaf's (see
    /// [`compiler_mismatch_warning`]), or a skipped comparison.
    pub(crate) fn warning(&self, toolchain: &Toolchain) -> Option<String> {
        match self {
            Self::Named(rustc) => compiler_mismatch_warning(toolchain, rustc),
            Self::Unnamed => None,
            Self::Unbuildable { stderr } => Some(format!(
                "The compiler Cargo resolves here on its own could not build lihaaf's probe of \
                 the compiler flags, so lihaaf built it with its own compiler (`{}`, passed as \
                 RUSTC, as every suite build is) and did not compare the two; plain `cargo` \
                 commands here may use another compiler. Cargo's output for the first build:\n{}",
                Path::new(&toolchain.rustc).display(),
                stderr.trim_end()
            )),
        }
    }
}

/// What one probe build reported.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Report {
    rustflags: String,
    rustc: Option<OsString>,
}

/// One probe build: its report, if any, and what to show when there is
/// none.
struct Attempt {
    report: Option<Report>,
    invocation: String,
    stderr: String,
}

/// Build the probe package in `<lihaaf_dir>/cargo-probe/`, from `cwd`, and
/// read what its build script reported. `lihaaf_dir` is the target
/// directory's `lihaaf/` directory; the probe directory, its files, and
/// its `target/` directory are opened through it without following a
/// symbolic link, so a link planted there cannot redirect the writes.
///
/// The probe is built for the host target with lihaaf's build directory
/// layout, so Cargo resolves the flags exactly as for a suite build. A
/// probe library that fails to compile under the caller's flags still
/// reports them: the build script runs first, and the suite build reports
/// that failure itself. The first build runs without lihaaf's `RUSTC`, so
/// Cargo resolves its compiler as a plain `cargo` command would; when that
/// build reports nothing, a second one runs with lihaaf's compiler
/// ([`CargoCompiler::Unbuildable`]).
///
/// # Errors
///
/// [`Outcome::DylibBuildFailed`] carrying the second build's invocation and
/// both builds' stderr when neither reports (Cargo could not run the build
/// script); [`Error::SubprocessSpawn`] when Cargo cannot be run;
/// [`Error::Io`] when the probe cannot be written.
pub(crate) fn probe(
    toolchain: &Toolchain,
    lihaaf_dir: &ManagedDir,
    cwd: &Path,
) -> Result<CargoProbe, Error> {
    let probe_name = OsStr::new("cargo-probe");
    let probe = lihaaf_dir.ensure_dir(probe_name).map_err(|e| {
        Error::io(
            e,
            "opening the probe directory",
            Some(lihaaf_dir.path().join(probe_name)),
        )
    })?;
    for (name, contents) in [
        ("Cargo.toml", PROBE_MANIFEST),
        ("build.rs", PROBE_BUILD_SCRIPT),
        ("lib.rs", PROBE_LIB),
    ] {
        let name = OsStr::new(name);
        let io = |e| {
            Error::io(
                e,
                "writing the probe package",
                Some(probe.path().join(name)),
            )
        };
        // Rewriting unchanged files would make Cargo rebuild the probe on
        // every session.
        if probe.read_file(name).map_err(io)?.as_deref() != Some(contents.as_bytes()) {
            probe
                .write_file_atomic(name, contents.as_bytes())
                .map_err(io)?;
        }
    }
    // Cargo's target directory for the probe must be a real directory
    // too; Cargo creates its contents.
    let target_name = OsStr::new("target");
    probe.ensure_dir(target_name).map_err(|e| {
        Error::io(
            e,
            "opening the probe's target directory",
            Some(probe.path().join(target_name)),
        )
    })?;
    let probe_dir = probe.path();
    // Deliberately not `toolchain.cargo_command()`: without lihaaf's
    // `RUSTC`, Cargo resolves its compiler as a plain `cargo` command would.
    let own = run_probe(
        toolchain,
        Command::new(&toolchain.cargo),
        &Path::new(&toolchain.cargo).display().to_string(),
        probe_dir,
        cwd,
    )?;
    if let Some(report) = own.report {
        return Ok(CargoProbe {
            rustflags: report.rustflags,
            compiler: report
                .rustc
                .map_or(CargoCompiler::Unnamed, CargoCompiler::Named),
        });
    }
    let retry = run_probe(
        toolchain,
        toolchain.cargo_command(),
        &toolchain.cargo_invocation_prefix(),
        probe_dir,
        cwd,
    )?;
    match retry.report {
        Some(report) => Ok(CargoProbe {
            rustflags: report.rustflags,
            compiler: CargoCompiler::Unbuildable { stderr: own.stderr },
        }),
        None => Err(Error::Session(Outcome::DylibBuildFailed {
            invocation: retry.invocation,
            stderr: format!(
                "{}\nWithout lihaaf's RUSTC ({}), the probe failed too:\n{}",
                retry.stderr.trim_end(),
                own.invocation,
                own.stderr
            ),
        })),
    }
}

/// Build the probe once with `cmd` (Cargo, with or without lihaaf's
/// `RUSTC`), shown as `program` in the invocation line.
fn run_probe(
    toolchain: &Toolchain,
    mut cmd: Command,
    program: &str,
    probe_dir: &Path,
    cwd: &Path,
) -> Result<Attempt, Error> {
    let manifest = probe_dir.join("Cargo.toml");
    let target_dir = probe_dir.join("target");
    let layout = BuildLayout::new(&target_dir, &toolchain.host);
    cmd.current_dir(cwd)
        .arg("build")
        .arg("--manifest-path")
        .arg(&manifest)
        .arg("--target-dir")
        .arg(&target_dir)
        .arg("--message-format=json");
    let (build_dir_env, target_arg) = dylib::apply_layout(&mut cmd, &layout);
    let output = cmd.output().map_err(|e| Error::SubprocessSpawn {
        program: Path::new(&toolchain.cargo).display().to_string(),
        source: e,
    })?;
    Ok(Attempt {
        report: parse_probe_messages(&String::from_utf8_lossy(&output.stdout)),
        invocation: format!(
            "{build_dir_env} {program} build --manifest-path {manifest:?} --target-dir \
             {target_dir:?} --message-format=json {target_arg} (lihaaf's probe of the compiler \
             flags and compiler Cargo resolves, run from {})",
            cwd.display()
        ),
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
    })
}

/// One Cargo JSON message, the parts the probe reads.
#[derive(Debug, Deserialize)]
struct Message {
    reason: String,
    #[serde(default)]
    package_id: String,
    /// `build-script-executed`: the `cargo:rustc-env` pairs.
    #[serde(default)]
    env: Vec<(String, String)>,
}

/// The probe's report in Cargo's `--message-format=json` stdout, or
/// `None` when its `build-script-executed` message is missing or
/// malformed.
fn parse_probe_messages(stdout: &str) -> Option<Report> {
    stdout.lines().find_map(|line| {
        let message: Message = serde_json::from_str(line).ok()?;
        if message.reason != "build-script-executed" || !message.package_id.contains(PROBE_PACKAGE)
        {
            return None;
        }
        let value = |key: &str| {
            message
                .env
                .iter()
                .find(|(name, _)| name == key)
                .and_then(|(_, hex)| unhex(hex))
        };
        let rustflags = String::from_utf8(value(RUSTFLAGS_KEY)?).ok()?;
        let rustc = value(RUSTC_KEY)
            .filter(|bytes| !bytes.is_empty())
            .and_then(os_string);
        Some(Report { rustflags, rustc })
    })
}

/// The compiler path the build script reported: its bytes on Unix,
/// Unicode elsewhere (see [`PROBE_BUILD_SCRIPT`]).
#[cfg(unix)]
fn os_string(bytes: Vec<u8>) -> Option<OsString> {
    use std::os::unix::ffi::OsStringExt;
    Some(OsString::from_vec(bytes))
}

/// The compiler path the build script reported: its bytes on Unix,
/// Unicode elsewhere (see [`PROBE_BUILD_SCRIPT`]).
#[cfg(not(unix))]
fn os_string(bytes: Vec<u8>) -> Option<OsString> {
    String::from_utf8(bytes).ok().map(OsString::from)
}

/// Decode lowercase or uppercase hex; `None` for anything else.
fn unhex(hex: &str) -> Option<Vec<u8>> {
    let digits = hex.as_bytes();
    if !digits.len().is_multiple_of(2) {
        return None;
    }
    let nibble = |digit: u8| (digit as char).to_digit(16).map(|value| value as u8);
    digits
        .chunks(2)
        .map(|pair| Some(nibble(pair[0])? << 4 | nibble(pair[1])?))
        .collect()
}

/// The compiler flags of every suite build: the flags Cargo resolved (see
/// [`probe`]) plus `-C prefer-dynamic`, passed as `CARGO_ENCODED_RUSTFLAGS`.
///
/// Cargo reads that variable before every other flag source, so the dylib
/// is built with exactly the caller's flags — from the environment or any
/// configuration form — and the one lihaaf needs: without it the dylib
/// would link the standard library statically and no fixture could use
/// it. `RUSTFLAGS` is removed from the build's environment; Cargo would
/// ignore it anyway.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SuiteRustflags {
    /// The `CARGO_ENCODED_RUSTFLAGS` value.
    encoded: String,
}

impl SuiteRustflags {
    /// The flags for `resolved`, the `\x1f`-separated flags Cargo resolved.
    pub(crate) fn new(resolved: &str) -> Self {
        Self {
            encoded: if resolved.is_empty() {
                "-C\x1fprefer-dynamic".to_string()
            } else {
                format!("{resolved}\x1f-C\x1fprefer-dynamic")
            },
        }
    }

    /// Set the flags on `cmd` (a suite build) and return the
    /// `CARGO_ENCODED_RUSTFLAGS=$'...'` fragment for the copy-pasteable
    /// invocation line (see [`ansi_c_quoted`]).
    pub(crate) fn apply(&self, cmd: &mut Command) -> String {
        cmd.env("CARGO_ENCODED_RUSTFLAGS", &self.encoded);
        cmd.env_remove("RUSTFLAGS");
        format!("CARGO_ENCODED_RUSTFLAGS={}", ansi_c_quoted(&self.encoded))
    }
}

/// `value` as a shell ANSI-C quoted string (`$'...'`, understood by bash,
/// zsh, and ksh), so an invocation line that sets
/// `CARGO_ENCODED_RUSTFLAGS` can be pasted as is: its `\x1f` separators —
/// and any other control character — become `\xHH` escapes, a backslash
/// becomes `\\`, and a single quote becomes `\'`. Everything else stays
/// as written.
fn ansi_c_quoted(value: &str) -> String {
    let mut quoted = String::with_capacity(value.len() + 3);
    quoted.push_str("$'");
    for c in value.chars() {
        match c {
            '\\' => quoted.push_str("\\\\"),
            '\'' => quoted.push_str("\\'"),
            c if c.is_ascii_control() => quoted.push_str(&format!("\\x{:02x}", u32::from(c))),
            c => quoted.push(c),
        }
    }
    quoted.push('\'');
    quoted
}

/// The warning a session prints when the compiler Cargo resolves on its
/// own (`cargo_rustc`, from [`probe`]) is not the compiler lihaaf runs,
/// or `None`.
///
/// Compilers are compared by `rustc --version --verbose` identity —
/// release, host, and commit hash — not by path: a rustup proxy and the
/// toolchain binary it runs are one compiler. lihaaf passes its compiler
/// to its own Cargo builds as `RUSTC`, so the dylib and the fixtures still
/// share one compiler; the warning says that plain `cargo` commands there
/// use another, typically through a `build.rustc` setting, and how to make
/// them agree.
fn compiler_mismatch_warning(toolchain: &Toolchain, cargo_rustc: &OsStr) -> Option<String> {
    let lihaaf = RustcIdentity {
        release_line: toolchain.release_line.clone(),
        release: toolchain.release.clone(),
        host: toolchain.host.clone(),
        commit_hash: toolchain.commit_hash.clone(),
    };
    let described = |identity: Result<RustcIdentity, Error>| match identity {
        Ok(identity) => identity.release_line,
        Err(error) => format!("not identifiable: {error}"),
    };
    let cargo_identity = toolchain::identify(cargo_rustc);
    if cargo_identity
        .as_ref()
        .is_ok_and(|identity| identity.same_compiler(&lihaaf))
    {
        return None;
    }
    Some(format!(
        "Cargo resolves its compiler here to `{}` ({}), but lihaaf runs `{}` ({}). lihaaf \
         passes its compiler to its own Cargo builds as RUSTC, so the dylib and the fixtures \
         share one compiler, but plain `cargo` commands here use the other (a `build.rustc` \
         setting, say). Set RUSTC to the compiler both should use.",
        Path::new(cargo_rustc).display(),
        described(cargo_identity),
        Path::new(&toolchain.rustc).display(),
        lihaaf.release_line,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hex(bytes: &[u8]) -> String {
        bytes.iter().map(|byte| format!("{byte:02x}")).collect()
    }

    fn script_message(package: &str, rustflags: &str, rustc: &str) -> String {
        serde_json::json!({
            "reason": "build-script-executed",
            "package_id": format!("path+file:///p/{package}#{package}@0.0.0"),
            "linked_libs": [],
            "linked_paths": [],
            "cfgs": [],
            "env": [
                [RUSTFLAGS_KEY, hex(rustflags.as_bytes())],
                [RUSTC_KEY, hex(rustc.as_bytes())],
            ],
            "out_dir": "/p/out",
        })
        .to_string()
    }

    #[test]
    fn the_report_comes_from_the_probes_build_script_message() {
        let stdout = [
            script_message("other", "--cfg\x1fwrong", "/wrong/rustc"),
            "not json".to_string(),
            script_message(
                PROBE_PACKAGE,
                "--cfg\x1fa b\x1f-D\x1fwarnings",
                "/t/bin/rustc",
            ),
        ]
        .join("\n");
        assert_eq!(
            parse_probe_messages(&stdout),
            Some(Report {
                rustflags: "--cfg\x1fa b\x1f-D\x1fwarnings".to_string(),
                rustc: Some(OsString::from("/t/bin/rustc")),
            })
        );
        assert_eq!(
            parse_probe_messages(&script_message(PROBE_PACKAGE, "", "")),
            Some(Report {
                rustflags: String::new(),
                rustc: None,
            })
        );
        assert_eq!(parse_probe_messages(&script_message("other", "", "")), None);
        assert_eq!(parse_probe_messages(""), None);
        assert_eq!(unhex("2d43"), Some(b"-C".to_vec()));
        assert_eq!(unhex("2D4"), None);
        assert_eq!(unhex("zz"), None);
    }

    #[test]
    fn suite_builds_get_the_resolved_flags_and_prefer_dynamic_only() {
        let mut cmd = Command::new("cargo");
        cmd.env("RUSTFLAGS", "--cfg from_the_caller");
        let fragment = SuiteRustflags::new("--cfg\x1fx").apply(&mut cmd);
        let envs: Vec<_> = cmd.get_envs().collect();
        assert!(
            envs.contains(&(
                OsStr::new("CARGO_ENCODED_RUSTFLAGS"),
                Some(OsStr::new("--cfg\x1fx\x1f-C\x1fprefer-dynamic"))
            )),
            "{envs:?}"
        );
        assert!(
            envs.contains(&(OsStr::new("RUSTFLAGS"), None)),
            "RUSTFLAGS is removed: {envs:?}"
        );
        assert_eq!(
            fragment,
            "CARGO_ENCODED_RUSTFLAGS=$'--cfg\\x1fx\\x1f-C\\x1fprefer-dynamic'"
        );
        assert_eq!(
            SuiteRustflags::new("").encoded,
            "-C\x1fprefer-dynamic".to_string()
        );
    }

    /// The invocation line's flags fragment quotes every byte a shell would
    /// otherwise misread, and pasting it sets exactly the flags the build
    /// got.
    #[test]
    fn the_rustflags_fragment_is_ansi_c_quoted() {
        assert_eq!(
            ansi_c_quoted("--cfg\x1fab\x1f-L\x1fC:\\dir\x1f--cfg\x1fit's\x1fé\ttab"),
            "$'--cfg\\x1fab\\x1f-L\\x1fC:\\\\dir\\x1f--cfg\\x1fit\\'s\\x1fé\\x09tab'"
        );
        assert_eq!(ansi_c_quoted(""), "$''");
    }

    /// Pasting the fragment into bash sets `CARGO_ENCODED_RUSTFLAGS` to the
    /// value the build got, byte for byte.
    #[cfg(unix)]
    #[test]
    fn the_rustflags_fragment_pastes_into_bash() {
        let flags = SuiteRustflags::new("--cfg\x1fab\x1f-L\x1fC:\\dir\x1f--cfg\x1fit's\x1fé\ttab");
        let fragment = flags.apply(&mut Command::new("cargo"));
        let output = Command::new("bash")
            .arg("-c")
            .arg(format!(
                "{fragment}; printf '%s' \"$CARGO_ENCODED_RUSTFLAGS\""
            ))
            .env_remove("CARGO_ENCODED_RUSTFLAGS")
            .output()
            .expect("bash runs");
        assert!(output.status.success(), "{output:?}");
        assert_eq!(String::from_utf8(output.stdout).unwrap(), flags.encoded);
    }

    /// The probe reports the flags Cargo resolves from every configuration
    /// form — arrays and strings, `build` and `target` tables — even when
    /// they reject undocumented code. Runs Cargo from directories holding
    /// each configuration.
    #[test]
    fn the_probe_reports_the_flags_cargo_resolves() {
        let toolchain = crate::toolchain::capture().expect("rustc and cargo are on PATH");
        let tmp = tempfile::tempdir().unwrap();
        let lihaaf_dir = tmp.path().join("lihaaf");
        std::fs::create_dir_all(&lihaaf_dir).unwrap();
        let lihaaf_dir = ManagedDir::open_root(&lihaaf_dir).unwrap();
        let host = &toolchain.host;
        let cases = [
            ("", ""),
            (
                "[build]\nrustflags = \"--cfg a1 --cfg a2\"\n",
                "--cfg\x1fa1\x1f--cfg\x1fa2",
            ),
            ("[build]\nrustflags = [\"--cfg\", \"b1\"]\n", "--cfg\x1fb1"),
            (
                &format!(
                    "[build]\nrustflags = [\"--cfg\", \"ignored\"]\n[target.{host}]\nrustflags = \
                     \"--cfg t1\"\n"
                ),
                "--cfg\x1ft1",
            ),
            (
                &format!("[target.{host}]\nrustflags = [\"--cfg\", \"t2\"]\n"),
                "--cfg\x1ft2",
            ),
            (
                "[target.'cfg(all())']\nrustflags = \"--cfg c1\"\n",
                "--cfg\x1fc1",
            ),
            (
                "[target.'cfg(all())']\nrustflags = [\"--cfg\", \"c2\"]\n",
                "--cfg\x1fc2",
            ),
            (
                "[build]\nrustflags = [\"--cfg\", \"x\", \"-D\", \"missing-docs\"]\n",
                "--cfg\x1fx\x1f-D\x1fmissing-docs",
            ),
        ];
        for (index, (config, expected)) in cases.iter().enumerate() {
            let cwd = tmp.path().join(format!("cwd-{index}"));
            std::fs::create_dir_all(cwd.join(".cargo")).unwrap();
            std::fs::write(cwd.join(".cargo/config.toml"), config).unwrap();
            let report = probe(&toolchain, &lihaaf_dir, &cwd).unwrap();
            assert_eq!(report.rustflags, *expected, "{config}");
            assert!(
                matches!(report.compiler, CargoCompiler::Named(_)),
                "{config}: {:?}",
                report.compiler
            );
        }
    }

    /// Cargo's own compiler is compared with lihaaf's by identity, not by
    /// path, and a different one is named in a warning.
    #[cfg(unix)]
    #[test]
    fn a_different_cargo_compiler_is_reported_by_identity() {
        use std::os::unix::fs::PermissionsExt;

        let toolchain = crate::toolchain::capture().expect("rustc is on PATH");
        assert_eq!(
            CargoCompiler::Named(toolchain.rustc.clone()).warning(&toolchain),
            None,
            "lihaaf's own compiler matches itself"
        );
        assert_eq!(CargoCompiler::Unnamed.warning(&toolchain), None);

        let tmp = tempfile::tempdir().unwrap();
        let other = tmp.path().join("other-rustc");
        std::fs::write(
            &other,
            "#!/bin/sh\nprintf 'rustc 0.0.1 (other 2000-01-01)\\nhost: other-host\\n\
             release: 0.0.1\\ncommit-hash: 1111111111111111111111111111111111111111\\n'\n",
        )
        .unwrap();
        std::fs::set_permissions(&other, std::fs::Permissions::from_mode(0o755)).unwrap();
        let warning = CargoCompiler::Named(other.into_os_string())
            .warning(&toolchain)
            .unwrap();
        assert!(
            warning.contains("rustc 0.0.1 (other 2000-01-01)")
                && warning.contains(&toolchain.release_line)
                && warning.contains("Set RUSTC"),
            "{warning}"
        );
    }

    /// When Cargo's own compiler could not build the probe, the warning
    /// says the comparison was skipped and keeps Cargo's output.
    #[test]
    fn an_unbuildable_cargo_compiler_skips_the_comparison_out_loud() {
        let toolchain = Toolchain::for_tests();
        let warning = CargoCompiler::Unbuildable {
            stderr: "error: could not execute process `broken -vV`\n".to_string(),
        }
        .warning(&toolchain)
        .unwrap();
        assert!(
            warning.starts_with(
                "The compiler Cargo resolves here on its own could not build lihaaf's probe"
            ),
            "{warning}"
        );
        assert!(warning.contains("did not compare the two"), "{warning}");
        assert!(
            warning.ends_with("first build:\nerror: could not execute process `broken -vV`"),
            "{warning}"
        );
    }
}
