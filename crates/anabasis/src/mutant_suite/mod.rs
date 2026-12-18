//! Formal mutation suite runner (`anabasis mutant-suite`): evaluates a directory
//! of unified git diff patches (`*.diff`) against a reproduction spec (or a
//! directory of specs), separating **concrete step assertion kills** from
//! **formal TLA+ conformance kills** (`formal:` in `strict` mode) to compute
//! objective mutation scores (`combined_score_pct`, `concrete_score_pct`,
//! `formal_score_pct`).
//!
//! Preserves all five safety lessons (U1–U5) from [`crate::mutant`]:
//! - Total pre-validation of every `*.diff` against [`crate::config::MutantPolicy`]
//!   and every spec before touching any lock, slot, or worktree (exit `3`).
//! - Strict U1 lock ordering: clean side runs on a reserved slot and releases it;
//!   then each mutant acquires `lock_mutant` BEFORE reserving the clean slot and
//!   registers [`crate::lifecycle::MutantSlotGuard`] before launching services.
//! - Lesson U2: validated bytes held in memory are piped via stdin to git.
//! - Lesson U4: mutant runs always pass `allow_template_create = false`.
//! - Clean worktree verification before/after runs when enabled in config.

mod discovery;
mod report;
mod score;
#[cfg(test)]
mod tests;

use std::collections::BTreeMap;
use std::path::Path;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};

use crate::formal::FormalStatus;
use crate::lifecycle::{
    SlotContext, Workbench, create_unique_dir, utc_timestamp, verify_clean_worktree,
};
use crate::mutant::{self, ValidatedPatch};
use crate::pair::{self, RUNS_PER_SIDE, RunSide, short_sha_display};
use crate::provider;
use crate::runner::Outcome;
use crate::suite::LoadedSpec;

pub use self::discovery::{discover_and_validate_mutants, validate_score_threshold};
pub use self::report::{
    MutantRunSummary, MutantSuiteItem, MutantSuiteOutput, serialize_redacted_json,
};
pub use self::score::{
    ChannelStatus, CleanStatus, MutantClassification, MutantSuiteScores, MutantSuiteVerdict,
    SingleRunSignal, aggregate_clean_statuses, aggregate_mutant_classifications,
    classify_clean_outcomes, classify_mutant_runs, evaluate_verdict, inspect_run_signal,
};

use self::discovery::load_target_specs;

/// Options controlling `anabasis mutant-suite`.
#[derive(Debug, Clone, Default)]
pub struct MutantSuiteOptions<'a> {
    pub sha: Option<&'a str>,
    pub out_dir: Option<&'a Path>,
    pub min_score: Option<f64>,
    pub min_formal_score: Option<f64>,
    pub budget_min: Option<u64>,
    /// Test hook: exact budget duration overriding `budget_min`.
    pub budget_override: Option<Duration>,
}

// -----------------------------------------------------------------------------
// Main orchestration (`run_mutant_suite`)
// -----------------------------------------------------------------------------

