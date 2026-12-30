//! Layer summarization, TLA+ formal coverage delta computation, and overall
//! verdict combination for `anabasis pr-proof`.

use std::collections::{BTreeMap, BTreeSet};

use crate::cause::CauseCounts;
use crate::formal::WitnessStep;
use crate::mutant::MutantVerdict;
use crate::mutant_suite::{self, MutantSuiteOutput, MutantSuiteVerdict};
use crate::pair::PairVerdict;
use crate::redact;
use crate::suite::{FormalModelCoverage, SuiteOutput, SuiteStatus};

use super::schema::{
    ExploreEvidenceInput, ExploreReproInput, ExploreShrunkRepro, ExploreSummary, FormalModelDelta,
    LayerStatus, PrProofStatus, RemainingWitness, SuiteSummary,
};

pub(super) fn summarize_suite(suite: &SuiteOutput) -> SuiteSummary {
    let item_failed = suite
        .items
        .iter()
        .filter(|i| matches!(i.status, SuiteStatus::Fail))
        .count();
    let item_flaky = suite
        .items
        .iter()
        .filter(|i| matches!(i.status, SuiteStatus::Flaky))
        .count();
    let item_inconclusive = suite
        .items
        .iter()
        .filter(|i| matches!(i.status, SuiteStatus::Inconclusive))
        .count();
    let item_not_run = suite
        .items
        .iter()
        .filter(|i| matches!(i.status, SuiteStatus::NotRun))
        .count();

    let failed = suite.failed.max(item_failed);
    let flaky = suite.flaky.max(item_flaky);
    let inconclusive = suite.inconclusive.max(item_inconclusive);
    let not_run = suite.not_run.max(item_not_run);
    let total = suite.total.max(suite.items.len());

    let status = if failed > 0 || flaky > 0 {
        LayerStatus::Fail
    } else if inconclusive > 0 || not_run > 0 || total == 0 {
        LayerStatus::Inconclusive
    } else {
        LayerStatus::Pass
    };

    let failed_specs: Vec<String> = suite
        .items
        .iter()
        .filter(|i| i.status != SuiteStatus::Pass)
        .map(|i| redact::text(&i.id, &[]))
        .collect();

    let from_items = CauseCounts::from_causes(
        suite
            .items
            .iter()
            .filter(|i| i.status != SuiteStatus::Pass)
            .filter_map(|i| i.cause),
    );
    let causes = if from_items.is_empty() {
        suite.causes
    } else {
        from_items
    };

    SuiteSummary {
        status,
        sha: suite.sha.as_deref().map(|s| redact::text(s, &[])),
        total,
        out_of: suite.out_of,
        passed: suite.passed,
        failed,
        flaky,
        inconclusive,
        not_run,
        duration_ms: suite.duration_ms,
        failed_specs,
        causes,
    }
}

struct NormalizedModelCoverage {
    total_actions: usize,
    covered_actions: BTreeSet<String>,
    inferred_actions: BTreeSet<String>,
    simulated_actions: BTreeSet<String>,
    uncovered_witnesses: Vec<RemainingWitness>,
}

impl NormalizedModelCoverage {
    /// The ones of `actions` that no configuration of the model covers.
    fn uncovered(&self, actions: &BTreeSet<String>) -> Vec<String> {
        actions
            .difference(&self.covered_actions)
            .map(|a| redact::text(a, &[]))
            .collect()
    }
}

