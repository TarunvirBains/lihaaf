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
//! [`CargoCompiler::warning`]). The flags Cargo resolves can depend on the
//! compiler — a `target.'cfg(...)'.rustflags` table matches against the
//! compiler's target configuration — so when that compiler is not lihaaf's
//! (compared by `rustc -vV` identity), cannot build the probe, or is not
//! named, lihaaf builds the probe once more with its own compiler, which
//! every suite build uses, and takes the flags from that build.
//!
//! Only the probe's own report counts: a `build-script-executed` message
//! of the package `lihaaf-cargo-probe` in the probe's directory, whose
//! values must be well formed.
//!
//! The probe is written for any toolchain that can build a suite: the 2018
//! edition, and only long-stable standard-library APIs.

use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::process::Command;

use serde::Deserialize;

use crate::dylib::{self, BuildLayout};
use crate::error::{Error, Outcome};
use crate::managed_fs::ManagedDir;
use crate::toolchain::{self, RustcIdentity, Toolchain};

/// The probe package's name.
const PROBE_PACKAGE: &str = "lihaaf-cargo-probe";

/// The name of the probe package's directory in the target directory's
/// `lihaaf/` directory.
pub(crate) const PROBE_DIR_NAME: &str = "cargo-probe";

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
    /// The target compiler flags Cargo resolves for a build with lihaaf's
    /// compiler, separated by `\x1f` (the `CARGO_ENCODED_RUSTFLAGS`
    /// encoding); empty when there are none.
    pub(crate) rustflags: String,
    /// The compiler plain `cargo` commands resolve there, compared with
    /// lihaaf's.
    pub(crate) compiler: CargoCompiler,
}

