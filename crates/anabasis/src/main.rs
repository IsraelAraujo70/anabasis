use std::path::PathBuf;
use std::process::ExitCode;

use clap::{Parser, Subcommand};

/// Derives a TLA+ model from a NestJS + Prisma backend and checks promises against it.
#[derive(Parser)]
#[command(version, about)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Print the intermediate representation extracted from a project, as JSON.
    Extract {
        /// Project root: the directory with `prisma/schema.prisma` and `anabasis.toml`.
        project: PathBuf,
    },
    /// Generate the TLA+ model, run the model checker, and report each promise.
    Check {
        /// Project root: the directory with `prisma/schema.prisma` and `anabasis.toml`.
        project: PathBuf,
    },
}

fn main() -> ExitCode {
    let milestone = match Cli::parse().command {
        Command::Extract { .. } => "M1",
        Command::Check { .. } => "M2",
    };
    eprintln!("not implemented yet: this command lands in milestone {milestone}");
    ExitCode::from(2)
}