/// Executes `anabasis mutant-suite`:
/// 1. Validates Level 2 repo, thresholds, spec(s), and EVERY `*.diff` patch strictly
///    before touching any slot, lock, or worktree (exit `3` on any refusal).
/// 2. Runs the clean baseline (2× per spec). If clean fails/flakes/inconclusive, stops
///    immediately without wasting runs on mutants.
/// 3. Evaluates each mutant `*.diff` sequentially (respecting `--budget-min`) with full
///    U1–U5 safety guarantees (`lock_mutant` before `reserve_slots`, `MutantSlotGuard`,
///    in-memory bytes, `allow_template_create = false`, `verify_clean_worktree`).
/// 4. Computes `combined_score_pct`, `concrete_score_pct`, and `formal_score_pct` and
///    writes redacted `mutant_suite.json` and `mutant_suite.md`.
pub fn run_mutant_suite(
    workbench: &Workbench,
    spec_target: &Path,
    mutants_dir: &Path,
    opts: MutantSuiteOptions<'_>,
) -> Result<MutantSuiteOutput> {
    let repo = workbench.repo.clone().ok_or_else(|| {
        anyhow::anyhow!(
            "'anabasis mutant-suite' requires Level 2 configuration with 'repo' (or --repo)"
        )
    })?;

    // Total pre-validation before touching any slot, worktree, or output dir (exit 3).
    let min_score = validate_score_threshold("--min-score", opts.min_score)?;
    let min_formal_score = validate_score_threshold("--min-formal-score", opts.min_formal_score)?;
    let (specs, is_spec_dir) = load_target_specs(spec_target, workbench)?;
    let patches = discover_and_validate_mutants(mutants_dir, &repo, &workbench.config.mutant)?;
    let sha = workbench.resolve_sha(opts.sha.unwrap_or("HEAD"))?;

    let started = Instant::now();
    let budget = opts.budget_override.or_else(|| {
        opts.budget_min
            .map(|m| Duration::from_secs(m.saturating_mul(60)))
    });

    let out_dir = match opts.out_dir {
        Some(dir) => {
            std::fs::create_dir_all(dir).with_context(|| {
                format!("failed to create mutant-suite output dir {}", dir.display())
            })?;
            dir.to_path_buf()
        }
        None => create_unique_dir(
            &workbench.workdir.join("mutant-suite"),
            &format!("{}-{}", utc_timestamp(), short_sha_display(&sha)),
        )?,
    };

    let clean_ev_root = out_dir.join("evidence").join("clean");
    let mutants_ev_root = out_dir.join("evidence").join("mutants");

    let spec_ids: Vec<String> = specs.iter().map(|s| s.id.clone()).collect();
    let (spec_id, title) = if !is_spec_dir && specs.len() == 1 {
        (specs[0].id.clone(), specs[0].spec.title.clone())
    } else {
        let dir_label = spec_target
            .file_name()
            .and_then(|n| n.to_str())
            .filter(|s| !s.is_empty())
            .unwrap_or("specs");
        (
            dir_label.to_string(),
            format!("{} specs in {}", specs.len(), spec_target.display()),
        )
    };
    let has_formal = specs.iter().any(|s| s.spec.formal.is_some());
    let verify_clean = workbench.config.mutant.verify_clean_worktree;

    // Step 1: Execute clean baseline (2× per spec) on a reserved slot, then release slot
    // before acquiring any per-mutant lock (preserves U1 lock ordering without deadlock).
    let (clean_status, clean_reason, clean_runs) =
        run_clean_baseline(workbench, &specs, &sha, &clean_ev_root, verify_clean)?;

    // Step 2: Evaluate mutants only if clean baseline passed cleanly.
    let mut mutant_items = Vec::with_capacity(patches.len());
    if clean_status != CleanStatus::Pass {
        let skip_reason = format!(
            "skipped: clean baseline did not pass ({})",
            clean_status.as_str()
        );
        for (name, patch) in patches {
            mutant_items.push(not_run_item(name, patch, skip_reason.clone()));
        }
    } else {
        for (idx, (name, patch)) in patches.into_iter().enumerate() {
            if budget.is_some_and(|b| started.elapsed() >= b) {
                mutant_items.push(not_run_item(
                    name,
                    patch,
                    "time budget expired before mutant started".to_string(),
                ));
                continue;
            }
            let item = evaluate_single_mutant(
                workbench,
                &specs,
                &sha,
                idx + 1,
                name,
                patch,
                &mutants_ev_root,
                verify_clean,
            )?;
            mutant_items.push(item);
        }
    }

    let classifications: Vec<MutantClassification> =
        mutant_items.iter().map(|m| m.classification).collect();
    let scores = MutantSuiteScores::from_classifications(&classifications);
    let (verdict, gate_failures) =
        evaluate_verdict(clean_status, &scores, min_score, min_formal_score);

    let json_path = out_dir.join("mutant_suite.json");
    let markdown_path = out_dir.join("mutant_suite.md");

    let output = MutantSuiteOutput {
        spec_id,
        spec_ids,
        title,
        spec_path: spec_target.to_path_buf(),
        mutants_dir: mutants_dir.to_path_buf(),
        out_dir: out_dir.clone(),
        sha,
        has_formal,
        clean_status,
        clean_reason,
        verdict,
        gate_failures,
        min_score,
        min_formal_score,
        budget_min: opts.budget_min,
        scores,
        duration_ms: u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
        clean_runs,
        mutants: mutant_items,
        json_path: json_path.clone(),
        markdown_path: markdown_path.clone(),
    }
    .redacted();

    let rendered_json = serialize_redacted_json(&output)?;
    std::fs::write(&json_path, format!("{rendered_json}\n"))
        .with_context(|| format!("failed to write {}", json_path.display()))?;

    let rendered_md = output.render_markdown();
    std::fs::write(&markdown_path, &rendered_md)
        .with_context(|| format!("failed to write {}", markdown_path.display()))?;

    Ok(output)
}

