//! Whether a `[target.<platform>.*]` dependency declaration applies to the
//! target a suite builds for, decided as Cargo decides it.
//!
//! Cargo compiles a declaration made under `[target.'cfg(...)'.dependencies]`
//! (or `[target.<triple>.dependencies]`) only when its platform matches the
//! target of the build. lihaaf builds every suite for the host triple
//! (`--target <host>`), so a declaration fixtures may receive is one whose
//! platform matches that triple. The match is computed from what Cargo
//! computes it from: the triple itself for a triple name, and for a `cfg(...)`
//! expression the target configuration rustc prints (`rustc --print cfg`)
//! with the compiler flags of the build — a `--cfg` flag lihaaf passes to
//! the build enables the declarations that name it, as it does for Cargo.
//!
//! The expression grammar is Cargo's (`cargo-platform`): `cfg(<predicate>)`,
//! where a predicate is an identifier, `<identifier> = "<string>"`, or
//! `all(...)`, `any(...)`, or `not(...)` of predicates separated by commas
//! (a trailing comma allowed). Strings have no escapes. Nothing is matched
//! with a pattern language: the expression is parsed byte by byte.

use std::collections::BTreeSet;
use std::ffi::OsString;

/// The target a suite builds for, as `[target.<platform>]` declarations are
/// matched against it.
#[derive(Debug, Clone)]
pub(crate) struct TargetPlatform {
    /// The target triple (lihaaf builds for the host).
    triple: String,
    /// The target's configuration as `rustc --print cfg` prints it for the
    /// build's flags, or why it could not be read: only a `cfg(...)`
    /// platform needs it.
    cfg: Result<Cfg, String>,
}

/// A target configuration: the names (`unix`) and key-value pairs
/// (`target_os="linux"`) rustc reports.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct Cfg {
    names: BTreeSet<String>,
    pairs: BTreeSet<(String, String)>,
}

impl TargetPlatform {
    /// Query rustc for the configuration of `toolchain`'s host target under
    /// `rustflags`, the flags every suite build passes: `rustc --print cfg
    /// --target <host> <flags>`, run where the session runs its compilers.
    /// A query that fails is recorded, not returned: it matters only for a
    /// `cfg(...)` declaration an entry names (see [`Self::applies`]).
    pub(crate) fn query(
        toolchain: &crate::toolchain::Toolchain,
        rustflags: &crate::cargo_probe::SuiteRustflags,
    ) -> Self {
        let mut cmd = crate::toolchain::rustc_command_in(&toolchain.rustc, &toolchain.cwd);
        cmd.arg("--print")
            .arg("cfg")
            .arg("--target")
            .arg(&toolchain.host)
            .args(rustflags.flags().map(OsString::from));
        let invocation = crate::command_line::render(&cmd);
        let cfg = match cmd.output() {
            Err(e) => Err(format!("`{invocation}` could not run: {e}")),
            Ok(output) if !output.status.success() => Err(format!(
                "`{invocation}` exited {}: {}",
                output.status,
                String::from_utf8_lossy(&output.stderr).trim_end()
            )),
            Ok(output) => match std::str::from_utf8(&output.stdout) {
                Ok(text) => Cfg::parse(text).map_err(|why| format!("`{invocation}` printed {why}")),
                Err(_) => Err(format!("`{invocation}` printed text that is not UTF-8")),
            },
        };
        Self {
            triple: toolchain.host.clone(),
            cfg,
        }
    }

    /// The platform for `triple` whose configuration rustc printed as
    /// `print_cfg`, for tests.
    #[cfg(test)]
    pub(crate) fn from_print_cfg(triple: &str, print_cfg: &str) -> Self {
        Self {
            triple: triple.to_string(),
            cfg: Cfg::parse(print_cfg),
        }
    }

    /// A Linux x86-64 host, for tests.
    #[cfg(test)]
    pub(crate) fn linux_for_tests() -> Self {
        Self::from_print_cfg(
            "x86_64-unknown-linux-gnu",
            "debug_assertions\npanic=\"unwind\"\ntarget_arch=\"x86_64\"\n\
             target_endian=\"little\"\ntarget_env=\"gnu\"\ntarget_family=\"unix\"\n\
             target_feature=\"fxsr\"\ntarget_feature=\"sse\"\ntarget_feature=\"sse2\"\n\
             target_os=\"linux\"\ntarget_pointer_width=\"64\"\ntarget_vendor=\"unknown\"\nunix\n",
        )
    }

    /// The target triple.
    pub(crate) fn triple(&self) -> &str {
        &self.triple
    }