/// The compiler Cargo resolves on its own, compared with lihaaf's.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum CargoCompiler {
    /// Cargo resolves the compiler lihaaf runs: the same `rustc -vV`
    /// release, host, and commit hash.
    Same,
    /// Cargo resolves another compiler (or one that cannot report its
    /// identity). The flags Cargo resolves can depend on the compiler — a
    /// `target.'cfg(...)'.rustflags` table matches against its target
    /// configuration — so lihaaf resolved them again with its own
    /// compiler, which every suite build uses.
    Differs {
        /// The compiler Cargo named.
        rustc: OsString,
        /// Its `rustc -vV` release line, or why it has none.
        described: String,
    },
    /// Cargo ran the probe's build script but named no compiler there (a
    /// compiler path that is not Unicode, off Unix), so lihaaf could not
    /// compare; it resolved the flags with its own compiler.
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
    /// The warning a session prints about this compiler, or `None` when
    /// Cargo resolves lihaaf's.
    pub(crate) fn warning(&self, toolchain: &Toolchain) -> Option<String> {
        let own = Path::new(&toolchain.rustc).display();
        match self {
            Self::Same => None,
            Self::Differs { rustc, described } => Some(format!(
                "Cargo resolves its compiler here to `{}` ({described}), but lihaaf runs `{own}` \
                 ({}). lihaaf passes its compiler to its own Cargo builds as RUSTC and resolved \
                 the compiler flags for it, so the dylib and the fixtures share one compiler, but \
                 plain `cargo` commands here use the other (a `build.rustc` setting, say). Set \
                 RUSTC to the compiler both should use.",
                Path::new(rustc).display(),
                toolchain.release_line,
            )),
            Self::Unnamed => Some(format!(
                "Cargo did not name the compiler it resolves here, so lihaaf could not compare it \
                 with its own (`{own}`); it resolved the compiler flags for its own compiler, which \
                 every suite build uses (passed as RUSTC)."
            )),
            Self::Unbuildable { stderr } => Some(format!(
                "The compiler Cargo resolves here on its own could not build lihaaf's probe of \
                 the compiler flags, so lihaaf built it with its own compiler (`{own}`, passed as \
                 RUSTC, as every suite build is) and did not compare the two; plain `cargo` \
                 commands here may use another compiler. Cargo's output for the first build:\n{}",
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

/// Build the probe package in `<lihaaf_dir>/cargo-probe/`, from the
/// session's directory ([`Toolchain::cwd`]), and read what its build
/// script reported. `lihaaf_dir` is the target directory's `lihaaf/`
/// directory; the probe directory, its files, and its `target/` directory
/// are opened through it without following a symbolic link, so a link
/// planted there cannot redirect the writes, and the probe directory is
/// written into only as lihaaf's own (it holds lihaaf's marker; see
/// [`crate::managed_fs::OwnedDir`]).
///
/// The probe is built for the host target with lihaaf's build directory
/// layout, so Cargo resolves the flags exactly as for a suite build. A
/// probe library that fails to compile under the caller's flags still
/// reports them: the build script runs first, and the suite build reports
/// that failure itself.
///
/// The first build runs without lihaaf's `RUSTC`, so Cargo resolves its
/// compiler as a plain `cargo` command would, and reports it. When that is
/// lihaaf's compiler (the same `rustc -vV` identity), its flags are the
/// suite builds' flags. Otherwise — another compiler, none named, or a
/// first build that reports nothing — a second build runs with lihaaf's
/// compiler as `RUSTC`, as every suite build does, and its flags are used:
/// a `target.'cfg(...)'.rustflags` table can match one compiler's target
/// configuration and not the other's.
///
/// Only the probe's own report counts: a `build-script-executed` message
/// of the package `lihaaf-cargo-probe` at exactly the probe's directory.
///
/// # Errors
///
/// [`Outcome::DylibBuildFailed`] carrying the second build's invocation and
/// both builds' stderr when neither reports (Cargo could not run the build
/// script), or a build's invocation and what is wrong when its report is
/// malformed (a value that is not hex, a missing value, flags that are not
/// Unicode, several reports); [`Error::SubprocessSpawn`] when Cargo cannot
/// be run; [`Error::Io`] when the probe cannot be written; and
/// [`Outcome::ConfigInvalid`] when anything but a directory holding
/// lihaaf's marker is at the probe directory's name.
pub(crate) fn probe(toolchain: &Toolchain, lihaaf_dir: &ManagedDir) -> Result<CargoProbe, Error> {
    let probe_name = OsStr::new(PROBE_DIR_NAME);
    let probe = lihaaf_dir.ensure_owned_dir(probe_name).map_err(|e| {
        Error::owned_dir(
            e,
            "opening the probe directory",
            lihaaf_dir.path().join(probe_name),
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
    let own = run_probe(toolchain, toolchain.plain_cargo_command(), probe_dir)?;
    let compiler = match &own.report {
        Some(Report {
            rustc: Some(rustc), ..
        }) => match toolchain::identify(rustc, &toolchain.cwd) {
            Ok(identity) if identity.same_compiler(&own_identity(toolchain)) => CargoCompiler::Same,
            Ok(identity) => CargoCompiler::Differs {
                rustc: rustc.clone(),
                described: identity.release_line,
            },
            Err(error) => CargoCompiler::Differs {
                rustc: rustc.clone(),
                described: format!("not identifiable: {error}"),
            },
        },
        Some(Report { rustc: None, .. }) => CargoCompiler::Unnamed,
        None => CargoCompiler::Unbuildable {
            stderr: own.stderr.clone(),
        },
    };
    if let (CargoCompiler::Same, Some(report)) = (&compiler, own.report) {
        return Ok(CargoProbe {
            rustflags: report.rustflags,
            compiler,
        });
    }
    // The flags of a build with lihaaf's compiler, which every suite build
    // runs.
    let retry = run_probe(toolchain, toolchain.cargo_command(), probe_dir)?;
    match retry.report {
        Some(report) => Ok(CargoProbe {
            rustflags: report.rustflags,
            compiler,
        }),
        None => Err(Error::Session(Outcome::DylibBuildFailed {
            invocation: retry.invocation,
            stderr: format!(
                "{}\nWithout lihaaf's RUSTC ({}):\n{}",
                retry.stderr.trim_end(),
                own.invocation,
                own.stderr
            ),
        })),
    }
}

/// The identity of lihaaf's own compiler, as captured.
fn own_identity(toolchain: &Toolchain) -> RustcIdentity {
    RustcIdentity {
        release_line: toolchain.release_line.clone(),
        release: toolchain.release.clone(),
        host: toolchain.host.clone(),
        commit_hash: toolchain.commit_hash.clone(),
    }
}

/// Build the probe once with `cmd` (Cargo in the session's directory,
/// with or without lihaaf's `RUSTC`).
///
/// # Errors
///
/// [`Error::SubprocessSpawn`] when Cargo cannot run, and
/// [`Outcome::DylibBuildFailed`] when its output holds a malformed report.
fn run_probe(toolchain: &Toolchain, mut cmd: Command, probe_dir: &Path) -> Result<Attempt, Error> {
    let manifest = probe_dir.join("Cargo.toml");
    let target_dir = probe_dir.join("target");
    let layout = BuildLayout::new(&target_dir, &toolchain.host);
    cmd.arg("build")
        .arg("--manifest-path")
        .arg(&manifest)
        .arg("--target-dir")
        .arg(&target_dir)
        .arg("--message-format=json");
    dylib::apply_layout(&mut cmd, &layout);
    let invocation = format!(
        "{} (lihaaf's probe of the compiler flags and compiler Cargo resolves)",
        crate::command_line::render(&cmd)
    );
    let output = cmd.output().map_err(|e| Error::SubprocessSpawn {
        program: Path::new(&toolchain.cargo).display().to_string(),
        source: e,
    })?;
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    let report = parse_probe_messages(&String::from_utf8_lossy(&output.stdout), probe_dir)
        .map_err(|problem| {
            Error::Session(Outcome::DylibBuildFailed {
                invocation: invocation.clone(),
                stderr: format!(
                    "lihaaf could not read its probe's report: {problem}\nCargo's stderr:\n{stderr}"
                ),
            })
        })?;
    Ok(Attempt {
        report,
        invocation,
        stderr,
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

/// The probe's report in Cargo's `--message-format=json` stdout: `Ok(None)`
/// when no build script of the probe ran.
///
/// Only a `build-script-executed` message whose package id names exactly
/// the package `lihaaf-cargo-probe` in `probe_dir` counts: another
/// package, or a probe elsewhere, is not this probe — a name merely
/// containing the probe's is not either.
///
/// # Errors
///
/// What is wrong with the probe's report: several reports, a missing
/// value, a value that is not hex, or flags that are not Unicode (Cargo's
/// flags always are). A malformed report is never taken for an absent one.
fn parse_probe_messages(stdout: &str, probe_dir: &Path) -> Result<Option<Report>, String> {
    let mut reports = Vec::new();
    for line in stdout.lines() {
        let Ok(message) = serde_json::from_str::<Message>(line) else {
            continue;
        };
        if message.reason == "build-script-executed"
            && is_probe_package(&message.package_id, probe_dir)
        {
            reports.push(message);
        }
    }
    let message = match reports.as_slice() {
        [] => return Ok(None),
        [message] => message,
        _ => {
            return Err(format!(
                "{} reports of the probe in one build",
                reports.len()
            ));
        }
    };
    let value = |key: &str| -> Result<Vec<u8>, String> {
        let mut values = message.env.iter().filter(|(name, _)| name == key);
        let (_, hex) = values
            .next()
            .ok_or_else(|| format!("the report has no `{key}` value"))?;
        if values.next().is_some() {
            return Err(format!("the report has several `{key}` values"));
        }
        unhex(hex).ok_or_else(|| format!("the `{key}` value `{hex}` is not hex"))
    };
    let rustflags = String::from_utf8(value(RUSTFLAGS_KEY)?)
        .map_err(|_| "the reported compiler flags are not valid Unicode".to_string())?;
    let rustc = Some(value(RUSTC_KEY)?)
        .filter(|bytes| !bytes.is_empty())
        .map(os_string)
        .transpose()?;
    Ok(Some(Report { rustflags, rustc }))
}

/// Whether `package_id` names the package `lihaaf-cargo-probe` at
/// `probe_dir` (as given, or canonicalized): Cargo reports a path package
/// as `path+file://<directory>`, percent-encoded, followed by
/// `#<name>@<version>` (or, before Cargo 1.77, `<name> <version>
/// (path+file://<directory>)`).
fn is_probe_package(package_id: &str, probe_dir: &Path) -> bool {
    let Some(id) = dylib::parse_package_id(package_id) else {
        return false;
    };
    if id.name != PROBE_PACKAGE {
        return false;
    }
    let Some(dir) = id
        .source
        .strip_prefix("path+file://")
        .and_then(percent_decoded)
    else {
        return false;
    };
    dir == probe_dir
        || probe_dir
            .canonicalize()
            .is_ok_and(|canonical| dir == canonical)
}

/// `encoded` (a file URL's path) with every `%XX` escape decoded, as a
/// path; `None` when an escape is malformed or (off Unix) the result is
/// not Unicode.
fn percent_decoded(encoded: &str) -> Option<PathBuf> {
    let bytes = encoded.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            let hex = encoded.get(i + 1..i + 3)?;
            decoded.push(u8::from_str_radix(hex, 16).ok()?);
            i += 3;
        } else {
            decoded.push(bytes[i]);
            i += 1;
        }
    }
    os_string(decoded).ok().map(PathBuf::from)
}

/// Bytes the build script reported as a path: exactly on Unix, Unicode
/// elsewhere (see [`PROBE_BUILD_SCRIPT`]).
#[cfg(unix)]
fn os_string(bytes: Vec<u8>) -> Result<OsString, String> {
    use std::os::unix::ffi::OsStringExt;
    Ok(OsString::from_vec(bytes))
}

/// Bytes the build script reported as a path: exactly on Unix, Unicode
/// elsewhere (see [`PROBE_BUILD_SCRIPT`]).
#[cfg(not(unix))]
fn os_string(bytes: Vec<u8>) -> Result<OsString, String> {
    String::from_utf8(bytes)
        .map(OsString::from)
        .map_err(|_| "a reported path is not valid Unicode".to_string())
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

    /// The flags, one by one (the encoding's `\x1f`-separated values).
    pub(crate) fn flags(&self) -> impl Iterator<Item = &str> {
        self.encoded.split('\x1f').filter(|flag| !flag.is_empty())
    }

    /// Set the flags on `cmd` (a suite build). A rendering of `cmd` (see
    /// [`crate::command_line::render`]) shows them as
    /// `CARGO_ENCODED_RUSTFLAGS=$'...'`, with the `\x1f` separators escaped.
    pub(crate) fn apply(&self, cmd: &mut Command) {
        cmd.env("CARGO_ENCODED_RUSTFLAGS", &self.encoded);
        cmd.env_remove("RUSTFLAGS");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hex(bytes: &[u8]) -> String {
        bytes.iter().map(|byte| format!("{byte:02x}")).collect()
    }

    /// A `build-script-executed` message for the package id `package_id`
    /// with the given `cargo:rustc-env` pairs.
    fn message(package_id: &str, env: &[(&str, String)]) -> String {
        serde_json::json!({
            "reason": "build-script-executed",
            "package_id": package_id,
            "linked_libs": [],
            "linked_paths": [],
            "cfgs": [],
            "env": env.iter().map(|(k, v)| [k.to_string(), v.clone()]).collect::<Vec<_>>(),
            "out_dir": "/p/out",
        })
        .to_string()
    }

    /// The probe's package id at `dir`, in Cargo's current form.
    fn probe_id(dir: &str) -> String {
        format!("path+file://{dir}#{PROBE_PACKAGE}@0.0.0")
    }

    /// A well-formed report of `rustflags` and `rustc` for `package_id`.
    fn script_message(package_id: &str, rustflags: &str, rustc: &str) -> String {
        message(
            package_id,
            &[
                (RUSTFLAGS_KEY, hex(rustflags.as_bytes())),
                (RUSTC_KEY, hex(rustc.as_bytes())),
            ],
        )
    }

    const PROBE_DIR: &str = "/t/target/lihaaf/cargo-probe";

    #[test]
    fn the_report_comes_from_the_probes_build_script_message() {
        let dir = Path::new(PROBE_DIR);
        let stdout = [
            script_message(
                "path+file:///p/other#other@0.0.0",
                "--cfg\x1fwrong",
                "/wrong/rustc",
            ),
            "not json".to_string(),
            script_message(
                &probe_id(PROBE_DIR),
                "--cfg\x1fa b\x1f-D\x1fwarnings",
                "/t/bin/rustc",
            ),
        ]
        .join("\n");
        assert_eq!(
            parse_probe_messages(&stdout, dir),
            Ok(Some(Report {
                rustflags: "--cfg\x1fa b\x1f-D\x1fwarnings".to_string(),
                rustc: Some(OsString::from("/t/bin/rustc")),
            }))
        );
        // No flags at all is a report too, and an empty compiler is none.
        assert_eq!(
            parse_probe_messages(&script_message(&probe_id(PROBE_DIR), "", ""), dir),
            Ok(Some(Report {
                rustflags: String::new(),
                rustc: None,
            }))
        );
        // Cargo before 1.77 wrote `<name> <version> (<source>)`.
        assert!(matches!(
            parse_probe_messages(
                &script_message(
                    &format!("{PROBE_PACKAGE} 0.0.0 (path+file://{PROBE_DIR})"),
                    "",
                    "/r"
                ),
                dir
            ),
            Ok(Some(_))
        ));
        assert_eq!(parse_probe_messages("", dir), Ok(None));
        assert_eq!(unhex("2d43"), Some(b"-C".to_vec()));
        assert_eq!(unhex("2D4"), None);
        assert_eq!(unhex("zz"), None);
    }

    /// A package id that merely contains the probe's name, the probe's
    /// name in another directory (a stale or foreign build), or another
    /// package in the probe's directory is not the probe's report.
    #[test]
    fn only_the_exact_probe_package_in_its_directory_reports() {
        let dir = Path::new(PROBE_DIR);
        for package_id in [
            format!("path+file:///x/{PROBE_PACKAGE}-evil#{PROBE_PACKAGE}-evil@0.0.0"),
            format!("path+file:///elsewhere/cargo-probe#{PROBE_PACKAGE}@0.0.0"),
            format!("path+file://{PROBE_DIR}#impostor@0.0.0"),
            format!("registry+https://example.com/index#{PROBE_PACKAGE}@0.0.0"),
        ] {
            assert_eq!(
                parse_probe_messages(&script_message(&package_id, "--cfg\x1fx", "/r"), dir),
                Ok(None),
                "{package_id}"
            );
        }
    }

    /// Cargo percent-encodes the directory in a path package's id; the
    /// probe at a directory with a space or a `%` still reports.
    #[test]
    fn a_percent_encoded_probe_directory_is_recognized() {
        let dir = Path::new("/t/my target/100%/cargo-probe");
        let id = format!("path+file:///t/my%20target/100%25/cargo-probe#{PROBE_PACKAGE}@0.0.0");
        assert!(matches!(
            parse_probe_messages(&script_message(&id, "", "/r"), dir),
            Ok(Some(_))
        ));
        assert_eq!(percent_decoded("/a%zz"), None);
        assert_eq!(percent_decoded("/a%2"), None);
    }

    /// A report that is there but malformed is an error, never taken for a
    /// probe that did not run (which would let a second build's flags
    /// replace the first's without comparing them).
    #[test]
    fn a_malformed_report_is_an_error() {
        let dir = Path::new(PROBE_DIR);
        let id = probe_id(PROBE_DIR);
        let cases = [
            (
                message(
                    &id,
                    &[(RUSTFLAGS_KEY, "zz".into()), (RUSTC_KEY, String::new())],
                ),
                "is not hex",
            ),
            (
                message(
                    &id,
                    &[(RUSTFLAGS_KEY, "2d4".into()), (RUSTC_KEY, String::new())],
                ),
                "is not hex",
            ),
            (message(&id, &[(RUSTC_KEY, String::new())]), "has no"),
            (
                message(
                    &id,
                    &[
                        (RUSTFLAGS_KEY, String::new()),
                        (RUSTFLAGS_KEY, String::new()),
                        (RUSTC_KEY, String::new()),
                    ],
                ),
                "several",
            ),
            (
                message(
                    &id,
                    &[
                        (RUSTFLAGS_KEY, hex(b"\xff\xfe")),
                        (RUSTC_KEY, String::new()),
                    ],
                ),
                "not valid Unicode",
            ),
            (
                [script_message(&id, "", "/r"), script_message(&id, "", "/r")].join("\n"),
                "2 reports",
            ),
        ];
        for (stdout, expected) in cases {
            match parse_probe_messages(&stdout, dir) {
                Err(problem) => assert!(problem.contains(expected), "{expected}: {problem}"),
                other => panic!("expected an error mentioning {expected}, got {other:?}"),
            }
        }
    }

    #[test]
    fn suite_builds_get_the_resolved_flags_and_prefer_dynamic_only() {
        let mut cmd = Command::new("cargo");
        cmd.env("RUSTFLAGS", "--cfg from_the_caller");
        SuiteRustflags::new("--cfg\x1fx").apply(&mut cmd);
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
        assert!(
            crate::command_line::render(&cmd)
                .contains("CARGO_ENCODED_RUSTFLAGS=$'--cfg\\x1fx\\x1f-C\\x1fprefer-dynamic'"),
            "{}",
            crate::command_line::render(&cmd)
        );
        assert_eq!(
            SuiteRustflags::new("").encoded,
            "-C\x1fprefer-dynamic".to_string()
        );
    }

    /// Pasting a suite build's rendered invocation into bash sets
    /// `CARGO_ENCODED_RUSTFLAGS` to the value the build got, byte for byte,
    /// and removes `RUSTFLAGS`.
    #[cfg(unix)]
    #[test]
    fn the_rendered_rustflags_paste_into_bash() {
        let flags = SuiteRustflags::new("--cfg\x1fab\x1f-L\x1fC:\\dir\x1f--cfg\x1fit's\x1fé\ttab");
        let mut cmd = Command::new("bash");
        cmd.arg("-c")
            .arg("printf '%s|%s' \"$CARGO_ENCODED_RUSTFLAGS\" \"${RUSTFLAGS-unset}\"");
        flags.apply(&mut cmd);
        let output = Command::new("bash")
            .arg("-c")
            .arg(crate::command_line::render(&cmd))
            .env_remove("CARGO_ENCODED_RUSTFLAGS")
            .env("RUSTFLAGS", "--cfg from_the_caller")
            .output()
            .expect("bash runs");
        assert!(output.status.success(), "{output:?}");
        assert_eq!(
            String::from_utf8(output.stdout).unwrap(),
            format!("{}|unset", flags.encoded)
        );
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
            // Flags the probe's library cannot compile under (an unused
            // crate it is told to deny): the build script reported them
            // before the library failed.
            (
                "[build]\nrustflags = [\"-D\", \"unused-crate-dependencies\", \"--extern\", \
                 \"lihaaf_unused=/nonexistent/libx.rlib\"]\n",
                "-D\x1funused-crate-dependencies\x1f--extern\x1flihaaf_unused=/nonexistent/libx.rlib",
            ),
        ];
        for (index, (config, expected)) in cases.iter().enumerate() {
            let cwd = tmp.path().join(format!("cwd-{index}"));
            std::fs::create_dir_all(cwd.join(".cargo")).unwrap();
            std::fs::write(cwd.join(".cargo/config.toml"), config).unwrap();
            let mut toolchain = toolchain.clone();
            toolchain.cwd = cwd;
            let report = probe(&toolchain, &lihaaf_dir).unwrap();
            assert_eq!(report.rustflags, *expected, "{config}");
            assert_eq!(report.compiler, CargoCompiler::Same, "{config}");
        }
    }

    /// The warnings name both compilers when they differ, and say so when
    /// Cargo named none; the same compiler warns about nothing.
    #[test]
    fn compiler_warnings_say_what_was_compared() {
        let toolchain = Toolchain::for_tests();
        assert_eq!(CargoCompiler::Same.warning(&toolchain), None);
        let differs = CargoCompiler::Differs {
            rustc: OsString::from("/other/rustc"),
            described: "rustc 0.0.1 (other 2000-01-01)".into(),
        }
        .warning(&toolchain)
        .unwrap();
        assert!(
            differs.contains("`/other/rustc` (rustc 0.0.1 (other 2000-01-01))")
                && differs.contains(&toolchain.release_line)
                && differs.contains("resolved the compiler flags for it")
                && differs.contains("Set RUSTC"),
            "{differs}"
        );
        let unnamed = CargoCompiler::Unnamed.warning(&toolchain).unwrap();
        assert!(unnamed.contains("could not compare"), "{unnamed}");
    }

    /// When Cargo resolves another compiler here (a `build.rustc`), the
    /// flags it resolves for that compiler may differ from those for
    /// lihaaf's: a `target.'cfg(...)'.rustflags` table matches one
    /// compiler's target configuration and not the other's. The suite
    /// builds run lihaaf's compiler, so the probe takes their flags from a
    /// build with it, and names both compilers.
    #[cfg(unix)]
    #[test]
    fn flags_come_from_lihaafs_compiler_when_cargo_resolves_another() {
        let toolchain = crate::toolchain::capture().expect("rustc and cargo are on PATH");
        let real = toolchain.sysroot.join("bin/rustc");
        assert!(real.is_file(), "{}", real.display());
        let tmp = tempfile::tempdir().unwrap();
        // A compiler that is the real one, except that it reports another
        // commit hash and one more cfg of the target.
        let wrapper = tmp.path().join("other-rustc");
        // Cargo runs the wrapper with an environment lihaaf builds, so the
        // real compiler's path is written into it, quoted as one shell word.
        crate::util::test_support::write_executable(
            &wrapper,
            &format!(
                "#!/bin/sh\n\
                 real={real}\n\
                 for arg in \"$@\"; do\n\
                   case \"$arg\" in\n\
                     -vV|--version) \"$real\" \"$@\" | sed 's/^commit-hash: .*/commit-hash: \
                 0000000000000000000000000000000000000000/'; exit 0 ;;\n\
                     --print=cfg) \"$real\" \"$@\" && echo lihaaf_probe_marker; exit $? ;;\n\
                   esac\n\
                 done\n\
                 exec \"$real\" \"$@\"\n",
                real = crate::command_line::quote(real.as_os_str())
            ),
        );
        let cwd = tmp.path().join("cwd");
        std::fs::create_dir_all(cwd.join(".cargo")).unwrap();
        std::fs::write(
            cwd.join(".cargo/config.toml"),
            format!(
                "[build]\nrustc = '{}'\n\n\
                 [target.'cfg(lihaaf_probe_marker)']\nrustflags = ['--cfg', 'from_wrapper']\n",
                wrapper.display()
            ),
        )
        .unwrap();
        let lihaaf_dir = tmp.path().join("lihaaf");
        std::fs::create_dir_all(&lihaaf_dir).unwrap();
        let lihaaf_dir = ManagedDir::open_root(&lihaaf_dir).unwrap();
        let mut toolchain = toolchain.clone();
        toolchain.cwd = cwd;
        let report = probe(&toolchain, &lihaaf_dir).unwrap();
        assert_eq!(
            report.rustflags, "",
            "the flags are those Cargo resolves for lihaaf's compiler"
        );
        match &report.compiler {
            CargoCompiler::Differs { rustc, described } => {
                assert_eq!(Path::new(rustc), wrapper);
                assert_eq!(described, &toolchain.release_line);
            }
            other => panic!("expected Differs, got {other:?}"),
        }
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