fn run_clean_baseline(
    workbench: &Workbench,
    specs: &[LoadedSpec],
    sha: &str,
    clean_ev_root: &Path,
    verify_clean: bool,
) -> Result<(CleanStatus, Option<String>, Vec<MutantRunSummary>)> {
    let reservations = workbench.reserve_slots(&[sha])?;
    let clean_res = reservations[0].as_ref();

    if verify_clean && let Err(err) = verify_clean_worktree(&clean_res.instance.worktree) {
        return Ok((
            CleanStatus::Inconclusive,
            Some(format!("{err:#}")),
            Vec::new(),
        ));
    }

    let mut all_runs = Vec::with_capacity(specs.len() * RUNS_PER_SIDE);
    let mut spec_statuses = Vec::with_capacity(specs.len());
    let mut first_failure_reason: Option<String> = None;

    for loaded in specs {
        let spec_ev_dir = if specs.len() == 1 {
            clean_ev_root.to_path_buf()
        } else {
            clean_ev_root.join(sanitize_dir_segment(&loaded.id))
        };
        std::fs::create_dir_all(&spec_ev_dir).with_context(|| {
            format!(
                "failed to create clean evidence dir {}",
                spec_ev_dir.display()
            )
        })?;
        let spec_dir = spec_parent_dir(&loaded.file);
        let mut outcomes = Vec::with_capacity(RUNS_PER_SIDE);
        for n in 1..=RUNS_PER_SIDE {
            let pair_run = pair::execute_side_run(
                workbench,
                &loaded.spec,
                clean_res,
                RunSide::Clean,
                n,
                &spec_ev_dir,
                None,
                true,
                false,
                Some(spec_dir),
            )?;
            let signal = inspect_run_signal(&pair_run.run);
            outcomes.push(pair_run.run.outcome);
            if pair_run.run.outcome != Outcome::Pass && first_failure_reason.is_none() {
                first_failure_reason = Some(format!("{}: {}", loaded.id, pair_run.run.summary));
            }
            all_runs.push(MutantRunSummary::from_pair_run(
                &loaded.id, &pair_run, &signal,
            ));
        }
        spec_statuses.push(classify_clean_outcomes(&outcomes));
    }

    let clean_after_err = if verify_clean {
        verify_clean_worktree(&clean_res.instance.worktree)
            .err()
            .map(|e| format!("{e:#}"))
    } else {
        None
    };

    drop(reservations);

    if let Some(dirty_msg) = clean_after_err {
        return Ok((CleanStatus::Inconclusive, Some(dirty_msg), all_runs));
    }

    let status = aggregate_clean_statuses(&spec_statuses);
    let reason = if status == CleanStatus::Pass {
        None
    } else {
        first_failure_reason
    };
    Ok((status, reason, all_runs))
}

