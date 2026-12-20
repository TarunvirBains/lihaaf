//! What rustc wrote for one fixture, read once and completely.
//!
//! A fixture's rustc runs with `--error-format=json`, so its stderr is one
//! JSON diagnostic per line, possibly interleaved with plain text (a proc
//! macro's own output). [`parse`] reads that stream as rustc writes it, or
//! says why it cannot ([`Malformed`]); [`assess`] then decides what the
//! finished run means. The verdict, the normalized text a snapshot is
//! compared with, and the bytes `--bless` writes all come from the one
//! parsed [`RustcOutput`], so no step can see output another step did not.
//!
//! The rules are fail-closed: output lihaaf cannot account for never
//! becomes a fixture's diagnostic. A line that starts like a JSON
//! diagnostic but is not one is malformed rather than dropped; a run that
//! reports an internal compiler error, or errors about the compiler's own
//! invocation (the linker, an output it cannot write, the fixture file it
//! cannot read), never reaches snapshot comparison.

use std::collections::BTreeSet;
use std::path::Path;

use serde::Deserialize;
use serde::de::IgnoredAny;

use crate::error::CrateLoadCause;
use crate::verdict::MalformedSource;

/// Crates every fixture loads from the toolchain's sysroot. An E0463 for
/// one of them means the toolchain installation is incomplete.
pub(crate) const SYSROOT_CRATES: &[&str] = &["alloc", "core", "proc_macro", "std", "test"];

/// rustc crate-locator errors other than E0463, with the cause each one
/// indicates. Each describes a search environment rustc cannot load from
/// — a stale, foreign, duplicated, or corrupt library — and fixture code
/// cannot provoke one: lihaaf adds no search path that a fixture's own
/// `extern crate` could reach (the `-Ldependency=` paths are only searched
/// for dependencies of loaded crates).
const CRATE_LOADER_ERROR_CODES: &[(&str, CrateLoadCause)] = &[
    // found a possibly newer version of a dependency's dependency
    ("E0460", CrateLoadCause::CompilerMismatch),
    // found a crate compiled for a different target
    ("E0461", CrateLoadCause::TargetMismatch),
    // found a staticlib where an rlib or dylib was required
    ("E0462", CrateLoadCause::InvalidLibrary),
    // multiple candidates for one crate
    ("E0464", CrateLoadCause::InvalidLibrary),
    // found a crate compiled by an incompatible rustc
    ("E0514", CrateLoadCause::CompilerMismatch),
    // the fixture crate is indistinguishable from a dependency
    ("E0519", CrateLoadCause::InvalidLibrary),
    // two crates share a name and `-C metadata`
    ("E0523", CrateLoadCause::InvalidLibrary),
    // found invalid metadata files for a crate
    ("E0786", CrateLoadCause::InvalidLibrary),
];

/// rustc's note when two builds of one crate meet in a type or trait
/// error, in every supported release: the crate's name between this and
/// [`DUPLICATE_CRATE_NOTE_END`].
const DUPLICATE_CRATE_NOTE_START: &str = "there are multiple different versions of crate `";

/// See [`DUPLICATE_CRATE_NOTE_START`].
const DUPLICATE_CRATE_NOTE_END: &str = "` in the dependency graph";

/// One rustc diagnostic, as `--error-format=json` reports it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Diagnostic {
    /// `error`, `warning`, `note`, `failure-note`, or
    /// `error: internal compiler error`.
    pub(crate) level: String,
    /// The headline.
    pub(crate) message: String,
    /// The error code (`E0308`), when it has one.
    pub(crate) code: Option<String>,
    /// Whether it points at source. rustc's diagnostics about its own
    /// invocation — the linker, its output, its input file — point at
    /// none.
    pub(crate) has_spans: bool,
    /// Its notes and help lines.
    pub(crate) children: Vec<Note>,
    /// The text rustc renders for it, which snapshots record.
    pub(crate) rendered: String,
}

/// A note or help line of a [`Diagnostic`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Note {
    /// `note` or `help`.
    pub(crate) level: String,
    /// Its text.
    pub(crate) message: String,
    /// Whether it points at source.
    pub(crate) has_spans: bool,
}

impl Diagnostic {
    /// An `error` (not a warning, and not an internal compiler error).
    fn is_error(&self) -> bool {
        self.level == "error"
    }

    /// rustc's closing summary, `aborting due to N previous errors`: an
    /// error-level line that only counts the errors before it.
    fn is_summary(&self) -> bool {
        self.is_error()
            && self.code.is_none()
            && !self.has_spans
            && self.message.starts_with("aborting due to ")
    }

    /// An internal compiler error.
    fn is_internal_compiler_error(&self) -> bool {
        self.level.starts_with("error: internal compiler error")
    }

    /// An error about rustc's invocation rather than any source: it has
    /// neither a code nor a span.
    fn is_invocation_error(&self) -> bool {
        self.is_error() && self.code.is_none() && !self.has_spans
    }
}

