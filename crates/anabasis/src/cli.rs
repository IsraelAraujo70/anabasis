//! Command-line interface.
//!
//! Exit codes (consistent across all subcommands):
//! - `0`: pass / valid / kills / completed
//! - `1`: behavior failure / invalid pair / surviving mutant / flaky
//! - `2`: inconclusive / environment error
//! - `3`: invalid input / CLI error / config error / refused mutant
//! - `4`: `explore --require` only: no bug, but a required action was never seen done

use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use clap::{CommandFactory, FromArgMatches, Parser, Subcommand};
use serde::Serialize;

use crate::WorkbenchRun;
use crate::config::{ProjectConfig, PullPolicy};
use crate::containers;
use crate::formal::{self, ModelSummary};
use crate::lifecycle::{
    RunOnceOptions, Workbench, absolutize_path, git, push_unique, resolve_under,
};
use crate::provider;
use crate::removed;
use crate::runner::RunResult;
use crate::spec::{HttpMethod, HttpRequest, ReproductionSpec, Step};
use crate::suite::{SuiteListOutput, SuiteOutput};
use anabasis_runner::mutant_suite::spec_parent_dir;

pub use anabasis_core::exit::{
    EXIT_FAIL, EXIT_INCONCLUSIVE, EXIT_INVALID_INPUT, EXIT_NOT_OBSERVED, EXIT_OK,
};

/// Check a TLA+ model of a backend, hold the running service to it, and keep what breaks as a YAML regression.
#[derive(Debug, Parser)]
#[command(name = "anabasis", version, about)]
pub struct Cli {
    /// Path to project configuration file (defaults to ./anabasis.yaml).
    #[arg(long, global = true, env = "ANABASIS_CONFIG")]
    pub config: Option<PathBuf>,

    /// Working directory for worktrees, slot locks, and evidence.
    #[arg(long, global = true, env = "ANABASIS_WORKDIR")]
    pub workdir: Option<PathBuf>,

    /// Git repository/clone path used for worktrees (Level 2).
    #[arg(long, global = true, env = "ANABASIS_REPO")]
    pub repo: Option<PathBuf>,

    /// Maximum concurrent slots (1..=slots.max).
    #[arg(long, global = true, env = "ANABASIS_SLOTS")]
    pub slots: Option<u8>,

    #[command(subcommand)]
    pub command: Command,
}

#[derive(Debug, Subcommand)]
pub enum Command {
    /// Create anabasis.yaml, a first spec and the coding-agent skill, from what the repository has.
    Init {
        /// Repository directory.
        #[arg(long, default_value = ".")]
        dir: PathBuf,
        /// Where to install the Anabasis SKILL.md.
        #[arg(long, value_enum, default_value_t = crate::init::AgentsTarget::Auto)]
        agents: crate::init::AgentsTarget,
        /// Add the Anabasis MCP server to .mcp.json.
        #[arg(long)]
        mcp: bool,
        /// Configuration level: 1 (a service already running, or one command that starts it) or
        /// 2 (git worktrees, slots, a database per run).
        #[arg(long, default_value_t = 1)]
        level: u8,
        /// Overwrite the existing config, skill, starter spec, or a different .mcp.json entry.
        #[arg(long)]
        force: bool,
    },

    /// Validate anabasis.yaml, a spec or a folder of specs, and their TLA+ models. Starts nothing.
    Validate {
        /// Optional path to a single *.yaml spec file or a suite directory.
        target: Option<PathBuf>,
        /// Skip compiling/validating referenced TLA+ models (.tla/.cfg).
        #[arg(long)]
        no_formal: bool,
        /// Add the requests of each spec, with service, method and path, in the order of its steps.
        #[arg(long, requires = "target")]
        requests: bool,
        /// Say what each flow file or file of tests in PATH covers with `covers(...)`. PATH is a
        /// `.ts` file or a folder, read with its subfolders. Needs no anabasis.yaml and starts nothing.
        #[arg(long, value_name = "PATH", conflicts_with_all = ["target", "no_formal", "requests"])]
        covers: Option<PathBuf>,
    },

    /// Run a reproduction spec, or every spec in a folder, from a clean state.
    ///
    /// A file runs once. A folder runs all its *.yaml (not recursive), repeats once what did not
    /// pass, and writes suite.json and suite.md with the TLA+ action coverage.
    ///
    /// A flow file (.ts, experimental) makes each of its `scenario` and `regression` against the
    /// service, and writes flow-run.json.
    Run {
        /// A reproduction *.yaml, a file of tests (*.ts), a folder of them, or a flow file (*.ts).
        #[arg(value_name = "SPEC|DIR|FLOW")]
        target: PathBuf,
        /// Git commit/ref to test (Level 2).
        #[arg(long)]
        sha: Option<String>,
        /// Flow file or file of tests only: run the scenarios or tests with this name, as the report
        /// has it; `*` matches any run of characters (repeatable).
        #[arg(long = "name")]
        names: Vec<String>,
        /// Flow file only: how many clean runs to give a scenario with a `together`. With a database
        /// each one takes the requests in another order (at most N, 20 by default). Without it they
        /// go as they arrive (N times, 1 by default).
        #[arg(long, value_name = "N")]
        tries: Option<usize>,
        /// Flow file only: seconds that an `until` waits when it does not say `within` [default: 30].
        #[arg(long, value_name = "S")]
        until_s: Option<u64>,
        /// Output directory: evidence and replay of a file, suite.json and suite.md of a folder.
        #[arg(long)]
        out: Option<PathBuf>,
        /// Skip formal TLA+ conformance checking even if a spec declares `formal:`.
        #[arg(long)]
        no_formal: bool,
        /// Folder or file of tests only: specs to run at the same time (1..=slots) [default: 1].
        #[arg(long)]
        parallel: Option<u8>,
        /// Folder or file of tests only: time budget in minutes; no new spec starts after it.
        #[arg(long)]
        budget_min: Option<u64>,
        /// Folder or file of tests only: run the specs with any of these tags (repeatable).
        #[arg(long = "tag")]
        tags: Vec<String>,
        /// Folder or file of tests only: list the specs (ID, title, tags) without running them.
        #[arg(long)]
        list: bool,
    },

    /// Show that a spec fails on the commit with the bug and passes on the fix (2x each).
    Pair {
        /// A reproduction *.yaml, or a file of tests (*.ts).
        spec: PathBuf,
        /// File of tests only: the one test to use, by its id; `*` matches any run of characters.
        /// Not needed when the file has one test.
        #[arg(long)]
        name: Option<String>,
        /// Commit containing the bug.
        #[arg(long)]
        before: String,
        /// Commit containing the fix.
        #[arg(long)]
        after: String,
        /// Rule or finding source override (defaults to spec.source).
        #[arg(long)]
        source: Option<String>,
    },

    /// Show that a spec, or a folder of them, notices a planted bug: one patch or a folder of them.
    ///
    /// One spec and one patch give a verdict (mutant.json). A folder on either side gives the
    /// mutation scores (mutant_suite.json), and so does a file of tests. Both exit 1 when a mutant
    /// survives.
    Mutant {
        /// A reproduction *.yaml, a file of tests (*.ts), or a folder of them.
        #[arg(value_name = "SPEC|DIR")]
        spec: PathBuf,
        /// File of tests only: use the tests with this id; `*` matches any run of characters
        /// (repeatable).
        #[arg(long = "name")]
        names: Vec<String>,
        /// A git patch that breaks the behavior, or a folder of *.diff (not recursive).
        #[arg(long, value_name = "PATCH|DIR")]
        mutant: PathBuf,
        /// Git commit/ref to test (defaults to HEAD).
        #[arg(long)]
        sha: Option<String>,
        /// Output directory for the report and the evidence of each run.
        #[arg(long)]
        out: Option<PathBuf>,
        /// Folder or file of tests only: minimum formal (TLA+) mutation score, in percent (0.0..=100.0).
        #[arg(long, allow_hyphen_values = true)]
        min_formal_score: Option<f64>,
        /// Folder or file of tests only: minimum combined mutation score, in percent (0.0..=100.0).
        #[arg(long, allow_hyphen_values = true)]
        min_score: Option<f64>,
        /// Folder or file of tests only: time budget in minutes; no new mutant starts after it.
        #[arg(long)]
        budget_min: Option<u64>,
    },

    /// Compare what two targets answered to the same specs, and what each left in its database.
    ///
    /// Takes the --out of two `run`s, one for each target (an anabasis.yaml for each), and starts
    /// nothing. Exits 1 when something is different, also where no `expect` looks, and 2 when not
    /// all of it could be compared.
    Compare {
        /// The --out of `run` on one target.
        #[arg(value_name = "RUN_A")]
        a: PathBuf,
        /// The --out of `run` on the other.
        #[arg(value_name = "RUN_B")]
        b: PathBuf,
        /// A field that may be different, such as `created_at` or `meta.id` (repeatable).
        #[arg(long, value_name = "FIELD")]
        ignore: Vec<String>,
        /// Directory for compare.json and compare.md.
        #[arg(long)]
        out: Option<PathBuf>,
    },