    /// Whether a declaration made for `platform` — the `target` of a
    /// dependency as `cargo metadata` reports it, a target triple or a
    /// `cfg(...)` expression — is compiled for this target.
    ///
    /// # Errors
    ///
    /// Why that cannot be told: the expression does not parse, or the
    /// target's configuration could not be read.
    pub(crate) fn applies(&self, platform: &str) -> Result<bool, String> {
        let unreadable =
            |why: &str| format!("`{platform}` is not a platform lihaaf can read: {why}");
        let Some(expression) = platform.trim().strip_prefix("cfg(") else {
            return Ok(platform.trim() == self.triple);
        };
        let expression = expression
            .strip_suffix(')')
            .ok_or_else(|| unreadable("a `cfg(` without its closing `)`"))?;
        let predicate = Parser::new(expression)
            .whole()
            .map_err(|why| unreadable(&why))?;
        let cfg = self.cfg.as_ref().map_err(|why| {
            format!(
                "lihaaf could not read the configuration of {} to match `{platform}` against: \
                 {why}",
                self.triple
            )
        })?;
        Ok(predicate.holds(cfg))
    }
}

impl Cfg {
    /// The configuration `rustc --print cfg` printed: one name, or
    /// `key="value"`, per line.
    fn parse(text: &str) -> Result<Self, String> {
        let mut cfg = Self::default();
        for line in text.lines().map(str::trim).filter(|line| !line.is_empty()) {
            match line.split_once('=') {
                None if is_identifier(line) => {
                    cfg.names.insert(line.to_string());
                }
                Some((key, value)) if is_identifier(key.trim()) => {
                    let value = value
                        .trim()
                        .strip_prefix('"')
                        .and_then(|value| value.strip_suffix('"'))
                        .ok_or_else(|| format!("a line that is no configuration: `{line}`"))?;
                    cfg.pairs
                        .insert((key.trim().to_string(), value.to_string()));
                }
                _ => return Err(format!("a line that is no configuration: `{line}`")),
            }
        }
        Ok(cfg)
    }
}

/// Whether `text` is a cfg identifier: a letter or `_`, then letters,
/// digits, and `_` (Rust's identifiers, which Unicode letters may be).
fn is_identifier(text: &str) -> bool {
    let mut chars = text.chars();
    chars
        .next()
        .is_some_and(|first| first.is_alphabetic() || first == '_')
        && chars.all(|c| c.is_alphanumeric() || c == '_')
}

/// A parsed `cfg(...)` predicate.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Predicate {
    /// `name`.
    Name(String),
    /// `key = "value"`.
    Pair(String, String),
    /// `all(...)`: every one holds (true when empty).
    All(Vec<Predicate>),
    /// `any(...)`: one holds (false when empty).
    Any(Vec<Predicate>),
    /// `not(...)`.
    Not(Box<Predicate>),
}

impl Predicate {
    fn holds(&self, cfg: &Cfg) -> bool {
        match self {
            Self::Name(name) => cfg.names.contains(name),
            Self::Pair(key, value) => cfg.pairs.contains(&(key.clone(), value.clone())),
            Self::All(all) => all.iter().all(|p| p.holds(cfg)),
            Self::Any(any) => any.iter().any(|p| p.holds(cfg)),
            Self::Not(not) => !not.holds(cfg),
        }
    }
}

/// A recursive-descent parser over one `cfg(...)` expression's inside.
struct Parser<'a> {
    rest: &'a str,
}

impl<'a> Parser<'a> {
    fn new(text: &'a str) -> Self {
        Self { rest: text }
    }

    /// The one predicate the whole text is.
    fn whole(mut self) -> Result<Predicate, String> {
        let predicate = self.predicate()?;
        self.skip_space();
        if self.rest.is_empty() {
            Ok(predicate)
        } else {
            Err(format!("unexpected `{}`", self.rest))
        }
    }

    fn skip_space(&mut self) {
        self.rest = self.rest.trim_start();
    }

    /// Consume `token` (after whitespace), or say so.
    fn eat(&mut self, token: char) -> bool {
        self.skip_space();
        match self.rest.strip_prefix(token) {
            Some(rest) => {
                self.rest = rest;
                true
            }
            None => false,
        }
    }

    fn identifier(&mut self) -> Result<String, String> {
        self.skip_space();
        // A raw identifier names what the identifier without `r#` names.
        let text = self.rest.strip_prefix("r#").unwrap_or(self.rest);
        let end = text
            .char_indices()
            .find(|&(index, c)| {
                !(c.is_alphanumeric() || c == '_') || (index == 0 && c.is_numeric())
            })
            .map_or(text.len(), |(index, _)| index);
        let (identifier, rest) = text.split_at(end);
        if identifier.is_empty() {
            return Err(format!("an identifier expected at `{}`", self.rest));
        }
        self.rest = rest;
        Ok(identifier.to_string())
    }