fn index_formal_coverage(
    entries: &[FormalModelCoverage],
) -> BTreeMap<String, NormalizedModelCoverage> {
    let mut map: BTreeMap<String, NormalizedModelCoverage> = BTreeMap::new();
    for cov in entries {
        let key = cov.spec.trim().to_string();
        let covered_set: BTreeSet<String> = cov
            .report
            .covered_actions
            .iter()
            .map(|c| c.action.clone())
            .collect();
        let witnesses: Vec<RemainingWitness> = cov
            .report
            .uncovered_actions
            .iter()
            .map(|u| RemainingWitness {
                action: redact::text(&u.action, &[]),
                status: u.status,
                witness_path: u
                    .witness
                    .as_deref()
                    .map(|steps| redact::text(&format_witness_path(steps), &[])),
            })
            .collect();

        let entry = map.entry(key).or_insert_with(|| NormalizedModelCoverage {
            total_actions: cov.report.total_actions,
            covered_actions: BTreeSet::new(),
            inferred_actions: BTreeSet::new(),
            simulated_actions: BTreeSet::new(),
            uncovered_witnesses: Vec::new(),
        });
        entry.total_actions = entry.total_actions.max(cov.report.total_actions);
        entry.covered_actions.extend(covered_set);
        let inferred = cov.report.inferred_actions.iter();
        entry
            .inferred_actions
            .extend(inferred.map(|a| a.action.clone()));
        let simulated = cov.report.simulated_actions.iter();
        entry
            .simulated_actions
            .extend(simulated.map(|a| a.action.clone()));
        if entry.uncovered_witnesses.is_empty() {
            entry.uncovered_witnesses = witnesses;
        }
    }
    map
}

pub(super) fn coverage_pct(covered: usize, total: usize) -> f64 {
    if total == 0 {
        100.0
    } else {
        (covered as f64 / total as f64) * 100.0
    }
}

fn round_one_decimal(v: f64) -> f64 {
    let r = (v * 10.0).round() / 10.0;
    if r.abs() < 1e-9 { 0.0 } else { r }
}

/// Computes per-model TLA+ formal coverage deltas between `current` and an
/// optional `baseline`.
pub fn compute_formal_coverage_deltas(
    current: &[FormalModelCoverage],
    baseline: Option<&[FormalModelCoverage]>,
) -> Vec<FormalModelDelta> {
    let current_map = index_formal_coverage(current);
    let baseline_map = baseline.map(index_formal_coverage);

    let mut all_models: BTreeSet<String> = current_map.keys().cloned().collect();
    if let Some(base) = &baseline_map {
        all_models.extend(base.keys().cloned());
    }

    let mut deltas = Vec::with_capacity(all_models.len());

    for model_name in all_models {
        let cur = current_map.get(&model_name);
        let base = baseline_map.as_ref().and_then(|m| m.get(&model_name));

        match (cur, base) {
            (Some(c), Some(b)) => {
                let c_cov = c.covered_actions.len();
                let b_cov = b.covered_actions.len();
                let c_pct_raw = coverage_pct(c_cov, c.total_actions);
                let b_pct_raw = coverage_pct(b_cov, b.total_actions);
                let c_pct = round_one_decimal(c_pct_raw);
                let b_pct = round_one_decimal(b_pct_raw);
                let delta_pp = round_one_decimal(c_pct_raw - b_pct_raw);

                let newly_covered: Vec<String> = c
                    .covered_actions
                    .difference(&b.covered_actions)
                    .map(|a| redact::text(a, &[]))
                    .collect();
                let lost: Vec<String> = b
                    .covered_actions
                    .difference(&c.covered_actions)
                    .map(|a| redact::text(a, &[]))
                    .collect();

                let regressed = !lost.is_empty() || (c_pct_raw + 1e-9 < b_pct_raw);
                let remaining_uncovered = c
                    .uncovered_witnesses
                    .len()
                    .max(c.total_actions.saturating_sub(c_cov));

                deltas.push(FormalModelDelta {
                    spec: redact::text(&model_name, &[]),
                    baseline_covered: Some(b_cov),
                    baseline_total: Some(b.total_actions),
                    baseline_pct: Some(b_pct),
                    current_covered: c_cov,
                    current_total: c.total_actions,
                    current_pct: c_pct,
                    delta_pp: Some(delta_pp),
                    newly_covered_actions: newly_covered,
                    lost_actions: lost,
                    inferred_actions: c.uncovered(&c.inferred_actions),
                    simulated_actions: c.uncovered(&c.simulated_actions),
                    remaining_uncovered,
                    remaining_witnesses: c.uncovered_witnesses.clone(),
                    regressed,
                });
            }
            (Some(c), None) => {
                let c_cov = c.covered_actions.len();
                let c_pct = round_one_decimal(coverage_pct(c_cov, c.total_actions));
                let newly_covered: Vec<String> = if baseline_map.is_some() {
                    c.covered_actions
                        .iter()
                        .map(|a| redact::text(a, &[]))
                        .collect()
                } else {
                    Vec::new()
                };
                let remaining_uncovered = c
                    .uncovered_witnesses
                    .len()
                    .max(c.total_actions.saturating_sub(c_cov));

                deltas.push(FormalModelDelta {
                    spec: redact::text(&model_name, &[]),
                    baseline_covered: None,
                    baseline_total: None,
                    baseline_pct: None,
                    current_covered: c_cov,
                    current_total: c.total_actions,
                    current_pct: c_pct,
                    delta_pp: None,
                    newly_covered_actions: newly_covered,
                    lost_actions: Vec::new(),
                    inferred_actions: c.uncovered(&c.inferred_actions),
                    simulated_actions: c.uncovered(&c.simulated_actions),
                    remaining_uncovered,
                    remaining_witnesses: c.uncovered_witnesses.clone(),
                    regressed: false,
                });
            }
            (None, Some(b)) => {
                // Model was covered in baseline and completely disappeared from current suite.
                let b_cov = b.covered_actions.len();
                let b_pct_raw = coverage_pct(b_cov, b.total_actions);
                let b_pct = round_one_decimal(b_pct_raw);
                let lost: Vec<String> = b
                    .covered_actions
                    .iter()
                    .map(|a| redact::text(a, &[]))
                    .collect();
                let regressed = b_cov > 0;
                deltas.push(FormalModelDelta {
                    spec: redact::text(&model_name, &[]),
                    baseline_covered: Some(b_cov),
                    baseline_total: Some(b.total_actions),
                    baseline_pct: Some(b_pct),
                    current_covered: 0,
                    current_total: b.total_actions,
                    current_pct: 0.0,
                    delta_pp: Some(round_one_decimal(-b_pct_raw)),
                    newly_covered_actions: Vec::new(),
                    lost_actions: lost,
                    inferred_actions: Vec::new(),
                    simulated_actions: Vec::new(),
                    remaining_uncovered: b.total_actions,
                    remaining_witnesses: Vec::new(),
                    regressed,
                });
            }
            (None, None) => {}
        }
    }

    deltas
}

