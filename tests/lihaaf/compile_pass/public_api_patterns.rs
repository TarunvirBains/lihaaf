// Compile_pass fixture: a downstream crate uses lihaaf's public Rust API
// the way the stability policy says it can — wildcard arms on the
// non-exhaustive enums, `..` in patterns that name a variant's fields,
// the frozen `Error::Session(outcome)` tuple pattern, values built
// through `cli::parse_from` and adjusted through public fields, and the
// status the binary exits with. A change that broke any of these forms
// fails this fixture. It is compiled, never run.

use lihaaf::{Error, ExitCode, Outcome, Verdict};

fn process_status(error: &Error) -> u8 {
    match error {
        Error::Session(outcome) => outcome.exit_code() as u8,
        Error::Interrupted {
            outcome, report, ..
        } => {
            let _ = report.unfinished.len();
            outcome.exit_code() as u8
        }
        Error::Cli { clap_exit_code, .. } => *clap_exit_code as u8,
        other => other.process_exit_status(),
    }
}

fn describe(outcome: &Outcome) -> &str {
    match outcome {
        Outcome::ConfigInvalid { message, .. } => message,
        _ => "another session outcome",
    }
}

fn detail(verdict: &Verdict) -> Option<&str> {
    match verdict {
        Verdict::SnapshotDiff { diff, .. } => Some(diff),
        Verdict::WorkerCrashed { cause, .. } => Some(cause),
        _ => None,
    }
}

fn exit_name(code: ExitCode) -> &'static str {
    match code {
        ExitCode::Ok => "OK",
        _ => code.name(),
    }
}

fn main() {
    let argv = vec!["cargo-lihaaf".to_string(), "-j".to_string(), "2".to_string()];
    let mut cli = lihaaf::cli::parse_from(argv).expect("a valid command line");
    cli.quiet = true;
    match lihaaf::run(cli) {
        Ok(report) => {
            let _ = exit_name(report.exit_code());
            for result in &report.results {
                let _ = detail(&result.verdict);
            }
        }
        Err(error) => {
            if let Error::Session(outcome) = &error {
                let _ = describe(outcome);
            }
            std::process::exit(i32::from(process_status(&error)));
        }
    }
}