    /// Write replay.html and replay.md again from an evidence directory.
    Replay {
        /// Path to an evidence directory containing replay.json.
        evidence_dir: PathBuf,
    },

    /// Stop services and fake providers, and tear down idle slots.
    Down {
        /// Tear down only a specific slot number.
        #[arg(long)]
        slot: Option<u8>,
    },

    /// Say what is missing in the environment (config, git, Docker, ports, services). Changes nothing.
    Doctor,

    /// Write specs from the model: a counterexample, the way to an action, or what suite.json did not cover.
    Synthesize {
        /// Path to the TLA+ specification (.tla). Required in counterexample and action modes.
        #[arg(long)]
        spec: Option<PathBuf>,
        /// Optional TLA+ configuration file (.cfg).
        #[arg(long)]
        cfg: Option<PathBuf>,
        /// Path to the action_map.yaml mapping TLA+ actions to YAML step templates.
        #[arg(long)]
        map: PathBuf,
        /// Output YAML file path (or output directory in suite-uncovered mode).
        #[arg(long)]
        out: Option<PathBuf>,
        /// Synthesis mode: counterexample, action, or suite-uncovered.
        #[arg(long, value_enum)]
        mode: Option<crate::synthesize::SynthesizeMode>,
        /// Target TLA+ action name for `--mode action`.
        #[arg(long)]
        target_action: Option<String>,
        /// Path to suite.json for `--mode suite-uncovered`.
        #[arg(long)]
        suite: Option<PathBuf>,
        /// Maximum distinct states explored during search.
        #[arg(long, default_value_t = crate::synthesize::DEFAULT_SYNTH_MAX_STATES)]
        max_states: usize,
        /// Maximum transition depth from Init during search.
        #[arg(long, default_value_t = crate::synthesize::DEFAULT_SYNTH_MAX_DEPTH)]
        max_depth: usize,
        /// Enable grouping consecutive HTTP actions into `http_concurrent` steps.
        #[arg(long)]
        concurrent: bool,
    },

    /// Walk the model against the running service, and shrink each difference to a small spec.
    Explore {
        /// Path to the TLA+ specification (.tla).
        #[arg(long)]
        spec: PathBuf,
        /// Optional TLA+ configuration file (.cfg).
        #[arg(long)]
        cfg: Option<PathBuf>,
        /// Path to the action_map.yaml mapping TLA+ actions to YAML step templates.
        #[arg(long)]
        map: PathBuf,
        /// Git commit/ref to test (Level 2).
        #[arg(long)]
        sha: Option<String>,
        /// Maximum exploration iterations to execute.
        #[arg(long, default_value_t = crate::explore::DEFAULT_EXPLORE_ITERATIONS)]
        iterations: usize,
        /// Maximum trace depth per iteration.
        #[arg(long, default_value_t = crate::explore::DEFAULT_EXPLORE_MAX_DEPTH)]
        max_depth: usize,
        /// Deterministic PRNG seed for reproducible exploration runs.
        #[arg(long, default_value_t = crate::explore::DEFAULT_EXPLORE_SEED)]
        seed: u64,
        /// Probability (0.0..=1.0) of injecting a concurrent `http_concurrent` burst per step.
        #[arg(
            long,
            default_value_t = crate::explore::DEFAULT_EXPLORE_CONCURRENCY,
            allow_hyphen_values = true
        )]
        concurrency: f64,
        /// Maximum distinct real bugs to discover before stopping.
        #[arg(long, default_value_t = crate::explore::DEFAULT_EXPLORE_MAX_BUGS)]
        max_bugs: usize,
        /// Maximum live shrinking attempts per discovered bug.
        #[arg(long, default_value_t = crate::explore::DEFAULT_EXPLORE_SHRINK_BUDGET)]
        shrink_budget: usize,
        /// Control the order of each concurrent burst in the database, trying N schedules per run
        /// (each one from a clean state). 0 leaves the order to chance.
        #[arg(long, value_name = "N", default_value_t = 0)]
        interleave: usize,
        /// Each walk turns on only a random half of the actions of the map (the same seed gives
        /// the same walks), to reach combinations that a mix of all of them rarely does.
        #[arg(long)]
        swarm: bool,
        /// An action that has to be seen done by the service. If it is not, the result is not
        /// green (exit 4). Repeatable. A name the model lacks, or that no run could see, is
        /// refused (exit 3).
        #[arg(long = "require", value_name = "ACTION")]
        require: Vec<String>,
        /// Time budget in minutes: no walk starts after it.
        #[arg(long, value_name = "M")]
        budget_min: Option<u64>,
        /// Walks that may go without an answer (the checker stopped at its limit, the environment
        /// failed) and the result still be green: a number (2) or a share of the walks (5%). With
        /// more of them, and no bug, the exit code is 2. A walk that took the service down is
        /// never accepted.
        #[arg(long, value_name = "N|P%", default_value = "0")]
        allow_unanswered: crate::explore::AllowUnanswered,
        /// Make the walks and print what they reach, without calling any service.
        #[arg(long)]
        dry_run: bool,
        /// Output directory for explore.json, explore.md, repro-<n>.yaml, and dual-track replays.
        #[arg(long)]
        out: Option<PathBuf>,
    },

    /// Summarize reports for a pull request, with the SHA-256 of each file.
    ///
    /// The hashes are not a signature. `--verify` says that the summary and the files it lists have
    /// not changed since it was built. It does not say who built it, or that the results are true:
    /// whoever edits a suite.json and builds it again gets VERIFIED.
    ///
    /// Frozen: it works as it is, with no further development planned.
    PrProof {
        /// Verify an existing pr-proof.json (or directory containing it) instead of building.
        #[arg(long)]
        verify: Option<PathBuf>,
        /// Path to suite.json evidence.
        #[arg(long)]
        suite: Option<PathBuf>,
        /// Optional baseline suite.json for per-model TLA+ coverage deltas.
        #[arg(long)]
        baseline_suite: Option<PathBuf>,
        /// Path to pair.json evidence (repeatable).
        #[arg(long = "pair")]
        pairs: Vec<PathBuf>,
        /// Path to mutant.json evidence (repeatable).
        #[arg(long = "mutant")]
        mutants: Vec<PathBuf>,
        /// Path to mutant_suite.json evidence (repeatable).
        #[arg(long = "mutant-suite")]
        mutant_suites: Vec<PathBuf>,
        /// Path to explore.json evidence.
        #[arg(long)]
        explore: Option<PathBuf>,
        /// Explicit commit SHA override.
        #[arg(long)]
        sha: Option<String>,
        /// Title of the summary.
        #[arg(long)]
        title: Option<String>,
        /// Fail if the TLA+ action coverage regresses relative to --baseline-suite.
        #[arg(long)]
        no_formal_regression: bool,
        /// Output directory for pr-proof.json and pr-proof.md.
        #[arg(long)]
        out: Option<PathBuf>,
    },

    /// Check a TLA+ model, a flow file (.ts, experimental), or a manifest with what each must find.
    /// Needs no service.
    Check {
        /// A `.tla` model that must hold, or a flow file in TypeScript (`.ts`, experimental) with
        /// its rules and mutants (omit with `--manifest`).
        spec: Option<PathBuf>,
        /// Configuration for SPEC (default: SPEC.cfg next to it).
        #[arg(long)]
        cfg: Option<PathBuf>,
        /// A `checks.yaml` listing models and what each is expected to find.
        #[arg(long)]
        manifest: Option<PathBuf>,
        /// Run only checks with this name, of a manifest or of a flow file; `*` matches any run of
        /// characters (repeatable).
        #[arg(long = "name")]
        names: Vec<String>,
        /// Run only checks with any of these tags (repeatable).
        #[arg(long = "tag")]
        tags: Vec<String>,
        /// Skip checks with any of these tags (repeatable).
        #[arg(long = "exclude-tag")]
        exclude_tags: Vec<String>,
        /// Run only checks whose spec sits in this folder, relative to the manifest (repeatable).
        #[arg(long = "dir")]
        dirs: Vec<String>,
        /// Run slice K of N of the selected checks (deterministic), e.g. `2/8`.
        #[arg(long)]
        shard: Option<String>,
        /// Checks to run at the same time.
        #[arg(long, default_value_t = 1)]
        jobs: usize,
        /// Workers in all, shared by the checks running at the same time (default: the
        /// cores of the machine). They change how long a check takes, not its result.
        #[arg(long)]
        workers: Option<usize>,
        /// Seconds one check may take (a manifest entry may ask for less).
        #[arg(long)]
        timeout_s: Option<u64>,
        /// Distinct states one check may reach (a manifest entry may ask for less).
        #[arg(long)]
        max_states: Option<u64>,
        /// Memory that the checks running at the same time may take in all, in MB (default: no limit for
        /// a .tla, 4096 for a flow file).
        #[arg(long)]
        max_memory_mb: Option<u64>,
        /// Time budget in minutes in all; no new check starts after this deadline.
        #[arg(long)]
        budget_min: Option<u64>,
        /// Report deadlocks as violations (off by default).
        #[arg(long)]
        deadlock: bool,
        /// Search again what an earlier `check` of a flow file already answered. The answers are
        /// kept in ~/.cache/anabasis/searches ($XDG_CACHE_HOME or $ANABASIS_CACHE_DIR move it),
        /// which can be deleted at any time. They are used for the same model, limits and
        /// program, and never in CI. The report says when one was.
        #[arg(long)]
        no_reuse: bool,
        /// Output directory for check.json and check.md.
        #[arg(long)]
        out: Option<PathBuf>,
    },

    /// Serve the daily commands to a coding agent over MCP (stdio).
    Mcp,
}