pub(super) fn pair_verdict_status(verdict: PairVerdict) -> LayerStatus {
    match verdict {
        PairVerdict::Valid => LayerStatus::Pass,
        PairVerdict::DoesNotFailBefore | PairVerdict::DoesNotPassAfter | PairVerdict::Flaky => {
            LayerStatus::Fail
        }
        PairVerdict::Inconclusive => LayerStatus::Inconclusive,
    }
}

pub(super) fn mutant_verdict_status(verdict: MutantVerdict) -> LayerStatus {
    match verdict {
        MutantVerdict::Kills => LayerStatus::Pass,
        MutantVerdict::Survives | MutantVerdict::DoesNotPassClean | MutantVerdict::Flaky => {
            LayerStatus::Fail
        }
        MutantVerdict::Inconclusive => LayerStatus::Inconclusive,
    }
}

pub(super) fn evaluate_mutant_suite_layer(
    output: &MutantSuiteOutput,
) -> (MutantSuiteVerdict, LayerStatus, Vec<String>) {
    let (recomputed_verdict, recomputed_gates) = mutant_suite::evaluate_verdict(
        output.clean_status,
        &output.scores,
        output.min_score,
        output.min_formal_score,
    );

    let mut gates = output.gate_failures.clone();
    for g in recomputed_gates {
        if !gates.contains(&g) {
            gates.push(g);
        }
    }

    let rank = |v: MutantSuiteVerdict| -> u8 {
        match v {
            MutantSuiteVerdict::Pass => 0,
            MutantSuiteVerdict::Inconclusive => 1,
            MutantSuiteVerdict::Flaky
            | MutantSuiteVerdict::Fail
            | MutantSuiteVerdict::DoesNotPassClean => 2,
        }
    };

    let effective = if rank(recomputed_verdict) > rank(output.verdict) {
        recomputed_verdict
    } else if !gates.is_empty() && rank(output.verdict) < 2 {
        MutantSuiteVerdict::Fail
    } else {
        output.verdict
    };

    let status = match effective {
        MutantSuiteVerdict::Pass => LayerStatus::Pass,
        MutantSuiteVerdict::Fail
        | MutantSuiteVerdict::DoesNotPassClean
        | MutantSuiteVerdict::Flaky => LayerStatus::Fail,
        MutantSuiteVerdict::Inconclusive => LayerStatus::Inconclusive,
    };

    (effective, status, gates)
}