/// One line of rustc's stderr.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Line {
    /// One of rustc's JSON diagnostics.
    Diagnostic(Diagnostic),
    /// Any line that does not start with `{`: output a proc macro printed,
    /// or rustc's own plain text.
    Text(String),
}

/// rustc's stderr for one run, parsed.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(crate) struct RustcOutput {
    lines: Vec<Line>,
}

/// Why rustc's stderr is not a readable diagnostic stream.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Malformed {
    /// What was wrong: bytes that are not UTF-8
    /// ([`MalformedSource::RustcRendered`]) or a line that is not one
    /// complete diagnostic ([`MalformedSource::RustcJson`]).
    pub(crate) source: MalformedSource,
    /// The first invalid byte, or the start of the line.
    pub(crate) byte_offset: usize,
    /// The stream's length.
    pub(crate) total_bytes: usize,
}

/// The fields of a JSON diagnostic line lihaaf reads; serde ignores the
/// others.
#[derive(Deserialize)]
struct RawDiagnostic {
    #[serde(rename = "$message_type")]
    message_type: Option<String>,
    message: Option<String>,
    level: Option<String>,
    #[serde(default)]
    code: Option<RawCode>,
    #[serde(default)]
    spans: Vec<IgnoredAny>,
    #[serde(default)]
    children: Vec<RawNote>,
    #[serde(default)]
    rendered: Option<String>,
}

#[derive(Deserialize)]
struct RawCode {
    code: String,
}

#[derive(Deserialize)]
struct RawNote {
    message: String,
    level: String,
    #[serde(default)]
    spans: Vec<IgnoredAny>,
}

/// Parse rustc's whole stderr.
///
/// Every line that starts with `{` must be one complete rustc diagnostic —
/// its `$message_type` is `diagnostic` and it carries its message, level,
/// and rendered text; every other line is kept as text, as rustc's
/// rendering would show it.
///
/// # Errors
///
/// [`Malformed`] for bytes that are not UTF-8, or for the first line that
/// starts with `{` but is not a diagnostic. Such a line used to be dropped,
/// so a snapshot could be compared (or blessed) without the diagnostic it
/// stood for; a proc macro that prints a line starting with `{` to stderr
/// now makes its fixture `MALFORMED_DIAGNOSTIC` instead of losing a line.
pub(crate) fn parse(stderr: &[u8]) -> Result<RustcOutput, Malformed> {
    let total_bytes = stderr.len();
    let text = std::str::from_utf8(stderr).map_err(|error| Malformed {
        source: MalformedSource::RustcRendered,
        byte_offset: error.valid_up_to(),
        total_bytes,
    })?;
    let mut lines = Vec::new();
    let mut offset = 0;
    for chunk in text.split_inclusive('\n') {
        let line = without_line_ending(chunk);
        lines.push(if line.starts_with('{') {
            Line::Diagnostic(parse_diagnostic(line).ok_or(Malformed {
                source: MalformedSource::RustcJson,
                byte_offset: offset,
                total_bytes,
            })?)
        } else {
            Line::Text(line.to_string())
        });
        offset += chunk.len();
    }
    Ok(RustcOutput { lines })
}

/// `chunk` (one line from `split_inclusive('\n')`) without its `\n` or
/// `\r\n`, exactly as [`str::lines`] yields it.
fn without_line_ending(chunk: &str) -> &str {
    match chunk.strip_suffix('\n') {
        Some(line) => line.strip_suffix('\r').unwrap_or(line),
        None => chunk,
    }
}

/// One JSON line as a rustc diagnostic, or `None` when it is not one.
fn parse_diagnostic(line: &str) -> Option<Diagnostic> {
    let raw: RawDiagnostic = serde_json::from_str(line).ok()?;
    if raw.message_type.as_deref() != Some("diagnostic") {
        return None;
    }
    Some(Diagnostic {
        level: raw.level?,
        message: raw.message?,
        code: raw.code.map(|code| code.code),
        has_spans: !raw.spans.is_empty(),
        children: raw
            .children
            .into_iter()
            .map(|note| Note {
                level: note.level,
                message: note.message,
                has_spans: !note.spans.is_empty(),
            })
            .collect(),
        rendered: raw.rendered?,
    })
}

impl RustcOutput {
    /// The plain text rustc's output renders to — each diagnostic's
    /// rendered text and each text line, in order, each ending in a
    /// newline — which normalization turns into what a snapshot holds.
    pub(crate) fn rendered(&self) -> String {
        let mut out = String::new();
        for line in &self.lines {
            let text = match line {
                Line::Diagnostic(diagnostic) => diagnostic.rendered.as_str(),
                Line::Text(text) => text.as_str(),
            };
            out.push_str(text);
            if !text.ends_with('\n') {
                out.push('\n');
            }
        }
        out
    }

    /// The diagnostics, in order.
    pub(crate) fn diagnostics(&self) -> impl Iterator<Item = &Diagnostic> {
        self.lines.iter().filter_map(|line| match line {
            Line::Diagnostic(diagnostic) => Some(diagnostic),
            Line::Text(_) => None,
        })
    }