/// Commands in the order of the work, for `--help`.
const COMMAND_GROUPS: &[(&str, &[&str])] = &[
    ("Model", &["check", "explore", "synthesize"]),
    (
        "Reproductions",
        &["run", "compare", "pair", "mutant", "validate", "replay"],
    ),
    ("Environment", &["init", "doctor", "down", "mcp"]),
    (
        "Frozen (works as it is, no further development planned; so are the `chaos` and `clock` steps)",
        &["pr-proof"],
    ),
];

/// The `clap` command, with `--help` grouped by [`COMMAND_GROUPS`].
fn command() -> clap::Command {
    let cmd = Cli::command();
    let mut groups = String::new();
    for (title, names) in COMMAND_GROUPS {
        groups.push_str(&format!("{title}:\n"));
        for name in *names {
            let about = cmd
                .find_subcommand(name)
                .and_then(clap::Command::get_about)
                .map(ToString::to_string)
                .unwrap_or_default();
            groups.push_str(&format!("  {name:<11} {about}\n"));
        }
        groups.push('\n');
    }
    cmd.help_template(format!(
        "{{about-with-newline}}\n{{usage-heading}} {{usage}}\n\n{groups}Options:\n{{options}}\n"
    ))
}

/// Entrypoint invoked by `main`. Maps `clap` usage errors to exit code `3` so
/// they are never confused with `2` (Inconclusive).
pub fn run_from_env() -> u8 {
    let args: Vec<String> = std::env::args_os()
        .map(|arg| arg.to_string_lossy().into_owned())
        .collect();
    if let Some(message) = removed::command_message(&args) {
        eprintln!("anabasis: {message}");
        return EXIT_INVALID_INPUT;
    }
    let parsed = command()
        .try_get_matches()
        .and_then(|matches| Cli::from_arg_matches(&matches));
    let cli = match parsed {
        Ok(cli) => cli,
        Err(err) if err.use_stderr() => {
            let _ = err.print();
            return EXIT_INVALID_INPUT;
        }
        Err(err) => err.exit(),
    };

    match dispatch(cli) {
        Ok(code) => code,
        Err(err) => {
            eprintln!(
                "anabasis: {}",
                crate::redact::redact_text(&format!("{err:#}"))
            );
            EXIT_INVALID_INPUT
        }
    }
}

/// What `anabasis run` was asked to do (also the `anabasis_run` MCP tool).
pub(crate) struct RunRequest<'a> {
    pub target: &'a Path,
    pub sha: Option<&'a str>,
    pub out: Option<&'a Path>,
    pub no_formal: bool,
    pub parallel: Option<u8>,
    pub budget_min: Option<u64>,
    pub tags: &'a [String],
    pub list: bool,
    pub names: &'a [String],
    pub tries: Option<usize>,
    pub until_s: Option<u64>,
}

/// Answer of [`run_target`]: a file gives one run, a folder gives a suite.
pub(crate) enum RunReport {
    Spec(Box<RunResult>),
    Folder(Box<SuiteOutput>),
    Flow(Box<crate::flow_run::FlowRun>),
    List(SuiteListOutput),
}

/// Runs a spec file once, or every spec of a folder.
pub(crate) fn run_target(workbench: &Workbench, req: &RunRequest<'_>) -> Result<RunReport> {
    let is_tests = crate::suite::is_file_of_tests(req.target);
    let is_flow = !is_tests && req.target.is_file() && crate::flow::is_flow(req.target);
    if !is_flow && (req.tries.is_some() || req.until_s.is_some()) {
        bail!(
            "'tries' and 'until-s' need a flow file (.ts), and '{}' is not one",
            req.target.display()
        );
    }
    if !is_flow && !is_tests && !req.names.is_empty() {
        bail!(
            "'name' needs a flow file or a file of tests (.ts), and '{}' is not one",
            req.target.display()
        );
    }
    if req.target.is_dir() || is_tests {
        if req.list {
            return crate::suite::list_suite_specs(workbench, req.target, req.tags, req.names)
                .map(RunReport::List);
        }
        let output = crate::suite::run_suite(
            workbench,
            req.target,
            crate::suite::SuiteOptions {
                sha: req.sha,
                parallel: req.parallel.unwrap_or(1),
                budget_min: req.budget_min,
                budget_override: None,
                out_dir: req.out,
                skip_formal: req.no_formal,
                tags: req.tags,
                names: req.names,
            },
        )?;
        return Ok(RunReport::Folder(Box::new(output)));
    }

    if req.parallel.is_some() || req.budget_min.is_some() || !req.tags.is_empty() || req.list {
        bail!(
            "'parallel', 'budget-min', 'tag' and 'list' need a folder of specs, and '{}' is not a folder",
            req.target.display()
        );
    }
    if is_flow {
        if req.no_formal {
            bail!("'no-formal' is for a spec with `formal:`, and a flow file has none");
        }
        let options = crate::flow_run::FlowRunOptions {
            sha: req.sha,
            out: req.out,
            names: req.names,
            tries: req.tries,
            until_s: req.until_s.unwrap_or(crate::flow_run::DEFAULT_UNTIL_S),
        };
        let output = crate::flow_run::run_flow(workbench, req.target, &options)?;
        return Ok(RunReport::Flow(Box::new(output)));
    }
    if let Some(sha_ref) = req.sha
        && workbench.repo.is_none()
    {
        bail!(
            "'anabasis run --sha {sha_ref}' requires Level 2 configuration with 'repo' (or --repo)"
        );
    }
    let spec = ReproductionSpec::load_for(req.target, &workbench.config)?;
    let result = workbench.run_once(
        &spec,
        RunOnceOptions {
            sha: req.sha,
            out_dir: req.out,
            spec_dir: Some(spec_parent_dir(req.target)),
            skip_formal: req.no_formal,
            reuse_between_schedules: true,
            ..RunOnceOptions::default()
        },
    )?;
    Ok(RunReport::Spec(Box::new(result)))
}

