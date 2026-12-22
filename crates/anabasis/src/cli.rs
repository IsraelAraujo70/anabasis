//! Command-line interface for Anabasis v2.
//!
//! Exit codes (consistent across all subcommands):
//! - `0`: pass / valid / kills / completed
//! - `1`: behavior failure / invalid pair / surviving mutant / flaky
//! - `2`: inconclusive / environment error
//! - `3`: invalid input / CLI error / config error / refused mutant

use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand};
use serde::Serialize;

use crate::config::{ProjectConfig, PullPolicy};
use crate::containers;
use crate::formal::{self, ModelSummary};
use crate::lifecycle::{RunOnceOptions, Workbench, git};
use crate::provider;
use crate::spec::ReproductionSpec;

pub const EXIT_OK: u8 = 0;
pub const EXIT_FAIL: u8 = 1;
pub const EXIT_INCONCLUSIVE: u8 = 2;
pub const EXIT_INVALID_INPUT: u8 = 3;

/// Declarative black-box verification and TLA+ trace conformance harness.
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
    /// Create a starter anabasis.yaml and minimal example spec.
    Init {
        /// Target directory where anabasis.yaml and specs/health.yaml are created.
        #[arg(long, default_value = ".")]
        dir: PathBuf,
        /// Configuration level: 1 (plug-and-play) or 2 (full worktree/slot isolation).
        #[arg(long, default_value_t = 1)]
        level: u8,
        /// Overwrite existing starter files if present.
        #[arg(long)]
        force: bool,
    },

    /// Auto-detect repository stack and set up anabasis.yaml, specs, agent skills, and optional MCP config.
    Setup {
        /// Target repository directory (defaults to current directory).
        #[arg(long, default_value = ".")]
        dir: PathBuf,
        /// Where to install the Anabasis SKILL.md (auto, agents, claude, both, or none).
        #[arg(long, value_enum, default_value_t = crate::setup::AgentsTarget::Auto)]
        agents: crate::setup::AgentsTarget,
        /// Create or merge the native Anabasis MCP server entry into .mcp.json.
        #[arg(long)]
        mcp: bool,
        /// Configuration level: 1 (plug-and-play) or 2 (full worktree/slot isolation).
        #[arg(long, default_value_t = 1)]
        level: u8,
        /// Overwrite existing config, skills, starter spec, or conflicting .mcp.json entry.
        #[arg(long)]
        force: bool,
    },

    /// Validate anabasis.yaml, optional spec file or directory, and referenced TLA+ models.
    Validate {
        /// Optional path to a single *.yaml spec file or a suite directory.
        target: Option<PathBuf>,
        /// Skip compiling/validating referenced TLA+ models (.tla/.cfg).
        #[arg(long)]
        no_formal: bool,
    },

    /// Execute a reproduction spec once from clean state.
    Run {
        /// Path to the reproduction YAML file.
        spec: PathBuf,
        /// Git commit/ref to test (Level 2).
        #[arg(long)]
        sha: Option<String>,
        /// Output directory for evidence and replay files.
        #[arg(long)]
        out: Option<PathBuf>,
        /// Skip formal TLA+ conformance checking even if the spec declares `formal:`.
        #[arg(long)]
        no_formal: bool,
    },

    /// Validate a bug reproduction against a before/after commit pair (2x each side).
    Pair {
        /// Path to the reproduction YAML file.
        spec: PathBuf,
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

    /// Validate a reproduction against a clean commit and a mutant diff (2x each side).
    Mutant {
        /// Path to the reproduction YAML file.
        spec: PathBuf,
        /// Path to unified git diff patch breaking the verified behavior.
        #[arg(long)]
        mutant: PathBuf,
        /// Git commit/ref to test (defaults to HEAD).
        #[arg(long)]
        sha: Option<String>,
    },

    /// Evaluate a directory of mutant diffs (*.diff) against a spec (or spec directory),
    /// computing concrete, formal (TLA+), and combined mutation scores.
    MutantSuite {
        /// Path to a reproduction YAML file or a directory of *.yaml specs.
        spec: PathBuf,
        /// Directory containing *.diff mutant patches (non-recursive, sorted alphabetically).
        #[arg(long)]
        mutants: PathBuf,
        /// Git commit/ref to test (defaults to HEAD).
        #[arg(long)]
        sha: Option<String>,
        /// Output directory for mutant_suite.json, mutant_suite.md, and run evidence.
        #[arg(long)]
        out: Option<PathBuf>,
        /// Minimum required formal (TLA+) mutation score percentage (0.0..=100.0).
        #[arg(long, allow_hyphen_values = true)]
        min_formal_score: Option<f64>,
        /// Minimum required combined mutation score percentage (0.0..=100.0).
        #[arg(long, allow_hyphen_values = true)]
        min_score: Option<f64>,
        /// Time budget in minutes; no new mutant starts after this deadline.
        #[arg(long)]
        budget_min: Option<u64>,
    },

    /// Run all reproduction specs (*.yaml, non-recursive) in a directory.
    Suite {
        /// Directory containing *.yaml reproduction specs.
        dir: PathBuf,
        /// Git commit/ref to test (Level 2).
        #[arg(long)]
        sha: Option<String>,
        /// Number of specs to execute concurrently (1..=slots).
        #[arg(long, default_value_t = 1)]
        parallel: u8,
        /// Time budget in minutes; no new spec starts after this deadline.
        #[arg(long)]
        budget_min: Option<u64>,
        /// Directory for suite.json, suite.md, and failed replays.
        #[arg(long)]
        out: Option<PathBuf>,
        /// Skip formal TLA+ conformance checking across the suite.
        #[arg(long)]
        no_formal: bool,
        /// Filter specs to those matching any of the given tags (repeatable).
        #[arg(long = "tag")]
        tags: Vec<String>,
        /// List matching valid specs (ID, title, tags) without running anything.
        #[arg(long)]
        list: bool,
    },

    /// Regenerate replay.html and replay.md from an existing evidence directory.
    Replay {
        /// Path to an evidence directory containing replay.json.
        evidence_dir: PathBuf,
    },

    /// Stop running services/providers and tear down idle slot infrastructure.
    Down {
        /// Tear down only a specific slot number.
        #[arg(long)]
        slot: Option<u8>,
    },

    /// Diagnose environment health without mutating state (config, git, Docker, ports, services).
    Doctor,

    /// Synthesize runnable reproduction YAML specs from TLA+ counterexamples, witnesses, or suite.json gaps.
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

    /// Run model-guided concurrency fuzzing against a live API with automatic YAML shrinking.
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
        /// Control the order of each concurrent burst in Postgres, trying N schedules per run
        /// (each one in a clean environment). 0 leaves the order to chance.
        #[arg(long, value_name = "N", default_value_t = 0)]
        interleave: usize,
        /// Output directory for explore.json, explore.md, repro-<n>.yaml, and dual-track replays.
        #[arg(long)]
        out: Option<PathBuf>,
    },

    /// Compile or verify a tamper-evident Proof-Carrying PR Bundle (pr-proof.json + pr-proof.md).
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
        /// Optional PR or bundle title.
        #[arg(long)]
        title: Option<String>,
        /// Fail the bundle if formal TLA+ coverage regresses relative to --baseline-suite.
        #[arg(long)]
        no_formal_regression: bool,
        /// Output directory for pr-proof.json and pr-proof.md.
        #[arg(long)]
        out: Option<PathBuf>,
    },

    /// Model-check a TLA+ spec (or a manifest of specs) on the built-in checker and
    /// hold each result against what the manifest expects.
    Check {
        /// A `.tla` model that must hold (omit with `--manifest`).
        spec: Option<PathBuf>,
        /// Configuration for SPEC (default: SPEC.cfg next to it).
        #[arg(long)]
        cfg: Option<PathBuf>,
        /// A `checks.yaml` listing models and what each is expected to find.
        #[arg(long)]
        manifest: Option<PathBuf>,
        /// Run only checks with this name; `*` matches any run of characters (repeatable).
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
        /// Time budget in minutes in all; no new check starts after this deadline.
        #[arg(long)]
        budget_min: Option<u64>,
        /// Report deadlocks as violations (off by default).
        #[arg(long)]
        deadlock: bool,
        /// Output directory for check.json and check.md.
        #[arg(long)]
        out: Option<PathBuf>,
    },

    /// Start the native Model Context Protocol (MCP) JSON-RPC 2.0 server on stdio.
    Mcp,
}