    /// The errors other than rustc's closing summary.
    fn errors(&self) -> impl Iterator<Item = &Diagnostic> {
        self.diagnostics()
            .filter(|diagnostic| diagnostic.is_error() && !diagnostic.is_summary())
    }
}

/// How rustc's process ended, for a run it finished on its own.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CompilerExit {
    /// Status 0.
    Success,
    /// Status 1: rustc reported errors.
    Failure,
}

/// What lihaaf gave the fixture's rustc, which [`assess`] reads rustc's
/// diagnostics against.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Supplied<'a> {
    /// The crate names (rustc spelling) lihaaf passes with `--extern`:
    /// the dylib's, and each resolved entry's under its `--extern` name
    /// and its library name.
    pub(crate) provided: &'a BTreeSet<String>,
    /// Every crate a fixture's rustc can load: [`Self::provided`], the
    /// libraries of the fixture dependency directory, and the sysroot's.
    pub(crate) graph: &'a BTreeSet<String>,
    /// Every `--extern` lihaaf passed, as `(name, path)`.
    pub(crate) externs: &'a [(String, std::path::PathBuf)],
    /// The fixture's source path as passed to rustc.
    pub(crate) source: &'a Path,
    /// The directory rustc writes the fixture's output into.
    pub(crate) output_dir: &'a Path,
}

/// What a finished rustc run means.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Assessment {
    /// rustc compiled the fixture (`failed == false`) or reported errors
    /// about its source (`failed == true`): the fixture's own outcome.
    Compiled {
        /// rustc exited with status 1 and at least one error about source.
        failed: bool,
    },
    /// rustc's output shows that the environment lihaaf built is unusable
    /// (see [`CrateLoadCause`]): not a fixture diagnostic, and every later
    /// fixture would meet it too.
    Environment {
        /// The first offending diagnostic's cause.
        cause: CrateLoadCause,
        /// The rendered text of every offending diagnostic, or the whole
        /// rendered output when no diagnostic is to blame.
        diagnostics: String,
    },
    /// rustc did not finish this fixture: it reported an internal compiler
    /// error, could not read the fixture's source, or contradicted itself
    /// (a successful exit with errors). `cause` says which.
    Incomplete {
        /// What rustc reported, for the `WORKER_CRASHED` verdict.
        cause: String,
    },
}

/// Decide what a run that ended with `exit` and wrote `output` means.
///
/// In order:
///
/// 1. An internal compiler error is [`Assessment::Incomplete`], whatever
///    the exit status: rustc's other output is no complete account of the
///    fixture.
/// 2. A successful exit is [`Assessment::Compiled`] unless rustc also
///    reported errors, which contradicts it ([`Assessment::Incomplete`]).
/// 3. A failed exit is an [`Assessment::Environment`] failure when any
///    error shows the environment lihaaf built is unusable (see
///    [`environment_cause`]);
/// 4. [`Assessment::Incomplete`] when rustc could not read the fixture's
///    source (a fixture removed or made unreadable during the run);
/// 5. [`Assessment::Environment`] with [`CrateLoadCause::NoDiagnostic`]
///    when it reported no error besides its closing summary;
/// 6. otherwise the fixture's own failure, [`Assessment::Compiled`].
pub(crate) fn assess(
    output: &RustcOutput,
    exit: CompilerExit,
    supplied: &Supplied<'_>,
) -> Assessment {
    if let Some(ice) = output
        .diagnostics()
        .find(|diagnostic| diagnostic.is_internal_compiler_error())
    {
        return Assessment::Incomplete {
            cause: format!("rustc reported an internal compiler error: {}", ice.message),
        };
    }
    let errors: Vec<&Diagnostic> = output.errors().collect();
    if exit == CompilerExit::Success {
        return match errors.first() {
            None => Assessment::Compiled { failed: false },
            Some(first) => Assessment::Incomplete {
                cause: format!(
                    "rustc exited successfully but reported {} error{} ({})",
                    errors.len(),
                    if errors.len() == 1 { "" } else { "s" },
                    first.message
                ),
            },
        };
    }
    let mut first_cause = None;
    let mut rendered = String::new();
    for error in &errors {
        let Some(cause) = environment_cause(error, supplied) else {
            continue;
        };
        first_cause.get_or_insert(cause);
        rendered.push_str(&error.rendered);
        if !rendered.ends_with('\n') {
            rendered.push('\n');
        }
    }
    if let Some(cause) = first_cause {
        return Assessment::Environment {
            cause,
            diagnostics: rendered,
        };
    }
    if let Some(unreadable) = errors
        .iter()
        .find(|error| names_the_source(error, supplied.source))
    {
        return Assessment::Incomplete {
            cause: format!(
                "rustc could not read the fixture ({}); it was removed or changed during the run",
                unreadable.message
            ),
        };
    }
    if errors.is_empty() {
        return Assessment::Environment {
            cause: CrateLoadCause::NoDiagnostic,
            diagnostics: output.rendered(),
        };
    }
    Assessment::Compiled { failed: true }
}