/// Dispatches a parsed CLI command.
pub fn dispatch(cli: Cli) -> Result<u8> {
    if let Some(0) = cli.slots {
        bail!("--slots must be at least 1");
    }
    match cli.command {
        Command::Init {
            dir,
            agents,
            mcp,
            level,
            force,
        } => {
            let summary = crate::init::init_project(&crate::init::InitOptions {
                dir,
                agents,
                mcp,
                level,
                force,
            })?;
            let rendered = serde_json::to_string_pretty(&summary)
                .context("failed to serialize init summary JSON")?;
            println!("{rendered}");
            Ok(EXIT_OK)
        }
        Command::Validate {
            target,
            no_formal,
            requests,
            covers,
        } => {
            if let Some(path) = covers {
                let report = crate::flow::covers::report(&path)?;
                println!("{}", serde_json::to_string_pretty(&report)?);
                return Ok(EXIT_OK);
            }
            let config_path = cli
                .config
                .clone()
                .unwrap_or_else(|| PathBuf::from("anabasis.yaml"));
            let workbench = load_workbench(cli.config, cli.workdir, cli.repo, cli.slots)?;
            let target = target.as_deref();
            let summary = validate_with(&workbench, &config_path, target, no_formal, requests)?;
            let rendered = serde_json::to_string_pretty(&summary)
                .context("failed to serialize validate summary JSON")?;
            println!("{rendered}");
            Ok(EXIT_OK)
        }
        Command::Run {
            target,
            sha,
            out,
            no_formal,
            parallel,
            budget_min,
            tags,
            list,
            names,
            tries,
            until_s,
        } => {
            let workbench = load_workbench(cli.config, cli.workdir, cli.repo, cli.slots)?;
            let report = run_target(
                &workbench,
                &RunRequest {
                    target: &target,
                    sha: sha.as_deref(),
                    out: out.as_deref(),
                    no_formal,
                    parallel,
                    budget_min,
                    tags: &tags,
                    list,
                    names: &names,
                    tries,
                    until_s,
                },
            )?;
            match report {
                RunReport::Spec(result) => {
                    let rendered = serde_json::to_string_pretty(&result)
                        .context("failed to serialize run result JSON")?;
                    println!("{rendered}");
                    Ok(result.outcome.exit_code())
                }
                RunReport::Folder(output) => {
                    eprint!("{}", output.render_markdown());
                    println!("{}", crate::suite::serialize_redacted_json(&output)?);
                    Ok(output.exit_code())
                }
                RunReport::Flow(output) => {
                    let text = serde_json::to_string_pretty(&output)?;
                    println!("{}", crate::redact::redact_text(&text));
                    Ok(output.exit_code)
                }
                RunReport::List(listed) => {
                    eprint!("{}", listed.render_table());
                    let rendered = serde_json::to_string_pretty(&listed)
                        .context("failed to serialize spec list JSON")?;
                    println!("{rendered}");
                    Ok(EXIT_OK)
                }
            }
        }
        Command::Pair {
            spec: spec_path,
            name,
            before,
            after,
            source,
        } => {
            let workbench = load_workbench(cli.config, cli.workdir, cli.repo, cli.slots)?;
            if workbench.repo.is_none() {
                bail!("'anabasis pair' requires Level 2 configuration with 'repo' (or --repo)");
            }

            let spec = crate::suite::load_one(&spec_path, &workbench.config, name.as_deref())?;
            let spec_dir = spec_parent_dir(&spec_path);

            let output = crate::pair::run_pair(
                &workbench,
                &spec,
                &before,
                &after,
                source.as_deref(),
                Some(spec_dir),
            )?;
            let card = crate::pair::render_card(&spec, &output);
            eprint!("{card}");
            let rendered = serde_json::to_string_pretty(&output)
                .context("failed to serialize pair result JSON")?;
            println!("{rendered}");
            Ok(output.verdict.exit_code())
        }
        Command::Mutant {
            spec: spec_path,
            names,
            mutant: mutant_path,
            sha,
            out,
            min_formal_score,
            min_score,
            budget_min,
        } => {
            let workbench = load_workbench(cli.config, cli.workdir, cli.repo, cli.slots)?;
            let is_tests = crate::suite::is_file_of_tests(&spec_path);
            if !is_tests && !names.is_empty() {
                bail!(
                    "'name' needs a file of tests (.ts), and '{}' is not one",
                    spec_path.display()
                );
            }
            if spec_path.is_dir() || mutant_path.is_dir() || is_tests {
                let output = crate::mutant_suite::run_mutant_suite(
                    &workbench,
                    &spec_path,
                    &mutant_path,
                    crate::mutant_suite::MutantSuiteOptions {
                        sha: sha.as_deref(),
                        out_dir: out.as_deref(),
                        min_score,
                        min_formal_score,
                        budget_min,
                        budget_override: None,
                        names: &names,
                    },
                )?;
                eprint!("{}", output.render_markdown());
                println!("{}", crate::mutant_suite::serialize_redacted_json(&output)?);
                return Ok(output.exit_code());
            }

            if min_formal_score.is_some() || min_score.is_some() || budget_min.is_some() {
                bail!(
                    "--min-score, --min-formal-score and --budget-min need a folder of patches or of specs"
                );
            }
            let repo = workbench.repo.clone().ok_or_else(|| {
                anyhow::anyhow!(
                    "'anabasis mutant' requires Level 2 configuration with 'repo' (or --repo)"
                )
            })?;

            let spec = ReproductionSpec::load_for(&spec_path, &workbench.config)?;
            // Strict patch validation runs BEFORE touching any slot or worktree (exit 3 on refusal).
            let validated_patch = crate::mutant::read_and_validate_patch(
                &mutant_path,
                &repo,
                &workbench.config.mutant,
            )?;

            let output = crate::mutant::run_mutant(
                &workbench,
                &spec,
                sha.as_deref(),
                validated_patch,
                Some(spec_parent_dir(&spec_path)),
                out.as_deref(),
            )?;
            let card = crate::mutant::render_card(&spec, &output);
            eprint!("{card}");
            let rendered = serde_json::to_string_pretty(&output)
                .context("failed to serialize mutant result JSON")?;
            println!("{rendered}");
            Ok(output.verdict.exit_code())
        }
        Command::Compare { a, b, ignore, out } => {
            let output = crate::compare::compare(&a, &b, &ignore)?;
            if let Some(dir) = &out {
                output.write(dir)?;
            }
            eprint!("{}", output.render_markdown());
            println!("{}", output.json()?);
            Ok(output.exit_code())
        }
        Command::Replay { evidence_dir } => {
            let outputs = crate::replay::regenerate_replay(&evidence_dir)?;
            let summary = serde_json::json!({
                "evidence_dir": evidence_dir,
                "index": outputs.index_path,
                "html": outputs.html_path,
                "markdown": outputs.markdown_path,
            });
            println!(
                "{}",
                serde_json::to_string_pretty(&summary)
                    .context("failed to serialize replay output JSON")?
            );
            Ok(EXIT_OK)
        }
        Command::Down { slot } => {
            let workbench = load_workbench(cli.config, cli.workdir, cli.repo, cli.slots)?;

            let lines = workbench.down_slots(slot)?;
            if lines.is_empty() {
                println!("no active slots to tear down");
            } else {
                for line in lines {
                    println!("{line}");
                }
            }
            Ok(EXIT_OK)
        }
        Command::Doctor => {
            let config_path = cli
                .config
                .clone()
                .unwrap_or_else(|| PathBuf::from("anabasis.yaml"));
            let workbench = load_workbench(cli.config, cli.workdir, cli.repo, cli.slots)?;
            let report = run_doctor(&workbench, &config_path);
            let rendered = serde_json::to_string_pretty(&report)
                .context("failed to serialize doctor report JSON")?;
            println!("{}", crate::redact::redact_text(&rendered));
            Ok(if report.healthy { EXIT_OK } else { EXIT_FAIL })
        }
        Command::Synthesize {
            spec,
            cfg,
            map,
            out,
            mode,
            target_action,
            suite,
            max_states,
            max_depth,
            concurrent,
        } => {
            let resolved_mode = match mode {
                Some(m) => m,
                None if suite.is_some() => crate::synthesize::SynthesizeMode::SuiteUncovered,
                None if target_action.is_some() => crate::synthesize::SynthesizeMode::Action,
                None => crate::synthesize::SynthesizeMode::Counterexample,
            };

            let (formal_defaults, search_roots) = resolve_synthesize_context(cli.config, cli.repo)?;

            let report = crate::synthesize::synthesize(&crate::synthesize::SynthesizeOptions {
                spec: spec.as_deref(),
                cfg: cfg.as_deref(),
                map: &map,
                out: out.as_deref(),
                mode: resolved_mode,
                target_action: target_action.as_deref(),
                suite: suite.as_deref(),
                max_states,
                max_depth,
                concurrent,
                formal_defaults: &formal_defaults,
                search_roots: &search_roots,
            })?;
            let rendered = serde_json::to_string_pretty(&report)
                .context("failed to serialize synthesize report JSON")?;
            println!("{rendered}");
            Ok(report.exit_code())
        }
        Command::Explore {
            spec,
            cfg,
            map,
            sha,
            iterations,
            max_depth,
            seed,
            concurrency,
            max_bugs,
            shrink_budget,
            interleave,
            swarm,
            require,
            budget_min,
            allow_unanswered,
            dry_run,
            out,
        } => {
            let workbench = load_workbench(cli.config, cli.workdir, cli.repo, cli.slots)?;
            let opts = crate::explore::ExploreOptions {
                spec: &spec,
                cfg: cfg.as_deref(),
                map: &map,
                sha: sha.as_deref(),
                iterations,
                max_depth,
                seed,
                concurrency,
                max_bugs,
                shrink_budget,
                interleave,
                swarm,
                require: &require,
                budget_min,
                allow_unanswered,
                out_dir: out.as_deref(),
            };
            if dry_run {
                let plan = crate::explore::plan_explore(&workbench, opts)?;
                let rendered = serde_json::to_string_pretty(&plan)
                    .context("failed to serialize explore plan JSON")?;
                println!("{}", crate::redact::redact_text(&rendered));
                return Ok(EXIT_OK);
            }
            let report = crate::explore::run_explore(&workbench, opts)?;
            let md = report.render_markdown();
            eprint!("{md}");
            let rendered = crate::explore::serialize_redacted_json(&report)?;
            println!("{rendered}");
            Ok(report.exit_code())
        }
        Command::PrProof {
            verify,
            suite,
            baseline_suite,
            pairs,
            mutants,
            mutant_suites,
            explore,
            sha,
            title,
            no_formal_regression,
            out,
        } => {
            if let Some(verify_path) = verify {
                if suite.is_some()
                    || baseline_suite.is_some()
                    || !pairs.is_empty()
                    || !mutants.is_empty()
                    || !mutant_suites.is_empty()
                    || explore.is_some()
                    || sha.is_some()
                    || title.is_some()
                    || no_formal_regression
                    || out.is_some()
                {
                    bail!("--verify cannot be combined with pr-proof build options");
                }
                let verification = crate::pr_proof::verify_pr_proof(&verify_path)?;
                let rendered = serde_json::to_string_pretty(&verification)
                    .context("failed to serialize pr-proof verification JSON")?;
                println!("{rendered}");
                return Ok(verification.exit_code());
            }

            let bundle = crate::pr_proof::build_pr_proof(&crate::pr_proof::PrProofOptions {
                suite,
                baseline_suite,
                pairs,
                mutants,
                mutant_suites,
                explore,
                sha,
                title,
                out_dir: out.unwrap_or_else(|| PathBuf::from(".anabasis/pr-proof")),
                no_formal_regression,
            })?;
            let rendered = std::fs::read_to_string(&bundle.json_path).with_context(|| {
                format!(
                    "failed to read generated pr-proof JSON at '{}'",
                    bundle.json_path.display()
                )
            })?;
            print!("{rendered}");
            Ok(bundle.exit_code())
        }
        Command::Check {
            spec,
            cfg,
            manifest,
            names,
            tags,
            exclude_tags,
            dirs,
            shard,
            jobs,
            workers,
            timeout_s,
            max_states,
            max_memory_mb,
            budget_min,
            deadlock,
            no_reuse,
            out,
        } => {
            let options = crate::tla_check::CheckOptions {
                selection: crate::tla_check::Selection {
                    names,
                    tags,
                    exclude_tags,
                    dirs,
                    shard: shard
                        .as_deref()
                        .map(crate::tla_check::Shard::parse)
                        .transpose()?,
                },
                jobs,
                workers,
                timeout_s,
                max_states,
                max_memory_mb,
                deadlock,
                budget_min,
                progress: true,
                reuse: crate::tla_check::Reuse::of_user()
                    .filter(|_| !no_reuse)
                    .map(std::sync::Arc::new),
                budget_override: None,
            };
            if let (Some(tests), None) = (&spec, &manifest)
                && crate::flow::api_test::is_api_test(tests)
            {
                let o = &options;
                let s = &o.selection;
                let lists = [&s.names, &s.tags, &s.exclude_tags, &s.dirs];
                let numbers = [o.timeout_s, o.max_states, o.max_memory_mb, o.budget_min];
                if cfg.is_some()
                    || out.is_some()
                    || s.shard.is_some()
                    || o.workers.is_some()
                    || o.jobs != 1
                    || o.deadlock
                    || no_reuse
                    || lists.iter().any(|l| !l.is_empty())
                    || numbers.iter().any(Option::is_some)
                {
                    bail!(
                        "'{}' is a file of tests, which `check` only reads: there is no model to \
                         search, so it takes no option",
                        tests.display()
                    );
                }
                let config = (cli.config.clone()).unwrap_or_else(|| "anabasis.yaml".into());
                let workbench = load_workbench(cli.config, cli.workdir, cli.repo, cli.slots)?;
                let summary = validate_target(&workbench, &config, Some(tests), true)?;
                println!("{}", serde_json::to_string_pretty(&summary)?);
                return Ok(EXIT_OK);
            }
            let mut output = match (&spec, &manifest) {
                (Some(spec), None) => crate::tla_check::run_single(spec, cfg.as_deref(), &options)?,
                (None, Some(manifest)) => {
                    if cfg.is_some() {
                        bail!("--cfg belongs to a single SPEC, not to --manifest");
                    }
                    crate::tla_check::run_manifest(manifest, &options)?
                }
                _ => bail!(
                    "give either a SPEC (.tla, or a .ts flow file) or --manifest <checks.yaml>"
                ),
            };
            if let Some(dir) = &out {
                output.out_dir = Some(dir.clone());
                crate::tla_check::write_outputs(dir, &output)?;
            }
            eprint!("{}", output.render_markdown());
            let rendered = crate::tla_check::serialize_redacted_json(&output)?;
            println!("{rendered}");
            Ok(output.exit_code())
        }
        Command::Mcp => {
            crate::mcp::run_stdio()?;
            Ok(EXIT_OK)
        }
    }
}

