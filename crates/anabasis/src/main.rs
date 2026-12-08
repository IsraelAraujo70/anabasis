use std::path::PathBuf;
use std::process::ExitCode;

use clap::{Parser, Subcommand, ValueEnum};

#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

/// Derives a TLA+ model from a NestJS + Prisma backend and checks promises against it.
#[derive(Parser)]
#[command(version, about)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Write `anabasis.d.ts` (the declarations of `promise`, `step` and `cut`),
    /// `anabasis.trace.ts` (the instrumentation for `conform`) and, when there
    /// is none, a starter `anabasis.promises.ts` into a project.
    Init {
        /// Project root: the directory with `prisma/schema.prisma`.
        project: PathBuf,
    },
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
    /// report each promise. Exits 0 when every promise holds (with a baseline,
    /// `anabasis.baseline.toml`: when no finding is new), 1 when one is
    /// violated, 2 on an error, and otherwise 3 (`[check.budget] exit`) when
    /// a model went over its budget and is not covered.
    Check {
        /// Project root: the directory with `prisma/schema.prisma` and `anabasis.toml`.
        project: PathBuf,
        /// Model checker: everystate (built in), or TLC
        /// (`ANABASIS_TLC_JAR`, run by `ANABASIS_JAVA`, `$JAVA_HOME/bin/java` or `java`).
        #[arg(long, value_enum, default_value_t = CheckerArg::Everystate)]
        checker: CheckerArg,
        /// Keep the generated `.tla` and `.cfg` files in this directory.
        #[arg(long)]
        out: Option<PathBuf>,
        /// Output format.
        #[arg(long, value_enum, default_value_t = CheckFormat::Text)]
        format: CheckFormat,
        /// Check only the entities whose model may differ from the one at
        /// the merge base of REF and HEAD, uncommitted changes included
        /// (`HEAD` for those alone). Needs the project in a git repository.
        #[arg(long, value_name = "REF", conflicts_with = "entity")]
        changed: Option<String>,
        /// Check only this entity (its built-in promises and the user
        /// promises about it). Repeat it for several; the others are listed
        /// as not selected.
        #[arg(long, value_name = "NAME")]
        entity: Vec<String>,
        /// Rewrite `anabasis.baseline.toml` so it accepts every finding of a
        /// full check, keeping each kept entry's `reason`. Exits 0 once written.
        #[arg(long, conflicts_with_all = ["changed", "entity"])]
        update_baseline: bool,
    },
    /// Check that the runs a test recorded with `anabasis.trace.ts` are
    /// behaviours of the project's models, with everystate's `conform`. Exits 0
    /// when every run conforms, 1 when one does not (or a query is outside
    /// the IR), 2 on an error.
    Conform {
        /// Project root: the directory with `prisma/schema.prisma` and `anabasis.toml`.
        project: PathBuf,
        /// The JSONL trace `anabasis.trace.ts` wrote.
        trace: PathBuf,
        /// Keep the generated modules and observations in this directory.
        #[arg(long)]
        out: Option<PathBuf>,
        /// Output format.
        #[arg(long, value_enum, default_value_t = ReportFormat::Text)]
        format: ReportFormat,
    },
    /// Check the project, then check again on every save, only the entities
    /// whose model may have changed. Runs until stopped.
    Watch {
        /// Project root: the directory with `prisma/schema.prisma` and `anabasis.toml`.
        project: PathBuf,
        /// Model checker, as for `check`.
        #[arg(long, value_enum, default_value_t = CheckerArg::Everystate)]
        checker: CheckerArg,
        /// Output format: `json` prints one object per check, on one line.
        #[arg(long, value_enum, default_value_t = ReportFormat::Text)]
        format: ReportFormat,
    },
    /// Run a hand-written TLA+ spec on the built-in checker with TLC's
    /// command line: `anabasis tla Spec.tla -config Spec.cfg [-deadlock]
    /// [-workers N]`. Prints and exits like TLC (`anabasis tla -help`).
    #[command(disable_help_flag = true)]
    Tla {
        /// The spec and TLC's options, as for TLC.
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
    /// Plant one small concurrency bug at a time in the code, check the
    /// project's promises on each mutant with the built-in checker, and report
    /// the mutants no promise noticed. Without a threshold (`--min-score` or
    /// `[mutate] min_score`), exits 0 when every mutant was killed (or no
    /// mutation site was found), 1 when one survived or is not covered, 2 on an
    /// error, and otherwise 3 (`[check.budget] exit`) when one has no verdict.
    /// With a threshold, exits 1 when the overall score is below it, otherwise
    /// 3 when any mutant has no verdict, otherwise 0.
    Mutate {
        /// Project root: the directory with `prisma/schema.prisma` and `anabasis.toml`.
        project: PathBuf,
        /// Output format.
        #[arg(long, value_enum, default_value_t = ReportFormat::Text)]
        format: ReportFormat,
        /// Run only this mutation operator. Repeat it for several.
        #[arg(long, value_name = "NAME")]
        operator: Vec<String>,
        /// Check only the models of this entity. Repeat it for several.
        #[arg(long, value_name = "NAME")]
        entity: Vec<String>,
        /// Minimum overall mutation score percentage (0 to 100) to pass.
        /// Overrides `[mutate] min_score` in `anabasis.toml`.
        #[arg(long, value_name = "PERCENT", allow_hyphen_values = true)]
        min_score: Option<f64>,
        /// Typecheck each mutant with the project's `tsc --noEmit` without
        /// modifying files on disk: `--typecheck` (or `--typecheck=on`) requires
        /// `tsc` and `tsconfig.json`, `--typecheck=auto` runs when available and
        /// skips with a note otherwise, `--typecheck=off` disables it. Overrides
        /// `[mutate] typecheck` in `anabasis.toml`.
        #[arg(
            long,
            value_enum,
            value_name = "MODE",
            num_args = 0..=1,
            require_equals = true,
            default_missing_value = "on"
        )]
        typecheck: Option<TypecheckArg>,
    },
}