/// Whether `error` is rustc's report that it could not read the fixture's
/// source: an invocation error that quotes the source path (`couldn't
/// read`, `couldn't find file`, `permission denied when opening file`, `is
/// a directory`, depending on the release). A fixture's own
/// `include_str!` of a missing file points at the macro call, so it has a
/// span and stays the fixture's diagnostic.
fn names_the_source(error: &Diagnostic, source: &Path) -> bool {
    error.is_invocation_error() && error.message.contains(&format!("`{}`", source.display()))
}

/// The environment failure an error shows, if any.
///
/// lihaaf supplies every crate a fixture can see, so these are not
/// fixture diagnostics:
///
/// - E0463 ("can't find crate") naming a provided or standard-library
///   crate, or naming two crates. rustc reports a missing dependency of a
///   supplied crate either in the two-name form ("can't find crate for
///   `x` which `y` depends on") or — when the supplied crate is reached
///   through a `use` import — as E0463 naming the supplied crate itself;
/// - any of [`CRATE_LOADER_ERROR_CODES`];
/// - rustc's `extern location for <crate> does not exist: <path>` (or `is
///   not a file`) for exactly a crate and path lihaaf passed with
///   `--extern` — a fixture's own `compile_error!` saying the same names
///   no such pair;
/// - a note, directly on the error, that is rustc's duplicate-crate note
///   for a crate the fixture can load: exactly "there are multiple
///   different versions of crate `x` in the dependency graph", pointing at
///   the two builds. A fixture's own `#[diagnostic::on_unimplemented]`
///   note can say the same words but points at nothing, so it stays the
///   fixture's;
/// - an invocation error (no code, no span): the linker failing or
///   missing, an output rustc cannot write into the fixture's work
///   directory, or a crate available only in a form rustc cannot link
///   (`cannot satisfy dependencies so `x` only shows up once`, `crate `x`
///   required to be available in rlib format`).
///
/// An E0463 naming only a crate lihaaf does not supply stays an ordinary
/// diagnostic: it is what a fixture's own `extern crate missing;`
/// produces, and a compile_fail fixture may assert exactly that.
fn environment_cause(error: &Diagnostic, supplied: &Supplied<'_>) -> Option<CrateLoadCause> {
    match error.code.as_deref() {
        Some("E0463") => {
            let named: Vec<&str> = backticked(&error.message).collect();
            if named.iter().any(|name| SYSROOT_CRATES.contains(name)) {
                return Some(CrateLoadCause::MissingStandardLibrary);
            }
            if named.len() > 1 || named.iter().any(|name| supplied.provided.contains(*name)) {
                return Some(CrateLoadCause::MissingCrate);
            }
        }
        Some(code) => {
            if let Some((_, cause)) = CRATE_LOADER_ERROR_CODES
                .iter()
                .find(|(listed, _)| *listed == code)
            {
                return Some(cause.clone());
            }
        }
        None => {
            if names_a_supplied_extern(&error.message, supplied.externs) {
                return Some(CrateLoadCause::MissingCrate);
            }
            if error.is_invocation_error()
                && let Some(cause) = invocation_cause(&error.message, supplied.output_dir)
            {
                return Some(cause);
            }
        }
    }
    duplicate_crate_note(&error.children, supplied.graph).map(|crate_name| {
        CrateLoadCause::DuplicateCrate {
            crate_name,
            selection: None,
        }
    })
}

/// Whether `message` is rustc's report that an `--extern` lihaaf passed
/// points at nothing usable, for exactly that crate and path.
fn names_a_supplied_extern(message: &str, externs: &[(String, std::path::PathBuf)]) -> bool {
    externs.iter().any(|(name, path)| {
        let path = path.display();
        message == format!("extern location for {name} does not exist: {path}")
            || message == format!("extern location for {name} is not a file: {path}")
    })
}

/// The environment failure an invocation error (no code, no span) shows,
/// if any.
fn invocation_cause(message: &str, output_dir: &Path) -> Option<CrateLoadCause> {
    if (message.starts_with("linking with `") && message.contains("` failed"))
        || (message.starts_with("linker `") && message.ends_with("` not found"))
        || message.starts_with("could not exec the linker `")
    {
        return Some(CrateLoadCause::LinkerFailed);
    }
    if let Some(crate_name) = message
        .strip_prefix("cannot satisfy dependencies so `")
        .and_then(|rest| rest.strip_suffix("` only shows up once"))
        .or_else(|| {
            message
                .strip_prefix("crate `")
                .and_then(|rest| rest.split_once("` required to be available in "))
                .filter(|(_, rest)| rest.ends_with(" format, but was not found in this form"))
                .map(|(name, _)| name)
        })
    {
        return Some(CrateLoadCause::LinkageConflict {
            crate_name: crate_name.to_string(),
        });
    }
    if message.contains(&output_dir.display().to_string()) {
        return Some(CrateLoadCause::OutputUnwritable);
    }
    None
}

