// Compile_fail fixture: lihaaf's public structs and the fields of its enum
// variants are `#[non_exhaustive]`, so a downstream crate cannot build
// them with a literal — values come from `cli::parse_from`,
// `config::parse`, deserialization, or `run`, which validate them, and a
// later release can add fields. Each literal below must stay an error.

fn main() {
    let _ = lihaaf::verdict::CleanupFailure {
        path: std::path::PathBuf::new(),
        message: String::new(),
    };
    let _ = lihaaf::Outcome::ConfigInvalid {
        message: String::new(),
    };
    let _ = lihaaf::Error::Cli {
        clap_exit_code: 2,
        message: String::new(),
    };
}