pub(crate) fn resolve_synthesize_context(
    config: Option<PathBuf>,
    repo: Option<PathBuf>,
) -> Result<(crate::config::FormalDefaults, Vec<PathBuf>)> {
    if let Some(config_path) = config {
        let project_cfg = ProjectConfig::load(&config_path)?;
        let config_dir = absolutize_path(spec_parent_dir(&config_path))?;
        let mut roots = Vec::new();
        let repo_opt = match repo {
            Some(r) => Some(absolutize_path(&r)?),
            None => project_cfg
                .repo
                .as_deref()
                .map(|r| absolutize_path(&resolve_under(&config_dir, r)))
                .transpose()?,
        };
        if let Some(repo_dir) = repo_opt
            && repo_dir.is_dir()
        {
            roots.push(repo_dir);
        }
        roots.push(config_dir);
        Ok((project_cfg.formal, roots))
    } else {
        let mut roots = Vec::new();
        if let Some(repo_path) = repo {
            let abs_repo = absolutize_path(&repo_path)?;
            if abs_repo.is_dir() {
                roots.push(abs_repo);
            }
        }
        Ok((crate::config::FormalDefaults::default(), roots))
    }
}

pub(crate) fn load_workbench(
    config_opt: Option<PathBuf>,
    workdir: Option<PathBuf>,
    repo: Option<PathBuf>,
    slots: Option<u8>,
) -> Result<Workbench> {
    let config_path = config_opt.unwrap_or_else(|| PathBuf::from("anabasis.yaml"));
    let config = ProjectConfig::load(&config_path)?;
    let config_dir = absolutize_path(spec_parent_dir(&config_path))?;
    let workdir = workdir.map(|w| absolutize_path(&w)).transpose()?;
    let repo = repo.map(|r| absolutize_path(&r)).transpose()?;

    Workbench::from_config(config, config_dir, workdir, repo, slots)
}

/// Per-spec summary included in `anabasis validate` output.
#[derive(Debug, Clone, Serialize)]
pub struct ValidatedSpecSummary {
    pub id: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tags: Vec<String>,
    pub file: PathBuf,
    pub steps: usize,
    pub has_formal: bool,
    /// What its steps ask, with `validate --requests`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub requests: Option<Vec<PlannedRequest>>,
}

/// One request of a spec, to a service or to a provider.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct PlannedRequest {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub service: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
    pub method: HttpMethod,
    /// As the spec has it, with `{{name}}` for what is only known when it runs.
    pub path: String,
}

impl PlannedRequest {
    fn of(r: &HttpRequest) -> Self {
        PlannedRequest {
            service: r.service.clone(),
            provider: r.provider.clone(),
            method: r.method,
            path: crate::redact::text(&r.path, &[]),
        }
    }
}

/// The requests of a step, in the order that it has them.
fn requests_of(step: &Step) -> Vec<PlannedRequest> {
    match step {
        Step::Http(s) => vec![PlannedRequest::of(&s.as_request())],
        Step::HttpConcurrent(s) => s.requests.iter().map(PlannedRequest::of).collect(),
        Step::WaitUntil(w) => requests_of(&w.step),
        Step::Send(s) => s.requests().map(PlannedRequest::of).collect(),
        // Without a `_`, so that a new type of step has to say what it asks.
        Step::Sql(_)
        | Step::SqlWrite(_)
        | Step::Redis(_)
        | Step::RedisWrite(_)
        | Step::Compute(_)
        | Step::Log(_)
        | Step::Sleep(_)
        | Step::Exec(_)
        | Step::Dynamodb(_)
        | Step::Sqs(_)
        | Step::Chaos(_)
        | Step::Clock(_)
        | Step::Look(_)
        | Step::Provider(_) => Vec::new(),
    }
}

/// One diagnostic check emitted by `anabasis doctor`.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct DoctorCheck {
    pub name: String,
    pub status: &'static str,
    pub detail: String,
}

/// Structured JSON report emitted by `anabasis doctor`.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct DoctorReport {
    pub healthy: bool,
    pub config: PathBuf,
    pub level: u8,
    pub checks: Vec<DoctorCheck>,
}

/// Per-spec TLA+ model summary included in `anabasis validate` output.
#[derive(Debug, Clone, Serialize)]
pub struct ValidatedFormalSummary {
    pub spec_id: String,
    pub model: ModelSummary,
}

/// JSON summary emitted by `anabasis validate`.
#[derive(Debug, Clone, Serialize)]
pub struct ValidateSummary {
    pub valid: bool,
    pub config: PathBuf,
    pub level: u8,
    pub services: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub target: Option<PathBuf>,
    pub specs: Vec<ValidatedSpecSummary>,
    pub formal_checked: bool,
    pub formal_models: Vec<ValidatedFormalSummary>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub skipped_subdirs: Vec<PathBuf>,
}

