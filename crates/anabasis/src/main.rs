use std::path::PathBuf;
use std::process::ExitCode;

use clap::{Parser, Subcommand, ValueEnum};

/// Derives a TLA+ model from a NestJS + Prisma backend and checks promises against it.
#[derive(Parser)]
#[command(version, about)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Print what the extractor sees in a project: the IR as JSON, or one
    /// state diagram per entity as Markdown with Mermaid blocks.
    Extract {
        /// Project root: the directory with `prisma/schema.prisma` and `anabasis.toml`.
        project: PathBuf,
        /// Output format.
        #[arg(long, value_enum, default_value_t = Format::Json)]
        format: Format,
    },
    /// Generate the TLA+ model, run the model checker, and report each promise.
    Check {
        /// Project root: the directory with `prisma/schema.prisma` and `anabasis.toml`.
        project: PathBuf,
    },
}

#[derive(Clone, Copy, ValueEnum)]
enum Format {
    /// The intermediate representation (docs/ir.md).
    Json,
    /// Markdown: a Mermaid state diagram per entity, then what is not covered.
    Mermaid,
}

fn main() -> ExitCode {
    match Cli::parse().command {
        Command::Extract { project, format } => match anabasis::extract(&project) {
            Ok(ir) => {
                match format {
                    Format::Json => match serde_json::to_string_pretty(&ir) {
                        Ok(json) => println!("{json}"),
                        Err(e) => {
                            eprintln!("cannot serialize the IR: {e}");
                            return ExitCode::FAILURE;
                        }
                    },
                    Format::Mermaid => print!("{}", anabasis::mermaid::render(&ir)),
                }
                ExitCode::SUCCESS
            }
            Err(report) => {
                eprintln!("{report:?}");
                ExitCode::FAILURE
            }
        },
        Command::Check { .. } => {
            eprintln!("not implemented yet: this command lands in milestone M2");
            ExitCode::from(2)
        }
    }
}
