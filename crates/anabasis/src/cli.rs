//! Command-line interface for Anabasis v2.
//!
//! Exit codes (consistent across all subcommands):
//! - `0`: pass / valid / kills / completed
//! - `1`: behavior failure / invalid pair / surviving mutant / flaky
//! - `2`: inconclusive / environment error
//! - `3`: invalid input / CLI error / config error / refused mutant

use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand};

use crate::config::ProjectConfig;
use crate::lifecycle::{RunOnceOptions, Workbench};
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
        Command::Suite {
            dir,
            sha,
            parallel,
            budget_min,
            out,
            no_formal,
        } => {
            if parallel == 0 {
                bail!("--parallel must be at least 1");
            }
            let workbench = load_workbench(cli.config, cli.workdir, cli.repo, cli.slots)?;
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
    }
}

fn load_workbench(
    config_opt: Option<PathBuf>,
    workdir: Option<PathBuf>,
    repo: Option<PathBuf>,
    slots: Option<u8>,
) -> Result<Workbench> {
    let config_path = config_opt.unwrap_or_else(|| PathBuf::from("anabasis.yaml"));
    let config = ProjectConfig::load(&config_path)?;
    let config_dir = config_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."))
        .to_path_buf();

    Workbench::from_config(config, config_dir, workdir, repo, slots)
}

fn spec_parent_dir(spec_path: &Path) -> &Path {
    spec_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_all_v2_subcommands() {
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
        ])
        .unwrap();
        assert!(matches!(
            cli.command,
            Command::Suite {
                parallel: 4,
                budget_min: Some(30),
                ..
            }
        ));

        let cli = Cli::try_parse_from(["anabasis", "replay", ".anabasis/evidence/x"]).unwrap();
        assert!(matches!(cli.command, Command::Replay { .. }));

        let cli = Cli::try_parse_from(["anabasis", "down", "--slot", "2"]).unwrap();
        assert!(matches!(cli.command, Command::Down { slot: Some(2) }));
    }

    #[test]
    fn rejects_zero_slots_and_zero_parallel() {
        let cli = Cli::try_parse_from(["anabasis", "--slots", "0", "down"]).unwrap();
        assert!(dispatch(cli).is_err());

        let cli = Cli::try_parse_from(["anabasis", "suite", "specs", "--parallel", "0"]).unwrap();
        assert!(dispatch(cli).is_err());
    }
}
