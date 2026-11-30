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
    /// Generate a TLA+ model per entity, run the model checker on it, and
    /// report each promise. Exits 0 when every promise holds, 1 when one is
    /// violated, 2 on an error.
    Check {
        /// Project root: the directory with `prisma/schema.prisma` and `anabasis.toml`.
        project: PathBuf,
        /// Model checker: everystate (`ANABASIS_EVERYSTATE` or PATH), or TLC
        /// (`ANABASIS_TLC_JAR`, run by `ANABASIS_JAVA`, `$JAVA_HOME/bin/java` or `java`).
        #[arg(long, value_enum, default_value_t = CheckerArg::Everystate)]
        checker: CheckerArg,
        /// Keep the generated `.tla` and `.cfg` files in this directory.
        #[arg(long)]
        out: Option<PathBuf>,
        /// Output format.
        #[arg(long, value_enum, default_value_t = ReportFormat::Text)]
        format: ReportFormat,
    },
}

#[derive(Clone, Copy, ValueEnum)]
enum CheckerArg {
    Everystate,
    Tlc,
}

#[derive(Clone, Copy, ValueEnum)]
enum ReportFormat {
    /// For people: verdicts, offending writes and one counterexample each.
    Text,
    /// Everything, including every counterexample.
    Json,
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
        Command::Check {
            project,
            checker,
            out,
            format,
        } => {
            let checker = match checker {
                CheckerArg::Everystate => Ok(anabasis::check::Checker::everystate()),
                CheckerArg::Tlc => anabasis::check::Checker::tlc(),
            };
            let report = checker.and_then(|c| anabasis::check_project(&project, c, out));
            match report {
                Ok(report) => {
                    match format {
                        ReportFormat::Text => {
                            print!("{}", anabasis::check::report::render(&report))
                        }
                        ReportFormat::Json => match serde_json::to_string_pretty(&report) {
                            Ok(json) => println!("{json}"),
                            Err(e) => {
                                eprintln!("cannot serialize the report: {e}");
                                return ExitCode::from(2);
                            }
                        },
                    }
                    if report.violated() {
                        ExitCode::FAILURE
                    } else {
                        ExitCode::SUCCESS
                    }
                }
                Err(report) => {
                    eprintln!("{report:?}");
                    ExitCode::from(2)
                }
            }
        }
    }
}
