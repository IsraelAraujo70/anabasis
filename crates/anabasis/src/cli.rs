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
use serde::Serialize;

use crate::config::ProjectConfig;
use crate::formal::{self, ModelSummary};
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
        Command::Init { dir, level, force } => {
            let summary = init_project(&dir, level, force)?;
            let rendered = serde_json::to_string_pretty(&summary)
                .context("failed to serialize init summary JSON")?;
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
    pub file: PathBuf,
    pub steps: usize,
    pub has_formal: bool,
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
#   default_hidden: 4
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
  default_hidden: 4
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