/// Validates `anabasis.yaml`, optional spec file or suite directory, and (unless
/// `no_formal` is true) compiles every referenced TLA+ `.tla`/`.cfg` model without
/// starting any service or touching infrastructure.
pub fn validate_target(
    workbench: &Workbench,
    config_path: &Path,
    target: Option<&Path>,
    no_formal: bool,
) -> Result<ValidateSummary> {
    validate_with(workbench, config_path, target, no_formal, false)
}

/// [`validate_target`], and with `requests` also what each spec asks.
fn validate_with(
    workbench: &Workbench,
    config_path: &Path,
    target: Option<&Path>,
    no_formal: bool,
    requests: bool,
) -> Result<ValidateSummary> {
    let (loaded_specs, skipped_subdirs) = match target.map(|t| load_validate_target(workbench, t)) {
        None => (Vec::new(), Vec::new()),
        Some(Ok(loaded)) => loaded,
        Some(Err(refused)) => {
            // What the models say of the same specs is told with it.
            let mut specs = Vec::new();
            for file in target.map(yaml_files).unwrap_or_default() {
                specs.extend(ReproductionSpec::read(&file).ok().map(|spec| (file, spec)));
            }
            let problems = match no_formal {
                true => Vec::new(),
                false => check_models(workbench, &specs).1,
            };
            if problems.is_empty() {
                return Err(refused);
            }
            bail!(
                "{refused:#}\nformal model validation failed:\n- {}",
                problems.join("\n- ")
            );
        }
    };

    let (formal_models, mut formal_errors) = match no_formal {
        true => (Vec::new(), Vec::new()),
        false => check_models(workbench, &loaded_specs),
    };
    if !no_formal {
        let roots = workbench.search_roots();
        formal_errors.extend(formal::priority_model_problems(
            &workbench.config.formal,
            &roots,
        ));
    }

    if !formal_errors.is_empty() {
        bail!(
            "formal model validation failed:\n- {}",
            formal_errors.join("\n- ")
        );
    }

    let specs = loaded_specs
        .into_iter()
        .map(|(file, spec)| ValidatedSpecSummary {
            requests: requests.then(|| spec.steps.iter().flat_map(requests_of).collect()),
            id: spec.id,
            tags: spec.tags,
            file,
            steps: spec.steps.len(),
            has_formal: spec.formal.is_some(),
        })
        .collect();

    Ok(ValidateSummary {
        valid: true,
        config: config_path.to_path_buf(),
        level: if workbench.config.is_level2() { 2 } else { 1 },
        services: workbench.config.services.keys().cloned().collect(),
        target: target.map(Path::to_path_buf),
        specs,
        formal_checked: !no_formal,
        formal_models,
        skipped_subdirs,
    })
}

type LoadedSpecs = Vec<(PathBuf, ReproductionSpec)>;

/// The specs in `target`, a file or a folder, and the folders in it that were left out.
fn load_validate_target(
    workbench: &Workbench,
    target: &Path,
) -> Result<(LoadedSpecs, Vec<PathBuf>)> {
    let meta = std::fs::metadata(target)
        .with_context(|| format!("validate target '{}' is not accessible", target.display()))?;
    if meta.is_dir() || crate::flow::api_test::is_api_test(target) {
        let (specs, skipped) =
            crate::suite::discover_and_validate_specs(target, &workbench.config)?;
        let specs = specs.into_iter().map(|item| (item.file, item.spec));
        return Ok((specs.collect(), skipped));
    }
    if !meta.is_file() {
        bail!(
            "validate target '{}' is neither a regular file nor a directory",
            target.display()
        );
    }
    crate::flow::not_here(target)?;
    if target.extension().and_then(|e| e.to_str()) != Some("yaml") {
        bail!(
            "validate target '{}' must be a .yaml spec file or a directory",
            target.display()
        );
    }
    let spec = ReproductionSpec::load_for(target, &workbench.config)?;
    Ok((vec![(target.to_path_buf(), spec)], Vec::new()))
}

/// `target`, or the `.yaml` files of it when it is a folder.
fn yaml_files(target: &Path) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(target) else {
        return vec![target.to_path_buf()];
    };
    let mut files: Vec<PathBuf> = entries.flatten().map(|e| e.path()).collect();
    files.retain(|f| f.is_file() && f.extension().is_some_and(|e| e == "yaml"));
    files.sort();
    files
}

/// Compiles the model of each spec, and checks what the observations say against it.
fn check_models(
    workbench: &Workbench,
    specs: &[(PathBuf, ReproductionSpec)],
) -> (Vec<ValidatedFormalSummary>, Vec<String>) {
    let (mut models, mut errors) = (Vec::new(), Vec::new());
    for (file, spec) in specs {
        let mut roots = workbench.search_roots();
        push_unique(&mut roots, spec_parent_dir(file));
        match formal::validate_spec_model(spec, &workbench.config.formal, &roots) {
            None => {}
            Some(Ok(model)) => models.push(ValidatedFormalSummary {
                spec_id: spec.id.clone(),
                model,
            }),
            Some(Err(err)) => errors.push(format!("{} ({}): {err}", spec.id, file.display())),
        }
    }
    (models, errors)
}

fn port_check(name: String, what: &str, port: u16) -> DoctorCheck {
    let (status, state) = match provider::is_port_busy(port) {
        true => ("fail", "already in use"),
        false => ("ok", "free"),
    };
    DoctorCheck {
        name,
        status,
        detail: format!("{what} 127.0.0.1:{port} is {state}"),
    }
}