#[allow(clippy::too_many_arguments)]
fn evaluate_single_mutant(
    workbench: &Workbench,
    specs: &[LoadedSpec],
    sha: &str,
    index: usize,
    name: String,
    patch: ValidatedPatch,
    mutants_ev_root: &Path,
    verify_clean: bool,
) -> Result<MutantSuiteItem> {
    let started = Instant::now();
    let stem = Path::new(&name)
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("mutant");
    let ev_dir = mutants_ev_root.join(format!(
        "{index:03}-{}-{}",
        sanitize_dir_segment(stem),
        patch.hash
    ));
    std::fs::create_dir_all(&ev_dir)
        .with_context(|| format!("failed to create mutant evidence dir {}", ev_dir.display()))?;

    // Lesson U1: acquire mutant lock BEFORE reserving any clean slot.
    let (_mutant_lock, lock_name) = workbench.lock_mutant(sha, &patch.hash)?;
    workbench.cleanup_mutant_leftovers(&lock_name)?;

    let reservations = workbench.reserve_slots(&[sha])?;
    let clean_res = reservations[0].as_ref();

    let prepared_mutant = workbench
        .prepare_mutant_worktree(sha, &patch.hash, &patch.bytes, &patch.files)
        .and_then(|mutant_wt| {
            mutant::copy_from_clean_worktree(
                &clean_res.instance.worktree,
                &mutant_wt,
                &workbench.config.mutant.copy_from_clean,
                &patch.files,
            )?;
            let pids_dir = workbench.provider_pids_dir(clean_res.instance.slot, &mutant_wt)?;
            provider::cleanup_leftovers(&pids_dir)?;
            if let Some(down_hook) = workbench
                .config
                .lifecycle
                .as_ref()
                .and_then(|l| l.down.as_ref())
            {
                let mutant_ctx = SlotContext::new(
                    &workbench.config,
                    clean_res.instance.slot,
                    sha,
                    workbench.workdir.clone(),
                    mutant_wt.clone(),
                )?;
                workbench.run_hook(
                    "down",
                    down_hook,
                    &mutant_ctx,
                    &BTreeMap::new(),
                    &BTreeMap::new(),
                    &BTreeMap::new(),
                    &[],
                )?;
            }
            Ok(mutant_wt)
        });

    let mut run_summaries = Vec::with_capacity(specs.len() * RUNS_PER_SIDE);
    let mut per_spec_classifications = Vec::with_capacity(specs.len());
    let mut first_concrete_reason: Option<String> = None;
    let mut first_formal_status: Option<FormalStatus> = None;
    let mut first_formal_invariant: Option<String> = None;
    let mut first_formal_reason: Option<String> = None;
    let mut first_inconclusive_reason: Option<String> = None;

    let infra_reason = match prepared_mutant {
        Err(err) => Some(format!("mutant not prepared: {err:#}")),
        Ok(mutant_wt) => {
            let dirty_before = if verify_clean {
                verify_clean_worktree(&clean_res.instance.worktree)
                    .err()
                    .map(|e| format!("{e:#}"))
            } else {
                None
            };
            match dirty_before {
                Some(dirty_msg) => Some(dirty_msg),
                None => {
                    // Lesson U1: register mutant marker BEFORE starting any mutant service.
                    let guard = workbench.register_mutant_on_slot(
                        clean_res.instance.slot,
                        &mutant_wt,
                        sha,
                        &lock_name,
                    )?;

                    for loaded in specs {
                        let spec_ev_dir = if specs.len() == 1 {
                            ev_dir.clone()
                        } else {
                            let d = ev_dir.join(sanitize_dir_segment(&loaded.id));
                            std::fs::create_dir_all(&d).with_context(|| {
                                format!("failed to create mutant spec dir {}", d.display())
                            })?;
                            d
                        };
                        let spec_dir = spec_parent_dir(&loaded.file);
                        let mut signals = Vec::with_capacity(RUNS_PER_SIDE);
                        for n in 1..=RUNS_PER_SIDE {
                            // Lesson U4: `allow_template_create = false` on mutant side!
                            let pair_run = pair::execute_side_run(
                                workbench,
                                &loaded.spec,
                                clean_res,
                                RunSide::Mutant,
                                n,
                                &spec_ev_dir,
                                Some(&mutant_wt),
                                false,
                                true,
                                Some(spec_dir),
                            )?;
                            let signal = inspect_run_signal(&pair_run.run);
                            if first_concrete_reason.is_none()
                                && signal.concrete == ChannelStatus::Fail
                            {
                                first_concrete_reason = signal.concrete_reason.clone();
                            }
                            if first_inconclusive_reason.is_none()
                                && signal.concrete == ChannelStatus::Inconclusive
                            {
                                first_inconclusive_reason = signal.concrete_reason.clone();
                            }
                            if let Some(status) = signal.formal_status {
                                // Prefer recording a failing/inconclusive formal status over a passing one.
                                let should_replace = first_formal_status.is_none()
                                    || (matches!(
                                        first_formal_status,
                                        Some(FormalStatus::Conforms)
                                    ) && status != FormalStatus::Conforms);
                                if should_replace {
                                    first_formal_status = Some(status);
                                    first_formal_invariant = signal.formal_invariant.clone();
                                    first_formal_reason = signal.formal_reason.clone();
                                }
                            }
                            run_summaries.push(MutantRunSummary::from_pair_run(
                                &loaded.id, &pair_run, &signal,
                            ));
                            signals.push(signal);
                        }
                        per_spec_classifications.push(classify_mutant_runs(&signals));
                    }

                    let teardown_err = guard
                        .finish()
                        .err()
                        .map(|err| format!("mutant teardown failed: {err:#}"));
                    let dirty_after = if verify_clean {
                        verify_clean_worktree(&clean_res.instance.worktree)
                            .err()
                            .map(|e| format!("{e:#}"))
                    } else {
                        None
                    };
                    teardown_err.or(dirty_after)
                }
            }
        }
    };

    drop(reservations);
    drop(_mutant_lock);

    let classification = match &infra_reason {
        Some(_) => MutantClassification::Inconclusive,
        None => aggregate_mutant_classifications(&per_spec_classifications),
    };

    let reason = infra_reason.or_else(|| match classification {
        MutantClassification::Inconclusive => first_inconclusive_reason
            .or_else(|| first_formal_reason.clone())
            .or_else(|| {
                run_summaries
                    .iter()
                    .find(|r| r.outcome == Outcome::Inconclusive)
                    .map(|r| r.summary.clone())
            }),
        MutantClassification::Flaky => {
            Some("non-deterministic outcomes across the 2 mutant runs".to_string())
        }
        MutantClassification::Survived => {
            Some("survived both concrete assertions and formal conformance".to_string())
        }
        _ => None,
    });

    Ok(MutantSuiteItem {
        name,
        file: patch.file,
        hash: patch.hash,
        files: patch.files,
        classification,
        concrete_killed: classification.concrete_killed(),
        formal_killed: classification.formal_killed(),
        concrete_reason: first_concrete_reason,
        formal_status: first_formal_status,
        formal_invariant: first_formal_invariant,
        formal_reason: first_formal_reason,
        reason,
        duration_ms: u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
        evidence_dir: Some(ev_dir),
        runs: run_summaries,
    })
}

fn not_run_item(name: String, patch: ValidatedPatch, reason: String) -> MutantSuiteItem {
    MutantSuiteItem {
        name,
        file: patch.file,
        hash: patch.hash,
        files: patch.files,
        classification: MutantClassification::NotRun,
        concrete_killed: false,
        formal_killed: false,
        concrete_reason: None,
        formal_status: None,
        formal_invariant: None,
        formal_reason: None,
        reason: Some(reason),
        duration_ms: 0,
        evidence_dir: None,
        runs: Vec::new(),
    }
}

fn spec_parent_dir(spec_path: &Path) -> &Path {
    spec_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."))
}

fn sanitize_dir_segment(raw: &str) -> String {
    let cleaned: String = raw
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-') {
                c
            } else {
                '_'
            }
        })
        .collect();
    let trimmed = cleaned.trim_matches('.');
    if trimmed.is_empty() {
        "item".to_string()
    } else {
        trimmed.to_string()
    }
}
