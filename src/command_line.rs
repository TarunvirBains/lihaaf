//! Shell renderings of the commands lihaaf runs.
//!
//! Every message that shows a Cargo or rustc run — a failed build's
//! `invocation:` line, the rustc invocation `--verbose` prints for each
//! fixture — is rendered here from the [`Command`] lihaaf actually runs,
//! never assembled separately from it: the directory it runs in, the
//! environment changes, the program, and every argument. Each word is
//! quoted for a POSIX shell (`sh`, `bash`, `zsh`, `ksh`), so pasting the
//! line runs the same program with the same arguments in the same
//! directory, whatever the paths and values contain.
//!
//! The rendering assumes a POSIX shell. A word that is not valid Unicode,
//! or that holds a control character (the `\x1f` separators of
//! `CARGO_ENCODED_RUSTFLAGS`, say), is written in ANSI-C quoting
//! (`$'...'`), which `bash`, `zsh`, and `ksh` read but a plain `sh` may
//! not.

use std::ffi::OsStr;
use std::fmt::Write as _;
use std::process::Command;

/// `cmd` as one line for a POSIX shell: `cd <dir> && ` when the command
/// has a working directory, then `env -u <NAME> ...` for each variable it
/// removes, `NAME=<value>` for each it sets, the program, and its
/// arguments, every word quoted by [`quote`]. Environment changes appear
/// in the order [`Command::get_envs`] reports them (sorted by name).
pub(crate) fn render(cmd: &Command) -> String {
    let mut line = String::new();
    if let Some(dir) = cmd.get_current_dir() {
        let _ = write!(line, "cd {} && ", quote(dir.as_os_str()));
    }
    let mut removed = Vec::new();
    let mut set = Vec::new();
    for (name, value) in cmd.get_envs() {
        match value {
            None => removed.push(name),
            Some(value) => set.push((name, value)),
        }
    }
    if !removed.is_empty() {
        line.push_str("env");
        for name in &removed {
            let _ = write!(line, " -u {}", quote(name));
        }
        line.push(' ');
    }
    for (name, value) in &set {
        // A variable name is a plain word; quoting it would turn the
        // assignment into a command name.
        let _ = write!(line, "{}={} ", name.to_string_lossy(), quote(value));
    }
    line.push_str(&quote_program(cmd.get_program()));
    for arg in cmd.get_args() {
        line.push(' ');
        line.push_str(&quote(arg));
    }
    line
}

/// [`quote`] for a command's first word, which a shell would read as an
/// assignment if it contained an unquoted `=`.
fn quote_program(program: &OsStr) -> String {
    let quoted = quote(program);
    if quoted.contains('=') && !quoted.starts_with('\'') && !quoted.starts_with("$'") {
        format!("'{quoted}'")
    } else {
        quoted
    }
}

/// `word` as one POSIX-shell word that reads back as exactly `word`:
///
/// - as written when it is non-empty and every character is an ASCII
///   letter, digit, or one of `_ - + . / : = @ % ,` — none of which a
///   shell treats specially;
/// - in single quotes otherwise, with each `'` written `'\''`, when it is
///   valid Unicode without control characters;
/// - in ANSI-C quoting (`$'...'`) when it holds a control character or
///   bytes that are not Unicode: `\` and `'` are escaped, and every
///   control character or non-Unicode byte becomes `\xHH`.
pub(crate) fn quote(word: &OsStr) -> String {
    match word.to_str() {
        Some(text) if !text.is_empty() && text.bytes().all(is_plain) => text.to_string(),
        Some(text) if !text.chars().any(char::is_control) => {
            format!("'{}'", text.replace('\'', "'\\''"))
        }
        _ => ansi_c_quoted(word),
    }
}

/// Characters a POSIX shell never treats specially in a word.
fn is_plain(byte: u8) -> bool {
    byte.is_ascii_alphanumeric()
        || matches!(
            byte,
            b'_' | b'-' | b'+' | b'.' | b'/' | b':' | b'=' | b'@' | b'%' | b','
        )
}

/// `word` in ANSI-C quoting (see [`quote`]).
fn ansi_c_quoted(word: &OsStr) -> String {
    let mut quoted = String::from("$'");
    for chunk in word_bytes(word).utf8_chunks() {
        for c in chunk.valid().chars() {
            match c {
                '\\' => quoted.push_str("\\\\"),
                '\'' => quoted.push_str("\\'"),
                c if c.is_control() && u32::from(c) < 0x80 => {
                    let _ = write!(quoted, "\\x{:02x}", u32::from(c));
                }
                c if c.is_control() => {
                    // A control character beyond ASCII, as its UTF-8 bytes.
                    let mut buffer = [0u8; 4];
                    for byte in c.encode_utf8(&mut buffer).bytes() {
                        let _ = write!(quoted, "\\x{byte:02x}");
                    }
                }
                c => quoted.push(c),
            }
        }
        for byte in chunk.invalid() {
            let _ = write!(quoted, "\\x{byte:02x}");
        }
    }
    quoted.push('\'');
    quoted
}