/// Entrypoint invoked by `main`. Maps `clap` usage errors to exit code `3` so
/// they are never confused with `2` (Inconclusive).
pub fn run_from_env() -> u8 {
    let cli = match Cli::try_parse() {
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
            eprintln!("anabasis: {err:#}");
            EXIT_INVALID_INPUT
        }
    }
}

/// Dispatches a parsed CLI command.
pub fn dispatch(cli: Cli) -> Result<u8> {
    if let Some(0) = cli.slots {
        bail!("--slots must be at least 1");
    }
    match cli.command {
        Command::Init { dir, level, force } => {
            let summary = init_project(&dir, level, force)?;
            let rendered = serde_json::to_string_pretty(&summary)
                .context("failed to serialize init summary JSON")?;
            println!("{rendered}");
            Ok(EXIT_OK)
        }
        Command::Setup {
            dir,
            agents,
            mcp,
            level,
            force,
        } => {
            let summary = crate::setup::setup_project(&crate::setup::SetupOptions {
                dir,
                agents,
                mcp,
                level,
                force,
            })?;
            let rendered = serde_json::to_string_pretty(&summary)
                .context("failed to serialize setup summary JSON")?;
            println!("{rendered}");
            Ok(EXIT_OK)
        }
        Command::Validate { target, no_formal } => {
            let config_path = cli
                .config
                .clone()
                .unwrap_or_else(|| PathBuf::from("anabasis.yaml"));
            let workbench = load_workbench(cli.config, cli.workdir, cli.repo, cli.slots)?;
            let summary = validate_target(&workbench, &config_path, target.as_deref(), no_formal)?;
            let rendered = serde_json::to_string_pretty(&summary)
                .context("failed to serialize validate summary JSON")?;
            println!("{rendered}");
            Ok(EXIT_OK)
        }
        Command::Run {
            spec: spec_path,
            sha,
            out,
            no_formal,
        } => {
            let workbench = load_workbench(cli.config, cli.workdir, cli.repo, cli.slots)?;

            if let Some(sha_ref) = &sha
                && workbench.repo.is_none()
            {
                bail!(
                    "'anabasis run --sha {sha_ref}' requires Level 2 configuration with 'repo' (or --repo)"
                );
            }

            let spec = ReproductionSpec::load(&spec_path)?;
            spec.validate_against_config(&workbench.config)?;
            let spec_dir = spec_parent_dir(&spec_path);

            let result = workbench.run_once(
                &spec,
                RunOnceOptions {
                    sha: sha.as_deref(),
                    out_dir: out.as_deref(),
                    spec_dir: Some(spec_dir),
                    skip_formal: no_formal,
                    ..RunOnceOptions::default()
                },
            )?;
            let rendered = serde_json::to_string_pretty(&result)
                .context("failed to serialize run result JSON")?;
            println!("{rendered}");
            Ok(result.outcome.exit_code())
        }
        Command::Pair {
            spec: spec_path,
            before,
            after,
            source,
        } => {
            let workbench = load_workbench(cli.config, cli.workdir, cli.repo, cli.slots)?;
            if workbench.repo.is_none() {
                bail!("'anabasis pair' requires Level 2 configuration with 'repo' (or --repo)");
            }

            let spec = ReproductionSpec::load(&spec_path)?;
            spec.validate_against_config(&workbench.config)?;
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
            mutant: patch_path,
            sha,
        } => {
            let workbench = load_workbench(cli.config, cli.workdir, cli.repo, cli.slots)?;
            let repo = workbench.repo.clone().ok_or_else(|| {
                anyhow::anyhow!(
                    "'anabasis mutant' requires Level 2 configuration with 'repo' (or --repo)"
                )
            })?;

            let spec = ReproductionSpec::load(&spec_path)?;
            spec.validate_against_config(&workbench.config)?;
            // Strict patch validation runs BEFORE touching any slot or worktree (exit 3 on refusal).
            let validated_patch = crate::mutant::read_and_validate_patch(
                &patch_path,
                &repo,
                &workbench.config.mutant,
            )?;
            let spec_dir = spec_parent_dir(&spec_path);

            let output = crate::mutant::run_mutant(
                &workbench,
                &spec,
                sha.as_deref(),
                validated_patch,
                Some(spec_dir),
            )?;
            let card = crate::mutant::render_card(&spec, &output);
            eprint!("{card}");
            let rendered = serde_json::to_string_pretty(&output)
                .context("failed to serialize mutant result JSON")?;
            println!("{rendered}");
            Ok(output.verdict.exit_code())
        }
        Command::MutantSuite {
            spec: spec_path,
            mutants: mutants_dir,
            sha,
            out,
            min_formal_score,
            min_score,
            budget_min,
        } => {
            let workbench = load_workbench(cli.config, cli.workdir, cli.repo, cli.slots)?;
            let output = crate::mutant_suite::run_mutant_suite(
                &workbench,
                &spec_path,
                &mutants_dir,
                crate::mutant_suite::MutantSuiteOptions {
                    sha: sha.as_deref(),
                    out_dir: out.as_deref(),
                    min_score,
                    min_formal_score,
                    budget_min,
                    budget_override: None,
                },
            )?;
            let md = output.render_markdown();
            eprint!("{md}");
            let rendered = crate::mutant_suite::serialize_redacted_json(&output)?;
            println!("{rendered}");
            Ok(output.exit_code())
        }
        Command::Suite {
            dir,
            sha,
            parallel,
            budget_min,
            out,
            no_formal,
            tags,
            list,
        } => {
            if parallel == 0 {
                bail!("--parallel must be at least 1");
            }
            let workbench = load_workbench(cli.config, cli.workdir, cli.repo, cli.slots)?;
            if list {
                let listed = crate::suite::list_suite_specs(&workbench, &dir, &tags)?;
                eprint!("{}", listed.render_table());
                let rendered = serde_json::to_string_pretty(&listed)
                    .context("failed to serialize suite list JSON")?;
                println!("{rendered}");
                return Ok(EXIT_OK);
            }
            let output = crate::suite::run_suite(
                &workbench,
                &dir,
                crate::suite::SuiteOptions {
                    sha: sha.as_deref(),
                    parallel,
                    budget_min,
                    budget_override: None,
                    out_dir: out.as_deref(),
                    skip_formal: no_formal,
                    tags: &tags,
                },
            )?;
            let md = output.render_markdown();
            eprint!("{md}");
            let rendered = crate::suite::serialize_redacted_json(&output)?;
            println!("{rendered}");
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
            println!("{rendered}");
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
            Ok(EXIT_OK)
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
            out,
        } => {
            let workbench = load_workbench(cli.config, cli.workdir, cli.repo, cli.slots)?;
            let report = crate::explore::run_explore(
                &workbench,
                crate::explore::ExploreOptions {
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
                    out_dir: out.as_deref(),
                },
            )?;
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
            budget_min,
            deadlock,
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
                deadlock,
                budget_min,
                progress: true,
                budget_override: None,
            };
            let mut output = match (&spec, &manifest) {
                (Some(spec), None) => {
                    let selecting = !options.selection.names.is_empty()
                        || !options.selection.tags.is_empty()
                        || !options.selection.exclude_tags.is_empty()
                        || !options.selection.dirs.is_empty()
                        || options.selection.shard.is_some();
                    if selecting {
                        bail!("--name, --tag, --exclude-tag, --dir and --shard need --manifest");
                    }
                    crate::tla_check::run_single(spec, cfg.as_deref(), &options)?
                }
                (None, Some(manifest)) => {
                    if cfg.is_some() {
                        bail!("--cfg belongs to a single SPEC, not to --manifest");
                    }
                    crate::tla_check::run_manifest(manifest, &options)?
                }
                _ => bail!("give either a .tla SPEC or --manifest <checks.yaml>"),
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
        let raw_config_dir = config_path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        let config_dir = crate::lifecycle::absolutize_path(raw_config_dir)?;
        let mut roots = Vec::new();
        let repo_opt = match repo {
            Some(r) => Some(crate::lifecycle::absolutize_path(&r)?),
            None => project_cfg
                .repo
                .as_deref()
                .map(|r| {
                    let p = Path::new(r);
                    let joined = if p.is_absolute() {
                        p.to_path_buf()
                    } else {
                        config_dir.join(p)
                    };
                    crate::lifecycle::absolutize_path(&joined)
                })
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
            let abs_repo = crate::lifecycle::absolutize_path(&repo_path)?;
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
    let raw_config_dir = config_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let config_dir = crate::lifecycle::absolutize_path(raw_config_dir)?;
    let workdir = workdir
        .map(|w| crate::lifecycle::absolutize_path(&w))
        .transpose()?;
    let repo = repo
        .map(|r| crate::lifecycle::absolutize_path(&r))
        .transpose()?;

    Workbench::from_config(config, config_dir, workdir, repo, slots)
}

pub(crate) fn spec_parent_dir(spec_path: &Path) -> &Path {
    spec_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."))
}

/// JSON summary emitted by `anabasis init`.
#[derive(Debug, Clone, Serialize)]
pub struct InitSummary {
    pub dir: PathBuf,
    pub level: u8,
    pub config: PathBuf,
    pub example_spec: PathBuf,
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

const STARTER_CONFIG_LEVEL1: &str = r#"version: 2

services:
  api:
    url: http://127.0.0.1:3000
    healthcheck:
      path: /health
      status: 200
      timeout_s: 30

# Optional: let Anabasis start and stop a local process instead of `url`:
#   api:
#     start: "python3 server.py"
#     port: 3000
#     healthcheck:
#       path: /health
#       status: 200
#       timeout_s: 30
#
# Optional: Postgres, Redis, reset command, personas, and TLA+ defaults:
# database:
#   kind: postgres
#   url: postgres://app:app@127.0.0.1:5432/app_test
#
# redis:
#   url: redis://127.0.0.1:6379
#
# reset: "psql $DATABASE_URL -c 'TRUNCATE items RESTART IDENTITY CASCADE'"
#
# formal:
#   library_paths: ["formal"]
#   default_hidden: 0
"#;

const STARTER_CONFIG_LEVEL2: &str = r#"version: 2

repo: .
workdir: .anabasis

services:
  api:
    port: 18080
    log_file: .anabasis/logs/api.log
    pid_file: .anabasis/api.pid
    healthcheck:
      path: /health
      status: 200
      timeout_s: 60

database:
  kind: postgres
  port: 55432
  database: app_verify
  template: app_verify_clean
  admin_url: "host=127.0.0.1 port={{database.port}} user=postgres password=postgres dbname=postgres connect_timeout=5"
  role:
    name: app_verify_repro
    password: verify-repro-password

redis:
  port: 56379
  flush_on_reset: true

env_guard:
  dead_proxy: http://127.0.0.1:9
  synthetic_prefixes: [qa-, verify-, test-]

slots:
  default: 2
  max: 4
  port_offset:
    base: 2000
    step: 100
  env:
    ANABASIS_WORKTREE: "{{worktree}}"
    API_PORT: "{{services.api.port}}"
    PG_PORT: "{{database.port}}"
    REDIS_PORT: "{{redis.port}}"

lifecycle:
  prepare: "echo 'TODO: install dependencies in {{worktree}}'"
  up: "echo 'TODO: start {{services}} using {{env_file}}'"
  down: "echo 'TODO: stop services for slot {{slot}}'"
  teardown: "echo 'TODO: remove slot {{slot}} containers and volumes'"

mutant:
  allow_paths: ["src/"]

formal:
  library_paths: ["formal"]
  default_hidden: 0
  default_stutter: true
  default_limit: 100000
"#;

const STARTER_HEALTH_SPEC: &str = r#"id: health-check
title: Service responds 200 on GET /health
source: starter
requires:
  services: [api]
steps:
  - type: http
    name: check-health
    service: api
    method: GET
    path: /health
    expect:
      status: 200
"#;

/// Creates starter `anabasis.yaml` (Level 1 or 2) and `specs/health.yaml`.
/// Refuses to overwrite existing files unless `force` is `true`.
pub fn init_project(dir: &Path, level: u8, force: bool) -> Result<InitSummary> {
    let config_yaml = match level {
        1 => STARTER_CONFIG_LEVEL1,
        2 => STARTER_CONFIG_LEVEL2,
        other => bail!("--level must be 1 or 2, got {other}"),
    };

    let config_path = dir.join("anabasis.yaml");
    let specs_dir = dir.join("specs");
    let example_spec = specs_dir.join("health.yaml");

    if !force {
        let mut existing = Vec::new();
        if std::fs::symlink_metadata(&config_path).is_ok() {
            existing.push(config_path.display().to_string());
        }
        if std::fs::symlink_metadata(&example_spec).is_ok() {
            existing.push(example_spec.display().to_string());
        }
        if !existing.is_empty() {
            bail!(
                "refusing to overwrite existing file(s): {} (pass --force to overwrite)",
                existing.join(", ")
            );
        }
    }

    std::fs::create_dir_all(&specs_dir)
        .with_context(|| format!("failed to create directory {}", specs_dir.display()))?;
    std::fs::write(&config_path, config_yaml)
        .with_context(|| format!("failed to write {}", config_path.display()))?;
    std::fs::write(&example_spec, STARTER_HEALTH_SPEC)
        .with_context(|| format!("failed to write {}", example_spec.display()))?;

    Ok(InitSummary {
        dir: dir.to_path_buf(),
        level,
        config: config_path,
        example_spec,
    })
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
    let mut loaded_specs: Vec<(PathBuf, ReproductionSpec)> = Vec::new();
    let mut skipped_subdirs: Vec<PathBuf> = Vec::new();

    if let Some(target_path) = target {
        let meta = std::fs::metadata(target_path).with_context(|| {
            format!(
                "validate target '{}' is not accessible",
                target_path.display()
            )
        })?;
        if meta.is_dir() {
            let (suite_specs, skipped) =
                crate::suite::discover_and_validate_specs(target_path, &workbench.config)?;
            skipped_subdirs = skipped;
            for item in suite_specs {
                loaded_specs.push((item.file, item.spec));
            }
        } else if meta.is_file() {
            let ext = target_path.extension().and_then(|e| e.to_str());
            if ext != Some("yaml") {
                bail!(
                    "validate target '{}' must be a .yaml spec file or a directory",
                    target_path.display()
                );
            }
            let spec = ReproductionSpec::load(target_path)?;
            spec.validate_against_config(&workbench.config)?;
            loaded_specs.push((target_path.to_path_buf(), spec));
        } else {
            bail!(
                "validate target '{}' is neither a regular file nor a directory",
                target_path.display()
            );
        }
    }

    let mut formal_models = Vec::new();
    let mut formal_errors = Vec::new();
    if !no_formal {
        for (file, spec) in &loaded_specs {
            let Some(formal_spec) = &spec.formal else {
                continue;
            };
            let roots = build_validate_formal_search_roots(workbench, spec_parent_dir(file));
            match formal::validate_model(formal_spec, &workbench.config.formal, &roots) {
                Ok(model) => formal_models.push(ValidatedFormalSummary {
                    spec_id: spec.id.clone(),
                    model,
                }),
                Err(err) => {
                    formal_errors.push(format!("{} ({}): {err}", spec.id, file.display()));
                }
            }
        }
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

fn build_validate_formal_search_roots(workbench: &Workbench, spec_dir: &Path) -> Vec<PathBuf> {
    let mut roots = Vec::new();
    let mut push_unique = |p: PathBuf| {
        if !p.as_os_str().is_empty() && !roots.iter().any(|existing| existing == &p) {
            roots.push(p);
        }
    };
    if let Some(repo) = &workbench.repo
        && repo.is_dir()
    {
        push_unique(repo.clone());
    }
    push_unique(workbench.config_dir.clone());
    push_unique(spec_dir.to_path_buf());
    roots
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
                let busy = provider::is_port_busy(port);
                checks.push(DoctorCheck {
                    name: format!("container_port:{name}"),
                    status: if busy { "fail" } else { "ok" },
                    detail: if busy {
                        format!("loopback port 127.0.0.1:{port} is already in use")
                    } else {
                        format!("loopback port 127.0.0.1:{port} is free")
                    },
                });
            }
            for (pname, pmap) in &c.ports {
                let busy = provider::is_port_busy(pmap.port);
                checks.push(DoctorCheck {
                    name: format!("container_port:{name}.{pname}"),
                    status: if busy { "fail" } else { "ok" },
                    detail: if busy {
                        format!("loopback port 127.0.0.1:{} is already in use", pmap.port)
                    } else {
                        format!("loopback port 127.0.0.1:{} is free", pmap.port)
                    },
                });
            }
        }

        if let Some(compose) = &cfg.compose {
            let file_path = {
                let p = Path::new(&compose.file);
                if p.is_absolute() {
                    p.to_path_buf()
                } else {
                    workbench.config_dir.join(p)
                }
            };
            if file_path.is_file() {
                checks.push(DoctorCheck {
                    name: "compose_file".to_string(),
                    status: "ok",
                    detail: format!("compose file '{}' found", file_path.display()),
                });
            } else {
                checks.push(DoctorCheck {
                    name: "compose_file".to_string(),
                    status: "fail",
                    detail: format!("compose file '{}' not found", file_path.display()),
                });
            }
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
                let busy = provider::is_port_busy(port);
                checks.push(DoctorCheck {
                    name: format!("service_port:{name}"),
                    status: if busy { "fail" } else { "ok" },
                    detail: if busy {
                        format!("managed service port 127.0.0.1:{port} is already in use")
                    } else {
                        format!("managed service port 127.0.0.1:{port} is free")
                    },
                });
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

    #[test]
    fn parses_all_v2_subcommands() {
        let cli = Cli::try_parse_from([
            "anabasis", "init", "--dir", "proj", "--level", "2", "--force",
        ])
        .unwrap();
        assert!(matches!(
            cli.command,
            Command::Init {
                level: 2,
                force: true,
                ..
            }
        ));

        let cli = Cli::try_parse_from(["anabasis", "validate", "specs/", "--no-formal"]).unwrap();
        assert!(matches!(
            cli.command,
            Command::Validate {
                target: Some(_),
                no_formal: true,
            }
        ));

        let cli = Cli::try_parse_from(["anabasis", "validate"]).unwrap();
        assert!(matches!(
            cli.command,
            Command::Validate {
                target: None,
                no_formal: false,
            }
        ));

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
            "suite",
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
            Command::Suite {
                parallel: 4,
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
            "anabasis", "setup", "--dir", "proj", "--agents", "both", "--mcp", "--level", "2",
            "--force",
        ])
        .unwrap();
        assert!(matches!(
            cli.command,
            Command::Setup {
                agents: crate::setup::AgentsTarget::Both,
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

        let cli = Cli::try_parse_from(["anabasis", "suite", "specs", "--parallel", "0"]).unwrap();
        assert!(dispatch(cli).is_err());
    }

    #[test]
    fn init_creates_valid_level1_and_level2_starters_and_refuses_overwrite() {
        for level in [1u8, 2u8] {
            let tmp = tempfile::tempdir().unwrap();
            let summary = init_project(tmp.path(), level, false).unwrap();
            assert_eq!(summary.level, level);
            assert!(summary.config.is_file());
            assert!(summary.example_spec.is_file());

            // Second call without --force must fail and leave files untouched.
            let err = init_project(tmp.path(), level, false).unwrap_err();
            assert!(
                err.to_string().contains("--force"),
                "expected --force hint, got: {err:#}"
            );

            // Overwrite with --force succeeds.
            init_project(tmp.path(), level, true).unwrap();

            // Generated config + specs directory must validate cleanly.
            let wb = load_workbench(Some(summary.config.clone()), None, None, None).unwrap();
            let val = validate_target(&wb, &summary.config, Some(&tmp.path().join("specs")), false)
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
        n: 1
"#,
        )
        .unwrap();

        let wb = load_workbench(Some(summary.config.clone()), None, None, None).unwrap();

        // Config-only validate
        let v_cfg = validate_target(&wb, &summary.config, None, false).unwrap();
        assert!(v_cfg.valid);
        assert!(v_cfg.specs.is_empty());

        // Single spec validate with formal compilation
        let v_one = validate_target(&wb, &summary.config, Some(&formal_spec_path), false).unwrap();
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
        let v_dir =
            validate_target(&wb, &summary.config, Some(&tmp.path().join("specs")), false).unwrap();
        assert_eq!(v_dir.specs.len(), 2);
        assert_eq!(v_dir.formal_models.len(), 1);

        // Break the TLA+ model: validate fails when formal enabled, passes with --no-formal.
        std::fs::write(tmp.path().join("Counter.tla"), "NOT VALID TLA+").unwrap();
        assert!(validate_target(&wb, &summary.config, Some(&formal_spec_path), false).is_err());
        let v_skip = validate_target(&wb, &summary.config, Some(&formal_spec_path), true).unwrap();
        assert!(!v_skip.formal_checked);
        assert!(v_skip.formal_models.is_empty());

        // Reject .yml file in directory just like suite.
        std::fs::write(tmp.path().join("specs").join("bad.yml"), "id: x\n").unwrap();
        assert!(
            validate_target(&wb, &summary.config, Some(&tmp.path().join("specs")), true).is_err()
        );
    }
}