/// Runs read-only environment diagnostics for `anabasis doctor`.
///
/// Checks config validity, git repository/HEAD (Level 2), Docker daemon and configured
/// container images / compose files, loopback port availability or live service health
/// (Level 1), AWS endpoint reachability (when not container-managed), and referenced CLI
/// binaries. Never mutates state.
pub fn run_doctor(workbench: &Workbench, config_path: &Path) -> DoctorReport {
    let mut checks = Vec::new();
    let cfg = &workbench.config;
    let level = if cfg.is_level2() { 2 } else { 1 };

    checks.push(DoctorCheck {
        name: "config".to_string(),
        status: "ok",
        detail: format!(
            "valid v{} Level {level} config ({} services, {} containers)",
            cfg.version,
            cfg.services.len(),
            cfg.containers.len()
        ),
    });

    // 1. Git repository & HEAD check (Level 2).
    if let Some(repo) = &workbench.repo {
        if !repo.is_dir() {
            checks.push(DoctorCheck {
                name: "git_repo".to_string(),
                status: "fail",
                detail: format!("repo directory '{}' does not exist", repo.display()),
            });
        } else {
            match git(repo, &["rev-parse", "HEAD"]) {
                Ok(head) => checks.push(DoctorCheck {
                    name: "git_repo".to_string(),
                    status: "ok",
                    detail: format!("git repo ready at HEAD {}", &head[..head.len().min(12)]),
                }),
                Err(e) => checks.push(DoctorCheck {
                    name: "git_repo".to_string(),
                    status: "fail",
                    detail: format!("{e:#}"),
                }),
            }
        }
    }

    // 2. Docker daemon, container images, compose, and container ports.
    if !cfg.containers.is_empty() || cfg.compose.is_some() {
        let docker_ok = match containers::check_docker_daemon() {
            Ok(ver) => {
                checks.push(DoctorCheck {
                    name: "docker_daemon".to_string(),
                    status: "ok",
                    detail: format!("Docker daemon reachable (server {ver})"),
                });
                true
            }
            Err(e) => {
                checks.push(DoctorCheck {
                    name: "docker_daemon".to_string(),
                    status: "fail",
                    detail: format!("{e:#}"),
                });
                false
            }
        };

        for (name, c) in &cfg.containers {
            if docker_ok {
                match containers::check_docker_image_present(&c.image) {
                    Ok(true) => checks.push(DoctorCheck {
                        name: format!("container_image:{name}"),
                        status: "ok",
                        detail: format!("image '{}' present locally", c.image),
                    }),
                    Ok(false) if c.pull == PullPolicy::Never => checks.push(DoctorCheck {
                        name: format!("container_image:{name}"),
                        status: "fail",
                        detail: format!("image '{}' missing locally and pull=never", c.image),
                    }),
                    Ok(false) => checks.push(DoctorCheck {
                        name: format!("container_image:{name}"),
                        status: "warn",
                        detail: format!(
                            "image '{}' not present locally (pull={})",
                            c.image,
                            c.pull.as_docker_arg()
                        ),
                    }),
                    Err(e) => checks.push(DoctorCheck {
                        name: format!("container_image:{name}"),
                        status: "fail",
                        detail: format!("{e:#}"),
                    }),
                }
            }

            if let Some(port) = c.port {
                checks.push(port_check(
                    format!("container_port:{name}"),
                    "loopback port",
                    port,
                ));
            }
            for (pname, pmap) in &c.ports {
                checks.push(port_check(
                    format!("container_port:{name}.{pname}"),
                    "loopback port",
                    pmap.port,
                ));
            }
        }

        if let Some(compose) = &cfg.compose {
            // Where a run looks: in the worktree, made from the repository, and then here.
            let config_dir = &workbench.config_dir;
            let root = workbench.repo.as_ref().unwrap_or(config_dir);
            let file_path = containers::resolve_file(root, config_dir, &compose.file);
            let found = file_path.is_file();
            checks.push(DoctorCheck {
                name: "compose_file".to_string(),
                status: if found { "ok" } else { "fail" },
                detail: format!(
                    "compose file '{}' {}",
                    file_path.display(),
                    if found { "found" } else { "not found" }
                ),
            });
            if docker_ok {
                match containers::check_docker_compose() {
                    Ok(ver) => checks.push(DoctorCheck {
                        name: "docker_compose".to_string(),
                        status: "ok",
                        detail: format!("docker compose available ({ver})"),
                    }),
                    Err(e) => checks.push(DoctorCheck {
                        name: "docker_compose".to_string(),
                        status: "fail",
                        detail: format!("{e:#}"),
                    }),
                }
            }
        }
    }

    // 3. Services: live health/TCP for `url`, or port-free + binary check for `start`.
    let agent = ureq::AgentBuilder::new()
        .timeout(Duration::from_secs(3))
        .redirects(0)
        .build();
    for (name, svc) in &cfg.services {
        if let Some(start_cmd) = &svc.start {
            if let Some(port) = svc.port {
                checks.push(port_check(
                    format!("service_port:{name}"),
                    "managed service port",
                    port,
                ));
            }
            if let Some(bin) = extract_plain_command_binary(start_cmd) {
                let found = is_executable_in_path(&bin, &workbench.config_dir);
                checks.push(DoctorCheck {
                    name: format!("service_tool:{name}"),
                    status: if found { "ok" } else { "fail" },
                    detail: if found {
                        format!("command '{bin}' found")
                    } else {
                        format!("command '{bin}' not found in PATH")
                    },
                });
            }
        } else if let Some(url) = &svc.url {
            if url.contains("{{") {
                checks.push(DoctorCheck {
                    name: format!("service:{name}"),
                    status: "ok",
                    detail: format!("templated url '{url}' (resolved at runtime)"),
                });
            } else if let Some(hc) = &svc.healthcheck {
                let full_url = format!("{}{}", url.trim_end_matches('/'), hc.path);
                let result = match agent.get(&full_url).call() {
                    Ok(resp) => Ok(resp.status()),
                    Err(ureq::Error::Status(code, _)) => Ok(code),
                    Err(e) => Err(e.to_string()),
                };
                match result {
                    Ok(code) if code == hc.status => checks.push(DoctorCheck {
                        name: format!("service:{name}"),
                        status: "ok",
                        detail: format!("GET {full_url} returned {code}"),
                    }),
                    Ok(code) => checks.push(DoctorCheck {
                        name: format!("service:{name}"),
                        status: "fail",
                        detail: format!("GET {full_url} returned {code}, expected {}", hc.status),
                    }),
                    Err(e) => checks.push(DoctorCheck {
                        name: format!("service:{name}"),
                        status: "fail",
                        detail: format!("GET {full_url} failed: {e}"),
                    }),
                }
            } else {
                match check_http_url_tcp(url) {
                    Ok(addr) => checks.push(DoctorCheck {
                        name: format!("service:{name}"),
                        status: "ok",
                        detail: format!("service reachable at {addr}"),
                    }),
                    Err(e) => checks.push(DoctorCheck {
                        name: format!("service:{name}"),
                        status: "fail",
                        detail: format!("service '{url}' unreachable: {e}"),
                    }),
                }
            }
        } else if let Some(port) = svc.port {
            checks.push(DoctorCheck {
                name: format!("service:{name}"),
                status: "ok",
                detail: format!("Level 2 managed service (base port {port})"),
            });
        }
    }

    // 4. AWS endpoint reachability when configured without container templating.
    if let Some(aws) = &cfg.aws {
        if aws.endpoint.contains("{{") {
            checks.push(DoctorCheck {
                name: "aws_endpoint".to_string(),
                status: "ok",
                detail: format!("templated endpoint '{}' (managed at runtime)", aws.endpoint),
            });
        } else {
            match check_http_url_tcp(&aws.endpoint) {
                Ok(addr) => checks.push(DoctorCheck {
                    name: "aws_endpoint".to_string(),
                    status: "ok",
                    detail: format!("AWS endpoint reachable at {addr}"),
                }),
                Err(e) => checks.push(DoctorCheck {
                    name: "aws_endpoint".to_string(),
                    status: "fail",
                    detail: format!("AWS endpoint '{}' unreachable: {e}", aws.endpoint),
                }),
            }
        }
    }

    let healthy = checks.iter().all(|c| c.status != "fail");
    DoctorReport {
        healthy,
        config: config_path.to_path_buf(),
        level,
        checks,
    }
}

fn check_http_url_tcp(url: &str) -> Result<String> {
    let rest = url
        .strip_prefix("http://")
        .or_else(|| url.strip_prefix("https://"))
        .ok_or_else(|| anyhow::anyhow!("unsupported URL scheme in '{url}'"))?;
    let default_port: u16 = if url.starts_with("https://") { 443 } else { 80 };
    let authority = rest.split('/').next().unwrap_or("");
    let addr = if authority.contains(':') && !authority.ends_with(']') {
        authority.to_string()
    } else {
        format!("{authority}:{default_port}")
    };
    let sock_addrs: Vec<_> = std::net::ToSocketAddrs::to_socket_addrs(&addr)
        .with_context(|| format!("failed to resolve '{addr}'"))?
        .collect();
    for sa in &sock_addrs {
        if TcpStream::connect_timeout(sa, Duration::from_secs(2)).is_ok() {
            return Ok(addr);
        }
    }
    bail!("TCP connection refused or timed out on {addr}")
}

fn extract_plain_command_binary(command: &str) -> Option<String> {
    let first = command.split_whitespace().next()?;
    if first.is_empty()
        || first.contains('=')
        || first.contains("{{")
        || matches!(first, "sh" | "bash" | "exec" | "cd" | "env")
    {
        return None;
    }
    Some(first.to_string())
}