/// The bytes of `word`: exactly on Unix; elsewhere its Unicode form,
/// where every word lihaaf renders is Unicode.
#[cfg(unix)]
fn word_bytes(word: &OsStr) -> std::borrow::Cow<'_, [u8]> {
    use std::os::unix::ffi::OsStrExt;
    std::borrow::Cow::Borrowed(word.as_bytes())
}

/// The bytes of `word`: exactly on Unix; elsewhere its Unicode form,
/// where every word lihaaf renders is Unicode.
#[cfg(not(unix))]
fn word_bytes(word: &OsStr) -> std::borrow::Cow<'_, [u8]> {
    match word.to_string_lossy() {
        std::borrow::Cow::Borrowed(text) => std::borrow::Cow::Borrowed(text.as_bytes()),
        std::borrow::Cow::Owned(text) => std::borrow::Cow::Owned(text.into_bytes()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::OsString;

    #[test]
    fn plain_words_stay_as_written_and_others_are_quoted() {
        let q = |s: &str| quote(OsStr::new(s));
        assert_eq!(
            q("--extern=consumer=/t/libconsumer.so"),
            "--extern=consumer=/t/libconsumer.so"
        );
        assert_eq!(q("a b"), "'a b'");
        assert_eq!(q(""), "''");
        assert_eq!(q("it's"), "'it'\\''s'");
        assert_eq!(q("$HOME"), "'$HOME'");
        assert_eq!(q("`id`"), "'`id`'");
        assert_eq!(q("~x"), "'~x'");
        assert_eq!(q("--cfg=feature=\"x\""), "'--cfg=feature=\"x\"'");
        assert_eq!(q("-C\x1fprefer-dynamic"), "$'-C\\x1fprefer-dynamic'");
        assert_eq!(q("a\nb"), "$'a\\x0ab'");
        assert_eq!(q("C:\\dir 'x'\t"), "$'C:\\\\dir \\'x\\'\\x09'");
    }

    #[test]
    fn a_program_with_an_equals_sign_is_never_an_assignment() {
        let cmd = Command::new("a=b");
        assert_eq!(render(&cmd), "'a=b'");
    }

    #[test]
    fn the_line_names_directory_environment_program_and_arguments() {
        let mut cmd = Command::new("cargo");
        cmd.current_dir("/w/my project")
            .env("RUSTC", "/opt/rust/bin/rustc")
            .env("CARGO_ENCODED_RUSTFLAGS", "-C\x1fprefer-dynamic")
            .env_remove("RUSTFLAGS")
            .args(["build", "--manifest-path", "/w/my project/Cargo.toml"]);
        assert_eq!(
            render(&cmd),
            "cd '/w/my project' && env -u RUSTFLAGS \
             CARGO_ENCODED_RUSTFLAGS=$'-C\\x1fprefer-dynamic' RUSTC=/opt/rust/bin/rustc cargo \
             build --manifest-path '/w/my project/Cargo.toml'"
        );
    }

    /// Pasting the line into bash runs the program with exactly the
    /// arguments, environment, and directory of the command, whatever
    /// the words hold: spaces, quotes, `$`, backticks, newlines, the
    /// `\x1f` separator, and (on Unix) bytes that are not Unicode.
    #[cfg(unix)]
    #[test]
    fn the_line_pastes_into_bash_and_runs_the_same_command() {
        use std::os::unix::ffi::{OsStrExt, OsStringExt};

        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path().join("dir with 'quote' and $x");
        std::fs::create_dir(&cwd).unwrap();
        let tricky: Vec<OsString> = vec![
            OsString::from("plain"),
            OsString::from("two words"),
            OsString::from("it's \"quoted\""),
            OsString::from("$HOME `id` $(id) \\ back"),
            OsString::from("line\nbreak"),
            OsString::from("-C\x1fprefer-dynamic"),
            OsString::from(""),
            OsString::from_vec(vec![b'n', 0xff, b'u', 0x80]),
        ];
        let script = "printf '%s\\0' \"$PWD\" \"$PROBE_VALUE\"; printf '%s\\0' \"$@\"";
        let mut cmd = Command::new("bash");
        cmd.current_dir(&cwd)
            .env("PROBE_VALUE", "value with 'quote' and $x")
            .env_remove("PROBE_GONE")
            .arg("-c")
            .arg(script)
            .arg("bash")
            .args(&tricky);
        let line = render(&cmd);
        let output = Command::new("bash")
            .arg("-c")
            .arg(&line)
            .env("PROBE_GONE", "set")
            .output()
            .unwrap();
        assert!(output.status.success(), "{line}: {output:?}");
        let words: Vec<&[u8]> = output.stdout.split(|b| *b == 0).collect();
        assert_eq!(words[0], cwd.as_os_str().as_bytes(), "{line}");
        assert_eq!(words[1], b"value with 'quote' and $x", "{line}");
        for (index, word) in tricky.iter().enumerate() {
            assert_eq!(
                words[2 + index],
                word.as_bytes(),
                "argument {index} of {line}"
            );
        }
    }
}
