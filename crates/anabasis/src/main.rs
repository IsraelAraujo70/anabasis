use std::process::ExitCode;

fn main() -> ExitCode {
    ExitCode::from(anabasis::cli::run_from_env())
}