    fn string(&mut self) -> Result<String, String> {
        self.skip_space();
        let inner = self
            .rest
            .strip_prefix('"')
            .ok_or_else(|| format!("a string expected at `{}`", self.rest))?;
        let (value, rest) = inner
            .split_once('"')
            .ok_or_else(|| "an unterminated string".to_string())?;
        self.rest = rest;
        Ok(value.to_string())
    }

    fn predicate(&mut self) -> Result<Predicate, String> {
        let identifier = self.identifier()?;
        if self.eat('(') {
            let mut list = Vec::new();
            loop {
                if self.eat(')') {
                    break;
                }
                list.push(self.predicate()?);
                if !self.eat(',') {
                    if self.eat(')') {
                        break;
                    }
                    return Err(format!("`,` or `)` expected at `{}`", self.rest));
                }
            }
            return match identifier.as_str() {
                "all" => Ok(Predicate::All(list)),
                "any" => Ok(Predicate::Any(list)),
                "not" if list.len() == 1 => {
                    Ok(Predicate::Not(Box::new(list.pop().ok_or_else(|| {
                        "`not()` takes one predicate".to_string()
                    })?)))
                }
                "not" => Err("`not()` takes one predicate".to_string()),
                other => Err(format!("`{other}(...)` is no cfg operator")),
            };
        }
        if self.eat('=') {
            let value = self.string()?;
            return Ok(Predicate::Pair(identifier, value));
        }
        Ok(Predicate::Name(identifier))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Triples match exactly; `cfg(...)` expressions match the target's
    /// configuration, with Cargo's grammar.
    #[test]
    fn platforms_apply_as_cargo_matches_them() {
        let linux = TargetPlatform::linux_for_tests();
        for (platform, applies) in [
            ("x86_64-unknown-linux-gnu", true),
            ("x86_64-pc-windows-msvc", false),
            ("cfg(unix)", true),
            ("cfg(windows)", false),
            ("cfg(target_os = \"linux\")", true),
            ("cfg(target_os=\"macos\")", false),
            ("cfg(not(windows))", true),
            ("cfg(all(unix, target_pointer_width = \"64\"))", true),
            ("cfg(all(unix, target_pointer_width = \"32\"))", false),
            ("cfg(any(windows, target_feature = \"sse2\",))", true),
            ("cfg(any())", false),
            ("cfg(all())", true),
            ("cfg( r#unix )", true),
            ("cfg(feature = \"std\")", false),
        ] {
            assert_eq!(linux.applies(platform), Ok(applies), "{platform}");
        }
    }

    /// An expression lihaaf cannot read, and a configuration it could not
    /// query, leave applicability unknown rather than guessed; a triple
    /// needs no configuration.
    #[test]
    fn what_cannot_be_read_is_an_error() {
        let linux = TargetPlatform::linux_for_tests();
        for platform in [
            "cfg(unix",
            "cfg(not(unix, windows))",
            "cfg(target_os = linux)",
            "cfg(maybe(unix))",
            "cfg(unix windows)",
            "cfg(target_os = \"linux)",
        ] {
            let why = linux.applies(platform).unwrap_err();
            assert!(why.contains("is not a platform lihaaf can read"), "{why}");
        }
        let unread = TargetPlatform {
            triple: "x86_64-unknown-linux-gnu".into(),
            cfg: Err("rustc failed".into()),
        };
        let why = unread.applies("cfg(unix)").unwrap_err();
        assert!(why.contains("rustc failed"), "{why}");
        assert_eq!(unread.applies("x86_64-unknown-linux-gnu"), Ok(true));
        assert!(Cfg::parse("unix\nnot a line\n").is_err());
        assert!(Cfg::parse("target_os=linux\n").is_err());
    }

    /// The query asks the session's compiler with the build's flags: a
    /// `--cfg` flag the suites are built with enables the declarations
    /// that name it.
    #[test]
    fn the_query_reads_the_compilers_configuration_with_the_builds_flags() {
        let toolchain = crate::toolchain::Toolchain::for_tests();
        let flags = crate::cargo_probe::SuiteRustflags::new("--cfg\x1flihaaf_platform_probe");
        let platform = TargetPlatform::query(&toolchain, &flags);
        assert_eq!(platform.triple(), toolchain.host);
        assert_eq!(platform.applies("cfg(lihaaf_platform_probe)"), Ok(true));
        assert_eq!(
            platform.applies("cfg(not(lihaaf_platform_probe))"),
            Ok(false)
        );
        // The test toolchain's host is x86-64 Linux.
        assert_eq!(platform.applies("cfg(target_arch = \"x86_64\")"), Ok(true));
        assert_eq!(platform.applies("cfg(windows)"), Ok(false));
    }
}