/// The crate named by rustc's duplicate-crate note among `notes` (see
/// [`environment_cause`]), when the fixture can load that crate (`graph`).
fn duplicate_crate_note(notes: &[Note], graph: &BTreeSet<String>) -> Option<String> {
    notes.iter().find_map(|note| {
        (note.level == "note" && note.has_spans)
            .then_some(())
            .and_then(|()| note.message.strip_prefix(DUPLICATE_CRATE_NOTE_START))
            .and_then(|rest| rest.strip_suffix(DUPLICATE_CRATE_NOTE_END))
            .filter(|name| !name.contains('`') && graph.contains(*name))
            .map(str::to_string)
    })
}

/// The backtick-quoted spans of a rustc message, in order.
fn backticked(message: &str) -> impl Iterator<Item = &str> {
    message.split('`').skip(1).step_by(2)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::path::PathBuf;

    /// One rustc diagnostic as a `--error-format=json` line: `level`,
    /// `code`, `message`, whether it has a span, and `(level, message,
    /// has_spans)` notes.
    pub(crate) fn diagnostic_line(
        level: &str,
        code: Option<&str>,
        message: &str,
        spans: bool,
        notes: &[(&str, &str, bool)],
    ) -> String {
        let span = serde_json::json!({
            "file_name": "/p/tests/x.rs", "byte_start": 0, "byte_end": 1,
            "line_start": 1, "line_end": 1, "column_start": 1, "column_end": 2,
            "is_primary": true, "text": [], "label": null,
            "suggested_replacement": null, "suggestion_applicability": null,
            "expansion": null,
        });
        let prefix = match (level, code) {
            ("error", Some(code)) => format!("error[{code}]"),
            (level, _) => level.to_string(),
        };
        serde_json::json!({
            "$message_type": "diagnostic",
            "message": message,
            "code": code.map(|c| serde_json::json!({"code": c, "explanation": null})),
            "level": level,
            "spans": if spans { vec![span.clone()] } else { vec![] },
            "children": notes
                .iter()
                .map(|(level, message, spans)| serde_json::json!({
                    "message": message, "code": null, "level": level,
                    "spans": if *spans { vec![span.clone()] } else { vec![] },
                    "children": [], "rendered": null,
                }))
                .collect::<Vec<_>>(),
            "rendered": format!("{prefix}: {message}\n"),
        })
        .to_string()
    }

    /// An error with a span, the shape of a diagnostic about source.
    pub(crate) fn source_error(code: Option<&str>, message: &str) -> String {
        diagnostic_line("error", code, message, true, &[])
    }

    /// rustc's closing summary.
    pub(crate) fn summary() -> String {
        diagnostic_line(
            "error",
            None,
            "aborting due to 1 previous error",
            false,
            &[],
        )
    }

    fn crates(names: &[&str]) -> BTreeSet<String> {
        names.iter().map(|name| name.to_string()).collect()
    }

    /// A fixed supply: provided `consumer` and `serde`, the graph adding
    /// `leaf` and the sysroot, one extern each for `consumer` and `serde`.
    struct Supply {
        provided: BTreeSet<String>,
        graph: BTreeSet<String>,
        externs: Vec<(String, PathBuf)>,
    }

    impl Supply {
        fn new() -> Self {
            let provided = crates(&["consumer", "serde"]);
            let mut graph = provided.clone();
            graph.insert("leaf".into());
            graph.extend(SYSROOT_CRATES.iter().map(|name| name.to_string()));
            Self {
                provided,
                graph,
                externs: vec![
                    ("consumer".into(), PathBuf::from("/t/deps/libconsumer.so")),
                    ("serde".into(), PathBuf::from("/t/deps/libserde-1.rlib")),
                ],
            }
        }

        fn supplied(&self) -> Supplied<'_> {
            Supplied {
                provided: &self.provided,
                graph: &self.graph,
                externs: &self.externs,
                source: Path::new("/p/tests/compile_fail/x.rs"),
                output_dir: Path::new("/t/lihaaf-session-1/0-default/0000-x/attempt-1"),
            }
        }
    }

    fn assess_lines(lines: &[String], exit: CompilerExit) -> Assessment {
        let supply = Supply::new();
        let stderr = lines.join("\n");
        assess(&parse(stderr.as_bytes()).unwrap(), exit, &supply.supplied())
    }

    fn failed(lines: &[String]) -> Assessment {
        assess_lines(lines, CompilerExit::Failure)
    }

    fn cause(assessment: Assessment) -> Option<CrateLoadCause> {
        match assessment {
            Assessment::Environment { cause, .. } => Some(cause),
            _ => None,
        }
    }

    #[test]
    fn rendering_concatenates_diagnostics_and_text_in_order() {
        let stderr = [
            source_error(Some("E0308"), "alpha"),
            "plain text a proc macro printed".to_string(),
            String::new(),
            summary(),
        ]
        .join("\n");
        let output = parse(stderr.as_bytes()).unwrap();
        assert_eq!(
            output.rendered(),
            "error[E0308]: alpha\nplain text a proc macro printed\n\nerror: aborting due to 1 \
             previous error\n"
        );
    }

    /// The rendering is the one the previous reader produced for
    /// well-formed output, so snapshot bytes do not change: `\r\n` line
    /// endings are dropped, a final line without a newline gets one, and a
    /// rendered text keeps the newlines rustc gave it.
    #[test]
    fn rendering_keeps_the_established_bytes() {
        let multi = diagnostic_line("error", Some("E0599"), "x", true, &[]).replace(
            "\"error[E0599]: x\\n\"",
            "\"error[E0599]: x\\n  --> a.rs\\n\\n\"",
        );
        let stderr = format!("text one\r\n{multi}\ntext two");
        let output = parse(stderr.as_bytes()).unwrap();
        assert_eq!(
            output.rendered(),
            "text one\nerror[E0599]: x\n  --> a.rs\n\ntext two\n"
        );
        assert_eq!(parse(b"").unwrap().rendered(), "");
    }

    #[test]
    fn bytes_that_are_not_utf8_are_malformed_at_their_offset() {
        let mut stderr = b"abc".to_vec();
        stderr.push(0xFE);
        stderr.extend_from_slice(b"def");
        assert_eq!(
            parse(&stderr).unwrap_err(),
            Malformed {
                source: MalformedSource::RustcRendered,
                byte_offset: 3,
                total_bytes: 7,
            }
        );
        assert_eq!(parse(&[0xFE]).unwrap_err().byte_offset, 0);
    }

    /// A line that starts with `{` and is not one complete rustc
    /// diagnostic used to be dropped, so its text never reached the
    /// snapshot; it is malformed, at the offset of its line.
    #[test]
    fn a_line_that_is_not_a_complete_diagnostic_is_malformed() {
        let good = source_error(Some("E0308"), "mismatched types");
        let without_rendered = good.replace(
            "\"rendered\":\"error[E0308]: mismatched types\\n\"",
            "\"rendered\":null",
        );
        assert!(
            without_rendered.contains("\"rendered\":null"),
            "{without_rendered}"
        );
        let without_level = good.replace("\"level\":\"error\",", "");
        let cargo_wrapped = format!("{{\"reason\":\"compiler-message\",\"message\":{good}}}");
        let other_type = good.replace(
            "\"$message_type\":\"diagnostic\"",
            "\"$message_type\":\"artifact\"",
        );
        for bad in [
            "{not json".to_string(),
            "{\"rendered\":\"error: lost\\n\"}".to_string(),
            without_rendered,
            without_level,
            cargo_wrapped,
            other_type,
        ] {
            let stderr = format!("{good}\n{bad}\n{}", summary());
            let malformed = parse(stderr.as_bytes()).unwrap_err();
            assert_eq!(malformed.source, MalformedSource::RustcJson, "{bad}");
            assert_eq!(malformed.byte_offset, good.len() + 1, "{bad}");
            assert_eq!(malformed.total_bytes, stderr.len(), "{bad}");
        }
    }

    #[test]
    fn successful_runs_compile_unless_rustc_contradicts_itself() {
        let warning = diagnostic_line(
            "warning",
            Some("unused_imports"),
            "unused import",
            true,
            &[],
        );
        assert_eq!(
            assess_lines(&[warning], CompilerExit::Success),
            Assessment::Compiled { failed: false }
        );
        assert_eq!(
            assess_lines(&[], CompilerExit::Success),
            Assessment::Compiled { failed: false }
        );
        // A successful exit with an error, even one that names a supplied
        // crate, is a run lihaaf cannot trust.
        match assess_lines(
            &[source_error(
                Some("E0463"),
                "can't find crate for `consumer`",
            )],
            CompilerExit::Success,
        ) {
            Assessment::Incomplete { cause } => assert!(
                cause.starts_with("rustc exited successfully but reported 1 error"),
                "{cause}"
            ),
            other => panic!("expected Incomplete, got {other:?}"),
        }
    }

    /// An internal compiler error is never the fixture's diagnostic, also
    /// beside an ordinary error and with either exit status.
    #[test]
    fn an_internal_compiler_error_is_incomplete() {
        let ice = diagnostic_line(
            "error: internal compiler error",
            None,
            "unexpected panic",
            false,
            &[],
        );
        for exit in [CompilerExit::Failure, CompilerExit::Success] {
            match assess_lines(
                &[
                    source_error(Some("E0308"), "mismatched types"),
                    ice.clone(),
                    summary(),
                ],
                exit,
            ) {
                Assessment::Incomplete { cause } => assert_eq!(
                    cause,
                    "rustc reported an internal compiler error: unexpected panic"
                ),
                other => panic!("expected Incomplete, got {other:?}"),
            }
        }
    }

    #[test]
    fn crate_loader_errors_are_environment_failures_by_cause() {
        let cases = [
            (
                "E0463",
                "can't find crate for `consumer`",
                CrateLoadCause::MissingCrate,
            ),
            (
                "E0463",
                "can't find crate for `serde`",
                CrateLoadCause::MissingCrate,
            ),
            (
                "E0463",
                "can't find crate for `leaf` which `consumer` depends on",
                CrateLoadCause::MissingCrate,
            ),
            (
                "E0463",
                "can't find crate for `std`",
                CrateLoadCause::MissingStandardLibrary,
            ),
            (
                "E0463",
                "can't find crate for `core` which `consumer` depends on",
                CrateLoadCause::MissingStandardLibrary,
            ),
            (
                "E0514",
                "found crate `consumer` compiled by an incompatible version of rustc",
                CrateLoadCause::CompilerMismatch,
            ),
            (
                "E0460",
                "found possibly newer version of crate `leaf` which `consumer` depends on",
                CrateLoadCause::CompilerMismatch,
            ),
            (
                "E0461",
                "couldn't find crate `consumer` with expected target triple x86_64",
                CrateLoadCause::TargetMismatch,
            ),
            (
                "E0464",
                "multiple candidates for `rlib` dependency `leaf` found",
                CrateLoadCause::InvalidLibrary,
            ),
            (
                "E0786",
                "found invalid metadata files for crate `consumer`",
                CrateLoadCause::InvalidLibrary,
            ),
        ];
        for (code, message, expected) in cases {
            assert_eq!(
                cause(failed(&[source_error(Some(code), message), summary()])),
                Some(expected),
                "{code} {message}"
            );
        }
    }

    /// rustc's `extern location` error is an environment failure only for
    /// exactly a crate and path lihaaf passed; the same words from a
    /// fixture's `compile_error!` stay the fixture's.
    #[test]
    fn a_missing_extern_location_is_matched_exactly() {
        for message in [
            "extern location for serde does not exist: /t/deps/libserde-1.rlib",
            "extern location for consumer is not a file: /t/deps/libconsumer.so",
        ] {
            assert_eq!(
                cause(failed(&[source_error(None, message), summary()])),
                Some(CrateLoadCause::MissingCrate),
                "{message}"
            );
        }
        for message in [
            "extern location for consumer does not exist: /x",
            "extern location for serde does not exist: /t/deps/libconsumer.so",
            "extern location for other does not exist: /t/deps/libserde-1.rlib",
            "extern location for serde does not exist: /t/deps/libserde-1.rlib, really",
        ] {
            assert_eq!(
                failed(&[source_error(None, message), summary()]),
                Assessment::Compiled { failed: true },
                "{message}"
            );
        }
    }

    /// rustc's duplicate-crate note sits directly on the error, points at
    /// the two builds, and names a crate the fixture can load (rustc 1.95,
    /// 1.96, and 1.100 alike). The same words in a fixture's
    /// `#[diagnostic::on_unimplemented(note = ...)]` point at nothing, and
    /// a crate lihaaf does not supply or another phrase is the fixture's.
    #[test]
    fn duplicate_crate_notes_are_environment_failures_only_from_rustc() {
        let note = "there are multiple different versions of crate `leaf` in the dependency graph";
        let help = (
            "help",
            "you can use `cargo tree` to explore your dependency tree",
            false,
        );
        for code in ["E0308", "E0277"] {
            let error = diagnostic_line(
                "error",
                Some(code),
                "mismatched",
                true,
                &[("note", note, true), help],
            );
            match failed(&[error, summary()]) {
                Assessment::Environment { cause, diagnostics } => {
                    assert_eq!(
                        cause,
                        CrateLoadCause::DuplicateCrate {
                            crate_name: "leaf".into(),
                            selection: None,
                        }
                    );
                    assert!(diagnostics.starts_with("error[E0"), "{diagnostics}");
                }
                other => panic!("expected an environment failure, got {other:?}"),
            }
        }
        let std_note =
            "there are multiple different versions of crate `std` in the dependency graph";
        for notes in [
            // A fixture's own on_unimplemented note: no span.
            vec![("note", std_note, false)],
            vec![("note", note, false)],
            // A crate lihaaf does not supply.
            vec![(
                "note",
                "there are multiple different versions of crate `elsewhere` in the dependency graph",
                true,
            )],
            // The phrase inside another note.
            vec![(
                "note",
                "the fixture says: there are multiple different versions of crate `leaf` in the dependency graph",
                true,
            )],
            // As help rather than a note.
            vec![("help", note, true)],
        ] {
            let error = diagnostic_line("error", Some("E0277"), "trait bound", true, &notes);
            assert_eq!(
                failed(&[error, summary()]),
                Assessment::Compiled { failed: true },
                "{notes:?}"
            );
        }
    }

    /// Errors about rustc's invocation — no code, no span — that depend on
    /// the toolchain, the filesystem, or the libraries lihaaf assembled:
    /// the messages of rustc 1.95 and 1.100.
    #[test]
    fn invocation_errors_are_environment_failures() {
        let cases = [
            (
                "linking with `cc` failed: exit status: 1",
                CrateLoadCause::LinkerFailed,
            ),
            (
                "linker `/nonexistent/cc` not found",
                CrateLoadCause::LinkerFailed,
            ),
            (
                "could not exec the linker `cc`",
                CrateLoadCause::LinkerFailed,
            ),
            (
                "cannot satisfy dependencies so `std` only shows up once",
                CrateLoadCause::LinkageConflict {
                    crate_name: "std".into(),
                },
            ),
            (
                "crate `leaf` required to be available in rlib format, but was not found in this form",
                CrateLoadCause::LinkageConflict {
                    crate_name: "leaf".into(),
                },
            ),
            (
                "couldn't create a temp dir: No such file or directory (os error 2) at path \
                 \"/t/lihaaf-session-1/0-default/0000-x/attempt-1/rmeta0aUeqI\"",
                CrateLoadCause::OutputUnwritable,
            ),
        ];
        for (message, expected) in cases {
            let error = diagnostic_line("error", None, message, false, &[]);
            assert_eq!(
                cause(failed(&[error, summary()])),
                Some(expected),
                "{message}"
            );
            // The same text with a span is a fixture's `compile_error!`.
            assert_eq!(
                failed(&[source_error(None, message), summary()]),
                Assessment::Compiled { failed: true },
                "{message}"
            );
        }
    }

    /// rustc's report that it cannot read the fixture (the fixture was
    /// removed after the last check) is incomplete, in every release's
    /// wording; a fixture's own `include_str!` of a missing file points at
    /// the macro, so it is the fixture's diagnostic.
    #[test]
    fn an_unreadable_fixture_is_incomplete() {
        for message in [
            "couldn't read `/p/tests/compile_fail/x.rs`: No such file or directory (os error 2)",
            "couldn't find file `/p/tests/compile_fail/x.rs`",
            "permission denied when opening file `/p/tests/compile_fail/x.rs`",
            "`/p/tests/compile_fail/x.rs` is a directory",
        ] {
            let error = diagnostic_line("error", None, message, false, &[]);
            match failed(&[error, summary()]) {
                Assessment::Incomplete { cause } => {
                    assert!(
                        cause.starts_with("rustc could not read the fixture ("),
                        "{cause}"
                    );
                    assert!(cause.contains(message), "{cause}");
                }
                other => panic!("{message}: expected Incomplete, got {other:?}"),
            }
        }
        let include = source_error(
            None,
            "couldn't read `/p/tests/compile_fail/missing.txt`: No such file or directory (os error 2)",
        );
        assert_eq!(
            failed(&[include, summary()]),
            Assessment::Compiled { failed: true }
        );
    }

    /// No error besides rustc's closing summary: rustc failed before it
    /// compiled anything, or the errors that summary counts never arrived.
    #[test]
    fn a_failure_without_an_error_is_an_environment_failure() {
        let plain = "error: Failed to load argument file: IO Error: /t/args: No such file";
        let warning = diagnostic_line(
            "warning",
            Some("E0463"),
            "can't find crate for `consumer`",
            true,
            &[],
        );
        for lines in [
            vec![plain.to_string()],
            vec![],
            vec![summary()],
            vec![warning, summary()],
        ] {
            match failed(&lines) {
                Assessment::Environment { cause, diagnostics } => {
                    assert_eq!(cause, CrateLoadCause::NoDiagnostic, "{lines:?}");
                    assert_eq!(
                        diagnostics,
                        parse(lines.join("\n").as_bytes()).unwrap().rendered(),
                        "the whole output is kept"
                    );
                }
                other => panic!("{lines:?}: expected NoDiagnostic, got {other:?}"),
            }
        }
    }

    /// Ordinary source errors are the fixture's own: a codeless
    /// `compile_error!`, a fixture's `extern crate` of a crate lihaaf does
    /// not supply, type errors with ordinary notes, and spanless errors a
    /// fixture provokes on purpose (`#![no_std]` without a panic handler).
    #[test]
    fn fixture_diagnostics_stay_the_fixtures() {
        for error in [
            source_error(None, "custom error from compile_error!"),
            source_error(Some("E0463"), "can't find crate for `not_a_real_crate`"),
            source_error(
                Some("E0433"),
                "failed to resolve: use of unresolved module `foo`",
            ),
            diagnostic_line(
                "error",
                Some("E0308"),
                "mismatched types",
                true,
                &[("note", "expected struct `consumer::Marker`", true)],
            ),
            diagnostic_line(
                "error",
                None,
                "`#[panic_handler]` function required, but not found",
                false,
                &[],
            ),
        ] {
            assert_eq!(
                failed(&[error.clone(), "plain text".into(), summary()]),
                Assessment::Compiled { failed: true },
                "{error}"
            );
        }
    }

    #[test]
    fn only_the_offending_rendered_text_is_kept() {
        let assessment = failed(&[
            source_error(Some("E0463"), "can't find crate for `consumer`"),
            source_error(Some("E0308"), "mismatched types"),
            source_error(
                Some("E0786"),
                "found invalid metadata files for crate `consumer`",
            ),
            diagnostic_line(
                "error",
                None,
                "aborting due to 3 previous errors",
                false,
                &[],
            ),
        ]);
        assert_eq!(
            assessment,
            Assessment::Environment {
                cause: CrateLoadCause::MissingCrate,
                diagnostics: "error[E0463]: can't find crate for `consumer`\n\
                              error[E0786]: found invalid metadata files for crate `consumer`\n"
                    .into(),
            }
        );
    }
}