fn is_executable_in_path(bin: &str, base_dir: &Path) -> bool {
    let p = Path::new(bin);
    if p.components().count() > 1 {
        return p.is_file() || base_dir.join(p).is_file();
    }
    let Some(path_var) = std::env::var_os("PATH") else {
        return false;
    };
    for dir in std::env::split_paths(&path_var) {
        let candidate = dir.join(bin);
        if candidate.is_file() {
            return true;
        }
        #[cfg(windows)]
        {
            for ext in ["exe", "cmd", "bat"] {
                if dir.join(format!("{bin}.{ext}")).is_file() {
                    return true;
                }
            }
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::init::{AgentsTarget, InitOptions, InitSummary};

    fn init_project(dir: &Path, level: u8, force: bool) -> Result<InitSummary> {
        crate::init::init_project(&InitOptions {
            dir: dir.to_path_buf(),
            level,
            force,
            ..InitOptions::default()
        })
    }

    #[test]
    fn help_lists_every_command_once() {
        let mut grouped: Vec<&str> = COMMAND_GROUPS
            .iter()
            .flat_map(|(_, names)| names.iter().copied())
            .collect();
        grouped.sort_unstable();
        let root = Cli::command();
        let mut commands: Vec<&str> = root
            .get_subcommands()
            .map(clap::Command::get_name)
            .collect();
        commands.sort_unstable();
        assert_eq!(grouped, commands);

        let help = command().render_help().to_string();
        for name in commands {
            let about = root.find_subcommand(name).unwrap().get_about().unwrap();
            assert!(help.contains(&about.to_string()), "{name}: {help}");
        }
    }

    #[test]
    fn parses_all_subcommands() {
        let cli = Cli::try_parse_from(["anabasis", "validate", "specs/", "--no-formal"]).unwrap();
        assert!(matches!(
            cli.command,
            Command::Validate {
                target: Some(_),
                no_formal: true,
                requests: false,
                covers: None,
            }
        ));

        let cli = Cli::try_parse_from(["anabasis", "validate"]).unwrap();
        assert!(matches!(
            cli.command,
            Command::Validate {
                target: None,
                no_formal: false,
                requests: false,
                covers: None,
            }
        ));

        let cli =
            Cli::try_parse_from(["anabasis", "validate", "--covers", "anabasis/flows"]).unwrap();
        assert!(matches!(
            cli.command,
            Command::Validate {
                target: None,
                covers: Some(_),
                ..
            }
        ));
        // It takes no other argument.
        assert!(Cli::try_parse_from(["anabasis", "validate", "specs/", "--covers", "x"]).is_err());

        let cli = Cli::try_parse_from([
            "anabasis",
            "run",
            "spec.yaml",
            "--sha",
            "HEAD",
            "--no-formal",
        ])
        .unwrap();
        assert!(matches!(
            cli.command,
            Command::Run {
                no_formal: true,
                sha: Some(_),
                ..
            }
        ));

        let cli = Cli::try_parse_from([
            "anabasis",
            "--config",
            "anabasis.yaml",
            "pair",
            "spec.yaml",
            "--before",
            "abc123",
            "--after",
            "def456",
        ])
        .unwrap();
        assert!(matches!(cli.command, Command::Pair { .. }));
        assert_eq!(cli.config, Some(PathBuf::from("anabasis.yaml")));

        let cli = Cli::try_parse_from([
            "anabasis",
            "mutant",
            "spec.yaml",
            "--mutant",
            "m.diff",
            "--sha",
            "abc123",
        ])
        .unwrap();
        assert!(matches!(cli.command, Command::Mutant { .. }));

        let cli = Cli::try_parse_from([
            "anabasis",
            "run",
            "specs/",
            "--parallel",
            "4",
            "--budget-min",
            "30",
            "--tag",
            "auctions",
            "--tag",
            "smoke",
            "--list",
        ])
        .unwrap();
        assert!(matches!(
            cli.command,
            Command::Run {
                parallel: Some(4),
                budget_min: Some(30),
                list: true,
                ref tags,
                ..
            } if tags == &vec!["auctions".to_string(), "smoke".to_string()]
        ));

        let cli = Cli::try_parse_from(["anabasis", "replay", ".anabasis/evidence/x"]).unwrap();
        assert!(matches!(cli.command, Command::Replay { .. }));

        let cli = Cli::try_parse_from(["anabasis", "down", "--slot", "2"]).unwrap();
        assert!(matches!(cli.command, Command::Down { slot: Some(2) }));

        let cli = Cli::try_parse_from(["anabasis", "doctor"]).unwrap();
        assert!(matches!(cli.command, Command::Doctor));

        let cli = Cli::try_parse_from([
            "anabasis", "init", "--dir", "proj", "--agents", "both", "--mcp", "--level", "2",
            "--force",
        ])
        .unwrap();
        assert!(matches!(
            cli.command,
            Command::Init {
                agents: AgentsTarget::Both,
                mcp: true,
                level: 2,
                force: true,
                ..
            }
        ));

        let cli = Cli::try_parse_from([
            "anabasis",
            "pr-proof",
            "--suite",
            "suite.json",
            "--baseline-suite",
            "base.json",
            "--pair",
            "p1.json",
            "--mutant",
            "m1.json",
            "--mutant-suite",
            "ms1.json",
            "--explore",
            "exp.json",
            "--sha",
            "deadbeef",
            "--title",
            "PR #42",
            "--no-formal-regression",
            "--out",
            "bundle",
        ])
        .unwrap();
        assert!(matches!(
            cli.command,
            Command::PrProof {
                verify: None,
                suite: Some(_),
                baseline_suite: Some(_),
                no_formal_regression: true,
                ..
            }
        ));

        let cli =
            Cli::try_parse_from(["anabasis", "pr-proof", "--verify", "pr-proof.json"]).unwrap();
        assert!(matches!(
            cli.command,
            Command::PrProof {
                verify: Some(_),
                ..
            }
        ));

        let cli = Cli::try_parse_from(["anabasis", "mcp"]).unwrap();
        assert!(matches!(cli.command, Command::Mcp));
    }

    #[test]
    fn rejects_zero_slots_and_zero_parallel() {
        let cli = Cli::try_parse_from(["anabasis", "--slots", "0", "down"]).unwrap();
        assert!(dispatch(cli).is_err());

        let tmp = tempfile::tempdir().unwrap();
        let summary = init_project(tmp.path(), 1, false).unwrap();
        let config = summary.config_path.to_str().unwrap();
        let specs = tmp.path().join("specs");
        let specs = specs.to_str().unwrap();
        let args = [
            "anabasis",
            "--config",
            config,
            "run",
            specs,
            "--parallel",
            "0",
        ];
        let err = dispatch(Cli::try_parse_from(args).unwrap()).unwrap_err();
        assert!(err.to_string().contains("--parallel"), "{err:#}");
    }

    #[test]
    fn init_creates_valid_level1_and_level2_starters_and_refuses_overwrite() {
        for level in [1u8, 2u8] {
            let tmp = tempfile::tempdir().unwrap();
            let summary = init_project(tmp.path(), level, false).unwrap();
            assert_eq!(summary.level, level);
            assert!(summary.config_path.is_file());
            assert!(summary.spec_path.is_file());

            // Second call without --force must fail and leave files untouched.
            let err = init_project(tmp.path(), level, false).unwrap_err();
            assert!(
                err.to_string().contains("--force"),
                "expected --force hint, got: {err:#}"
            );

            // Overwrite with --force succeeds.
            init_project(tmp.path(), level, true).unwrap();

            // Generated config + specs directory must validate cleanly.
            let wb = load_workbench(Some(summary.config_path.clone()), None, None, None).unwrap();
            let val = validate_target(
                &wb,
                &summary.config_path,
                Some(&tmp.path().join("specs")),
                false,
            )
            .unwrap();
            assert!(val.valid);
            assert_eq!(val.level, level);
            assert_eq!(val.specs.len(), 1);
            assert_eq!(val.specs[0].id, "health-check");
        }

        let tmp = tempfile::tempdir().unwrap();
        assert!(init_project(tmp.path(), 3, false).is_err());
    }

    #[test]
    fn validate_checks_single_spec_directory_and_formal_models() {
        let tmp = tempfile::tempdir().unwrap();
        let summary = init_project(tmp.path(), 1, false).unwrap();

        // Add a valid TLA+ model + spec referencing it.
        std::fs::write(
            tmp.path().join("Counter.tla"),
            r#"---- MODULE Counter ----
EXTENDS Integers
VARIABLES n
Init == n = 0
Inc == n' = n + 1
Next == Inc
Spec == Init /\ [][Next]_n
NonNeg == n >= 0
====
"#,
        )
        .unwrap();
        std::fs::write(
            tmp.path().join("Counter.cfg"),
            "SPECIFICATION Spec\nINVARIANT NonNeg\n",
        )
        .unwrap();

        let formal_spec_path = tmp.path().join("specs").join("counter.yaml");
        std::fs::write(
            &formal_spec_path,
            r#"id: counter-formal
title: Counter formal validation
source: unit-test
formal:
  spec: Counter.tla
steps:
  - type: http
    name: health
    service: api
    method: GET
    path: /health
    expect:
      status: 200
    observe:
      action: Inc
      state:
        n: { from: step.n }
"#,
        )
        .unwrap();

        let wb = load_workbench(Some(summary.config_path.clone()), None, None, None).unwrap();

        // Config-only validate
        let v_cfg = validate_target(&wb, &summary.config_path, None, false).unwrap();
        assert!(v_cfg.valid);
        assert!(v_cfg.specs.is_empty());

        // Single spec validate with formal compilation
        let v_one =
            validate_target(&wb, &summary.config_path, Some(&formal_spec_path), false).unwrap();
        assert_eq!(v_one.specs.len(), 1);
        assert_eq!(v_one.formal_models.len(), 1);
        assert_eq!(v_one.formal_models[0].model.root_name, "Counter");
        assert!(
            v_one.formal_models[0]
                .model
                .declared_actions
                .iter()
                .any(|a| a == "Inc")
        );

        // Directory validate checks both specs + formal model
        let v_dir = validate_target(
            &wb,
            &summary.config_path,
            Some(&tmp.path().join("specs")),
            false,
        )
        .unwrap();
        assert_eq!(v_dir.specs.len(), 2);
        assert_eq!(v_dir.formal_models.len(), 1);

        // Break the TLA+ model: validate fails when formal enabled, passes with --no-formal.
        std::fs::write(tmp.path().join("Counter.tla"), "NOT VALID TLA+").unwrap();
        assert!(
            validate_target(&wb, &summary.config_path, Some(&formal_spec_path), false).is_err()
        );
        let v_skip =
            validate_target(&wb, &summary.config_path, Some(&formal_spec_path), true).unwrap();
        assert!(!v_skip.formal_checked);
        assert!(v_skip.formal_models.is_empty());

        // Reject .yml file in directory just like suite.
        std::fs::write(tmp.path().join("specs").join("bad.yml"), "id: x\n").unwrap();
        assert!(
            validate_target(
                &wb,
                &summary.config_path,
                Some(&tmp.path().join("specs")),
                true
            )
            .is_err()
        );
    }
}