impl CheckerArg {
    fn checker(self) -> Result<anabasis::check::Checker, miette::Report> {
        match self {
            CheckerArg::Everystate => Ok(anabasis::check::Checker::everystate()),
            CheckerArg::Tlc => anabasis::check::Checker::tlc(),
        }
    }
}

#[derive(Clone, Copy, ValueEnum)]
enum CheckerArg {
    Everystate,
    Tlc,
}

#[derive(Clone, Copy, ValueEnum)]
enum TypecheckArg {
    Off,
    Auto,
    On,
}

impl From<TypecheckArg> for anabasis::mutate::TypecheckMode {
    fn from(arg: TypecheckArg) -> Self {
        match arg {
            TypecheckArg::Off => anabasis::mutate::TypecheckMode::Off,
            TypecheckArg::Auto => anabasis::mutate::TypecheckMode::Auto,
            TypecheckArg::On => anabasis::mutate::TypecheckMode::On,
        }
    }
}

#[derive(Clone, Copy, ValueEnum)]
enum ReportFormat {
    /// For people: verdicts, offending writes and one counterexample each.
    Text,
    /// Everything, including every counterexample.
    Json,
}

#[derive(Clone, Copy, ValueEnum)]
enum CheckFormat {
    /// For people: verdicts, offending writes and one counterexample each.
    Text,
    /// Everything, including every counterexample.
    Json,
    /// A SARIF 2.1.0 log for code scanning: each violation at its line, with
    /// its counterexamples; the JSON report in the run's properties.
    Sarif,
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
        Command::Init { project } => match anabasis::init(&project) {
            Ok(written) => {
                for path in written {
                    println!("wrote {}", path.display());
                }
                println!(
                    "Add anabasis.promises.ts and anabasis.d.ts to the `include` of your tsconfig, so tsc checks the promises; anabasis.trace.ts records traces in tests for `anabasis conform`."
                );
                ExitCode::SUCCESS
            }
            Err(report) => {
                eprintln!("{report:?}");
                ExitCode::FAILURE
            }
        },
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
            changed,
            entity,
            update_baseline,
        } => {
            if matches!(format, CheckFormat::Sarif) && (changed.is_some() || !entity.is_empty()) {
                // Code scanning would read the entities left unchecked as
                // fixed and close their alerts.
                let flag = if changed.is_some() {
                    "--changed"
                } else {
                    "--entity"
                };
                eprintln!(
                    "--format sarif needs the full check: with {flag}, the entities not checked would have no results, and code scanning would close their alerts as fixed"
                );
                return ExitCode::from(2);
            }
            let report = checker.checker().and_then(|c| match &changed {
                Some(rev) => anabasis::check_changed(&project, c, out, rev),
                None if !entity.is_empty() => anabasis::check_entities(&project, c, out, &entity),
                None if update_baseline => anabasis::update_baseline(&project, c, out),
                None => anabasis::check_project(&project, c, out),
            });
            match report {
                // Code scanning would read a model with no results as fixed
                // and close its alerts.
                Ok(report) if matches!(format, CheckFormat::Sarif) && report.too_large() => {
                    eprintln!(
                        "--format sarif needs every model checked: a model went over its budget (`[check.budget]` in anabasis.toml), so it has no results, and code scanning would close its alerts as fixed; raise the budget or run without --format sarif to see which"
                    );
                    ExitCode::from(2)
                }
                Ok(report) => {
                    let json = match format {
                        CheckFormat::Text => {
                            print!("{}", anabasis::check::report::render(&report));
                            None
                        }
                        CheckFormat::Json => Some(serde_json::to_string_pretty(&report)),
                        CheckFormat::Sarif => match anabasis::sarif_root(&project) {
                            Ok(root) => Some(serde_json::to_string_pretty(
                                &anabasis::check::sarif::render(&report, &root),
                            )),
                            Err(e) => {
                                eprintln!("{e:?}");
                                return ExitCode::from(2);
                            }
                        },
                    };
                    match json {
                        None => {}
                        Some(Ok(json)) => println!("{json}"),
                        Some(Err(e)) => {
                            eprintln!("cannot serialize the report: {e}");
                            return ExitCode::from(2);
                        }
                    }
                    ExitCode::from(report.exit_code())
                }
                Err(report) => {
                    eprintln!("{report:?}");
                    ExitCode::from(2)
                }
            }
        }
        Command::Conform {
            project,
            trace,
            out,
            format,
        } => match anabasis::conform_project(&project, &trace, out) {
            Ok(report) => {
                match format {
                    ReportFormat::Text => print!("{}", anabasis::conform::render(&report)),
                    ReportFormat::Json => match serde_json::to_string_pretty(&report) {
                        Ok(json) => println!("{json}"),
                        Err(e) => {
                            eprintln!("cannot serialize the report: {e}");
                            return ExitCode::from(2);
                        }
                    },
                }
                if report.conforms() {
                    ExitCode::SUCCESS
                } else {
                    ExitCode::FAILURE
                }
            }
            Err(report) => {
                eprintln!("{report:?}");
                ExitCode::from(2)
            }
        },
        Command::Tla { args } => ExitCode::from(anabasis::tla::run(&args)),
        Command::Mutate {
            project,
            format,
            operator,
            entity,
            min_score,
            typecheck,
        } => {
            let mut operators = Vec::with_capacity(operator.len());
            for name in &operator {
                match anabasis::mutate::Operator::named(name) {
                    Some(op) => operators.push(op),
                    None => {
                        let valid: Vec<&str> = anabasis::mutate::Operator::ALL
                            .into_iter()
                            .map(anabasis::mutate::Operator::name)
                            .collect();
                        eprintln!(
                            "--operator {name}: unknown mutation operator (valid: {})",
                            valid.join(", ")
                        );
                        return ExitCode::from(2);
                    }
                }
            }
            let min_score = match min_score {
                Some(v) => match anabasis::mutate::validate_min_score(v, "--min-score") {
                    Ok(v) => Some(v),
                    Err(report) => {
                        eprintln!("{report:?}");
                        return ExitCode::from(2);
                    }
                },
                None => None,
            };
            let options = anabasis::mutate::Options {
                operators,
                entities: entity,
                min_score,
                typecheck: typecheck.map(Into::into),
            };
            match anabasis::mutate::mutate_project(&project, &options) {
                Ok(report) => {
                    match format {
                        ReportFormat::Text => print!("{}", anabasis::mutate::render(&report)),
                        ReportFormat::Json => match serde_json::to_string_pretty(&report) {
                            Ok(json) => println!("{json}"),
                            Err(e) => {
                                eprintln!("cannot serialize the report: {e}");
                                return ExitCode::from(2);
                            }
                        },
                    }
                    ExitCode::from(report.exit_code())
                }
                Err(report) => {
                    eprintln!("{report:?}");
                    ExitCode::from(2)
                }
            }
        }
        Command::Watch {
            project,
            checker,
            format,
        } => {
            let format = match format {
                ReportFormat::Text => anabasis::watch::Format::Text,
                ReportFormat::Json => anabasis::watch::Format::Json,
            };
            match checker
                .checker()
                .and_then(|c| anabasis::watch::run(&project, c, format))
            {
                Ok(never) => match never {},
                Err(report) => {
                    eprintln!("{report:?}");
                    ExitCode::from(2)
                }
            }
        }
    }
}