pub(super) fn summarize_explore(
    input: ExploreEvidenceInput,
    replay: Option<String>,
) -> ExploreSummary {
    let shrunk_repros: Vec<ExploreShrunkRepro> = input
        .shrunk_repros
        .into_iter()
        .enumerate()
        .map(|(idx, entry)| match entry {
            ExploreReproInput::PathOnly(p) => ExploreShrunkRepro {
                label: redact::text(&p, &[]),
                path: Some(redact::text(&p, &[])),
                invariant: None,
                steps: None,
            },
            ExploreReproInput::Structured {
                id,
                title,
                path,
                invariant,
                steps,
            } => {
                let label = id
                    .or(title)
                    .or_else(|| path.clone())
                    .unwrap_or_else(|| format!("repro-{}", idx + 1));
                ExploreShrunkRepro {
                    label: redact::text(&label, &[]),
                    path: path.as_deref().map(|p| redact::text(p, &[])),
                    invariant: invariant.as_deref().map(|i| redact::text(i, &[])),
                    steps,
                }
            }
        })
        .collect();

    let bugs_found = input.bugs_found.max(shrunk_repros.len());
    let norm_status = input
        .status
        .as_deref()
        .map(|s| s.trim().to_ascii_lowercase().replace('-', "_"));

    let status = match norm_status.as_deref() {
        Some("inconclusive" | "not_run" | "not_observed" | "error") => LayerStatus::Inconclusive,
        Some("findings_reported" | "findingsreported") => LayerStatus::FindingsReported,
        Some("fail" | "failed") => LayerStatus::Fail,
        _ if bugs_found > 0 => LayerStatus::Fail,
        _ if !input.missing_required.is_empty() => LayerStatus::Inconclusive,
        Some("pass" | "clean" | "ok") => LayerStatus::Pass,
        None if input.inconclusive_runs > 0 => LayerStatus::Inconclusive,
        _ if input.iterations == 0 && input.unique_states == 0 && norm_status.is_none() => {
            LayerStatus::Inconclusive
        }
        _ => LayerStatus::Pass,
    };

    ExploreSummary {
        spec: redact::text(&input.spec, &[]),
        iterations: input.iterations,
        unique_states: input.unique_states,
        coverage_pct: input.coverage_pct.filter(|v| v.is_finite()),
        bugs_found,
        shrunk_repros,
        status,
        replay,
    }
}

pub(super) fn combine_overall_status(
    layer_statuses: &[LayerStatus],
    audit_clean: bool,
) -> PrProofStatus {
    if !audit_clean {
        return PrProofStatus::FailedAudit;
    }
    if layer_statuses.contains(&LayerStatus::Fail) {
        return PrProofStatus::Failed;
    }
    if layer_statuses.contains(&LayerStatus::Inconclusive) {
        return PrProofStatus::Inconclusive;
    }
    PrProofStatus::Verified
}

fn format_witness_path(steps: &[WitnessStep]) -> String {
    steps
        .iter()
        .enumerate()
        .map(|(idx, step)| match (&step.action_label, &step.action) {
            (Some(label), _) => label.clone(),
            (None, Some(name)) => name.clone(),
            (None, None) if idx == 0 => "Init".to_string(),
            (None, None) => "Stutter".to_string(),
        })
        .collect::<Vec<_>>()
        .join(" → ")
}
