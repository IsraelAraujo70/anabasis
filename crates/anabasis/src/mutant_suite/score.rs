//! Signal inspection, mutant/clean classification, mutation scores, and verdict gates.

use std::path::Path;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::cli::{EXIT_FAIL, EXIT_INCONCLUSIVE, EXIT_OK};
use crate::formal::{FormalStatus, VerdictEffect, verdict_effect_for};
use crate::pair::{RUNS_PER_SIDE, formal_status_label};
use crate::runner::{FORGED_IP_NOTICE, Outcome, RunResult};

/// Maximum `steps.jsonl` size read when inspecting concrete step verdicts (64 MiB).
const MAX_STEPS_READ_BYTES: u64 = 64 << 20;

/// Outcome of an individual verification channel (concrete assertions or TLA+ model)
/// for a single execution.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ChannelStatus {
    Pass,
    Fail,
    Inconclusive,
    /// Channel did not apply (e.g. spec has no `formal:`, `formal.mode == advisory`,
    /// or execution halted before capturing any formal observation).
    NotApplicable,
}

/// Extracted concrete vs formal signals from a single [`RunResult`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SingleRunSignal {
    pub overall: Outcome,
    pub concrete: ChannelStatus,
    pub formal: ChannelStatus,
    pub concrete_reason: Option<String>,
    pub formal_reason: Option<String>,
    pub formal_status: Option<FormalStatus>,
    pub formal_invariant: Option<String>,
}

/// Classification of one mutant patch across concrete and formal (TLA+) channels.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
pub enum MutantClassification {
    /// Both a concrete `role: proof` step failed AND strict TLA+ reported `mismatch`/`invariant`.
    KilledByBoth,
    /// All concrete steps passed, but strict TLA+ caught `mismatch`/`invariant`.
    KilledByFormalOnly,
    /// A concrete `role: proof` step failed while TLA+ did not report a violation
    /// (signals either a loose model or early stop before a later formal projection).
    KilledByConcreteOnly,
    /// Both concrete assertions and TLA+ conformed across both mutant runs (blind spot).
    Survived,
    /// Non-deterministic outcome or channel split across the 2 mutant runs.
    Flaky,
    /// Patch failed to apply, dirty worktree, environment/setup error, or inconclusive TLA+ status.
    Inconclusive,
    /// Time budget (`--budget-min`) expired before the mutant started, or clean side failed.
    NotRun,
}

impl MutantClassification {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::KilledByBoth => "KilledByBoth",
            Self::KilledByFormalOnly => "KilledByFormalOnly",
            Self::KilledByConcreteOnly => "KilledByConcreteOnly",
            Self::Survived => "Survived",
            Self::Flaky => "Flaky",
            Self::Inconclusive => "Inconclusive",
            Self::NotRun => "NotRun",
        }
    }

    pub fn concrete_killed(self) -> bool {
        matches!(self, Self::KilledByBoth | Self::KilledByConcreteOnly)
    }

    pub fn formal_killed(self) -> bool {
        matches!(self, Self::KilledByBoth | Self::KilledByFormalOnly)
    }
}

/// Result of running the clean baseline (2× per spec) before evaluating mutants.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
pub enum CleanStatus {
    Pass,
    DoesNotPassClean,
    Flaky,
    Inconclusive,
}

impl CleanStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Pass => "Pass",
            Self::DoesNotPassClean => "DoesNotPassClean",
            Self::Flaky => "Flaky",
            Self::Inconclusive => "Inconclusive",
        }
    }
}

/// Overall verdict of `mutant` with a folder.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
pub enum MutantSuiteVerdict {
    Pass,
    Fail,
    DoesNotPassClean,
    Flaky,
    Inconclusive,
}

impl MutantSuiteVerdict {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Pass => "Pass",
            Self::Fail => "Fail",
            Self::DoesNotPassClean => "DoesNotPassClean",
            Self::Flaky => "Flaky",
            Self::Inconclusive => "Inconclusive",
        }
    }

    pub fn exit_code(self) -> u8 {
        match self {
            Self::Pass => EXIT_OK,
            Self::Fail | Self::DoesNotPassClean | Self::Flaky => EXIT_FAIL,
            Self::Inconclusive => EXIT_INCONCLUSIVE,
        }
    }
}

/// Aggregated counts and formal/concrete/combined mutation score percentages.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct MutantSuiteScores {
    pub total_mutants: usize,
    /// Mutants with a decisive evaluation (`total_mutants - inconclusive - not_run`).
    pub evaluated_mutants: usize,
    pub killed_by_both: usize,
    pub killed_by_formal_only: usize,
    pub killed_by_concrete_only: usize,
    pub survived: usize,
    pub flaky: usize,
    pub inconclusive: usize,
    pub not_run: usize,
    /// `(killed_by_both + killed_by_formal_only + killed_by_concrete_only) / evaluated * 100`.
    pub combined_score_pct: f64,
    /// `(killed_by_both + killed_by_concrete_only) / evaluated * 100`.
    pub concrete_score_pct: f64,
    /// `(killed_by_both + killed_by_formal_only) / evaluated * 100`.
    pub formal_score_pct: f64,
}

impl MutantSuiteScores {
    /// Computes all category counts and mutation score percentages from a slice of
    /// [`MutantClassification`] results.
    pub fn from_classifications(classifications: &[MutantClassification]) -> Self {
        let mut killed_by_both = 0usize;
        let mut killed_by_formal_only = 0usize;
        let mut killed_by_concrete_only = 0usize;
        let mut survived = 0usize;
        let mut flaky = 0usize;
        let mut inconclusive = 0usize;
        let mut not_run = 0usize;

        for c in classifications {
            match c {
                MutantClassification::KilledByBoth => killed_by_both += 1,
                MutantClassification::KilledByFormalOnly => killed_by_formal_only += 1,
                MutantClassification::KilledByConcreteOnly => killed_by_concrete_only += 1,
                MutantClassification::Survived => survived += 1,
                MutantClassification::Flaky => flaky += 1,
                MutantClassification::Inconclusive => inconclusive += 1,
                MutantClassification::NotRun => not_run += 1,
            }
        }

        let total_mutants = classifications.len();
        let evaluated_mutants =
            killed_by_both + killed_by_formal_only + killed_by_concrete_only + survived + flaky;

        let combined_killed = killed_by_both + killed_by_formal_only + killed_by_concrete_only;
        let concrete_killed = killed_by_both + killed_by_concrete_only;
        let formal_killed = killed_by_both + killed_by_formal_only;

        Self {
            total_mutants,
            evaluated_mutants,
            killed_by_both,
            killed_by_formal_only,
            killed_by_concrete_only,
            survived,
            flaky,
            inconclusive,
            not_run,
            combined_score_pct: pct_rounded(combined_killed, evaluated_mutants),
            concrete_score_pct: pct_rounded(concrete_killed, evaluated_mutants),
            formal_score_pct: pct_rounded(formal_killed, evaluated_mutants),
        }
    }

    fn raw_combined_pct(&self) -> f64 {
        raw_pct(
            self.killed_by_both + self.killed_by_formal_only + self.killed_by_concrete_only,
            self.evaluated_mutants,
        )
    }

    fn raw_formal_pct(&self) -> f64 {
        raw_pct(
            self.killed_by_both + self.killed_by_formal_only,
            self.evaluated_mutants,
        )
    }
}

fn raw_pct(numerator: usize, denominator: usize) -> f64 {
    if denominator == 0 {
        0.0
    } else {
        (numerator as f64) * 100.0 / (denominator as f64)
    }
}

fn pct_rounded(numerator: usize, denominator: usize) -> f64 {
    (raw_pct(numerator, denominator) * 100.0).round() / 100.0
}

/// Inspects a single [`RunResult`] (and its `steps.jsonl` when available) to separate
/// concrete `role: proof` step outcomes from strict formal TLA+ conformance outcomes.
pub fn inspect_run_signal(run: &RunResult) -> SingleRunSignal {
    // 1. Formal channel: strictly inspect `formal` / `formal_report`.
    let (formal, formal_status, formal_invariant, formal_reason) = match &run.formal {
        None => (ChannelStatus::NotApplicable, None, None, None),
        Some(summary) => {
            let effect = verdict_effect_for(summary.mode, summary.status);
            let report_msg = run
                .formal_report
                .as_ref()
                .map(|r| r.message.clone())
                .filter(|m| !m.is_empty());
            let invariant = run
                .formal_report
                .as_ref()
                .and_then(|r| r.diagnostics.as_ref())
                .and_then(|d| d.invariant_name.clone());
            let status_str = formal_status_label(summary.status);
            let reason = match effect {
                VerdictEffect::Fail | VerdictEffect::Inconclusive => Some(match &report_msg {
                    Some(msg) => format!("formal {status_str}: {msg}"),
                    None if is_formal_only_summary(&run.summary) => {
                        strip_forged_ip_notice(&run.summary).to_string()
                    }
                    None => format!(
                        "formal {status_str} ({}/{})",
                        summary.matched, summary.observations
                    ),
                }),
                VerdictEffect::Pass | VerdictEffect::Advisory => None,
            };
            let status = match effect {
                VerdictEffect::Pass => ChannelStatus::Pass,
                VerdictEffect::Fail => ChannelStatus::Fail,
                VerdictEffect::Inconclusive => ChannelStatus::Inconclusive,
                VerdictEffect::Advisory => ChannelStatus::NotApplicable,
            };
            (status, Some(summary.status), invariant, reason)
        }
    };

    // 2. Concrete channel: prefer authoritative `steps.jsonl` evidence when present;
    //    fall back to `RunResult` fields when `steps.jsonl` is absent (e.g. unit tests
    //    or pre-step startup errors).
    let (concrete, concrete_reason) = match inspect_steps_jsonl(&run.steps_file) {
        Some(result) => result,
        None => fallback_concrete_signal(run, formal),
    };

    SingleRunSignal {
        overall: run.outcome,
        concrete,
        formal,
        concrete_reason,
        formal_reason,
        formal_status,
        formal_invariant,
    }
}

fn inspect_steps_jsonl(steps_file: &Path) -> Option<(ChannelStatus, Option<String>)> {
    let meta = std::fs::metadata(steps_file).ok()?;
    if !meta.is_file() || meta.len() > MAX_STEPS_READ_BYTES {
        return None;
    }
    let raw = std::fs::read_to_string(steps_file).ok()?;
    let mut parsed_any = false;
    for line in raw.lines().filter(|l| !l.trim().is_empty()) {
        let Ok(v) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        let Some(verdict) = v.get("verdict").and_then(Value::as_str) else {
            continue;
        };
        parsed_any = true;
        if verdict == "match" {
            continue;
        }
        let name = v
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or("unnamed step");
        let detail = v.get("detail").and_then(Value::as_str).unwrap_or(verdict);
        let role = v.get("role").and_then(Value::as_str).unwrap_or("setup");
        let reason = format!("'{name}': {detail}");
        if verdict == "mismatch" && role == "proof" {
            return Some((ChannelStatus::Fail, Some(reason)));
        }
        return Some((ChannelStatus::Inconclusive, Some(reason)));
    }
    if parsed_any {
        Some((ChannelStatus::Pass, None))
    } else {
        None
    }
}

fn fallback_concrete_signal(
    run: &RunResult,
    formal: ChannelStatus,
) -> (ChannelStatus, Option<String>) {
    let clean_summary = strip_forged_ip_notice(&run.summary);
    match run.outcome {
        Outcome::Pass => (ChannelStatus::Pass, None),
        Outcome::Fail => {
            if formal == ChannelStatus::Fail && is_formal_only_summary(clean_summary) {
                (ChannelStatus::Pass, None)
            } else {
                (ChannelStatus::Fail, Some(clean_summary.to_string()))
            }
        }
        Outcome::Inconclusive => {
            if formal == ChannelStatus::Inconclusive && is_formal_only_summary(clean_summary) {
                (ChannelStatus::Pass, None)
            } else {
                (ChannelStatus::Inconclusive, Some(clean_summary.to_string()))
            }
        }
    }
}

fn strip_forged_ip_notice(summary: &str) -> &str {
    summary
        .strip_suffix(&format!("\n{FORGED_IP_NOTICE}"))
        .unwrap_or(summary)
}

fn is_formal_only_summary(summary: &str) -> bool {
    let s = strip_forged_ip_notice(summary);
    s.starts_with("formal ") || s.starts_with("formal:")
}

/// Classifies the clean baseline runs for a single spec (2 runs).
pub fn classify_clean_outcomes(outcomes: &[Outcome]) -> CleanStatus {
    if outcomes.len() < RUNS_PER_SIDE || outcomes.contains(&Outcome::Inconclusive) {
        return CleanStatus::Inconclusive;
    }
    if !outcomes.windows(2).all(|w| w[0] == w[1]) {
        return CleanStatus::Flaky;
    }
    if outcomes[0] == Outcome::Fail {
        CleanStatus::DoesNotPassClean
    } else {
        CleanStatus::Pass
    }
}

/// Aggregates clean baseline statuses across one or more specs.
pub fn aggregate_clean_statuses(statuses: &[CleanStatus]) -> CleanStatus {
    if statuses.is_empty() {
        return CleanStatus::Inconclusive;
    }
    if statuses.contains(&CleanStatus::Inconclusive) {
        return CleanStatus::Inconclusive;
    }
    if statuses.contains(&CleanStatus::Flaky) {
        return CleanStatus::Flaky;
    }
    if statuses.contains(&CleanStatus::DoesNotPassClean) {
        return CleanStatus::DoesNotPassClean;
    }
    CleanStatus::Pass
}

/// Classifies the 2 mutant runs for a single spec into concrete vs formal kill categories.
pub fn classify_mutant_runs(signals: &[SingleRunSignal]) -> MutantClassification {
    if signals.len() < RUNS_PER_SIDE
        || signals.iter().any(|s| {
            s.overall == Outcome::Inconclusive
                || s.concrete == ChannelStatus::Inconclusive
                || s.formal == ChannelStatus::Inconclusive
        })
    {
        return MutantClassification::Inconclusive;
    }

    let first = &signals[0];
    let first_concrete_fail = first.concrete == ChannelStatus::Fail;
    let first_formal_fail = first.formal == ChannelStatus::Fail;
    let uniform = signals.iter().skip(1).all(|s| {
        s.overall == first.overall
            && (s.concrete == ChannelStatus::Fail) == first_concrete_fail
            && (s.formal == ChannelStatus::Fail) == first_formal_fail
    });
    if !uniform {
        return MutantClassification::Flaky;
    }

    match (first_concrete_fail, first_formal_fail) {
        (true, true) => MutantClassification::KilledByBoth,
        (false, true) => MutantClassification::KilledByFormalOnly,
        (true, false) => MutantClassification::KilledByConcreteOnly,
        (false, false) => MutantClassification::Survived,
    }
}

/// Aggregates per-spec classifications for a single mutant when `<SPEC>` is a directory
/// of multiple specs. Reduces identically to `per_spec[0]` for a single spec.
pub fn aggregate_mutant_classifications(per_spec: &[MutantClassification]) -> MutantClassification {
    if per_spec.is_empty() {
        return MutantClassification::Inconclusive;
    }
    if per_spec.len() == 1 {
        return per_spec[0];
    }
    let any_concrete = per_spec.iter().any(|c| c.concrete_killed());
    let any_formal = per_spec.iter().any(|c| c.formal_killed());
    let any_inconclusive = per_spec.iter().any(|c| {
        matches!(
            c,
            MutantClassification::Inconclusive | MutantClassification::NotRun
        )
    });
    let any_flaky = per_spec.contains(&MutantClassification::Flaky);

    if any_concrete && any_formal {
        MutantClassification::KilledByBoth
    } else if any_inconclusive {
        MutantClassification::Inconclusive
    } else if any_flaky {
        MutantClassification::Flaky
    } else if any_formal {
        MutantClassification::KilledByFormalOnly
    } else if any_concrete {
        MutantClassification::KilledByConcreteOnly
    } else {
        MutantClassification::Survived
    }
}

/// Evaluates final suite verdict and human-readable gate failures according to the v2
/// exit code contract.
pub fn evaluate_verdict(
    clean_status: CleanStatus,
    scores: &MutantSuiteScores,
    min_score: Option<f64>,
    min_formal_score: Option<f64>,
) -> (MutantSuiteVerdict, Vec<String>) {
    match clean_status {
        CleanStatus::DoesNotPassClean => return (MutantSuiteVerdict::DoesNotPassClean, Vec::new()),
        CleanStatus::Flaky => return (MutantSuiteVerdict::Flaky, Vec::new()),
        CleanStatus::Inconclusive => return (MutantSuiteVerdict::Inconclusive, Vec::new()),
        CleanStatus::Pass => {}
    }

    if scores.evaluated_mutants == 0 {
        return (MutantSuiteVerdict::Inconclusive, Vec::new());
    }

    let mut gate_failures = Vec::new();
    let has_thresholds = min_score.is_some() || min_formal_score.is_some();

    if let Some(min) = min_score
        && scores.raw_combined_pct() < min
    {
        gate_failures.push(format!(
            "combined_score_pct {:.2}% is below --min-score {:.2}%",
            scores.combined_score_pct, min
        ));
    }
    if let Some(min) = min_formal_score
        && scores.raw_formal_pct() < min
    {
        gate_failures.push(format!(
            "formal_score_pct {:.2}% is below --min-formal-score {:.2}%",
            scores.formal_score_pct, min
        ));
    }

    if !gate_failures.is_empty() {
        return (MutantSuiteVerdict::Fail, gate_failures);
    }

    if !has_thresholds && scores.survived > 0 {
        return (MutantSuiteVerdict::Fail, gate_failures);
    }

    if scores.flaky > 0 {
        return (MutantSuiteVerdict::Flaky, gate_failures);
    }

    if scores.inconclusive > 0 || scores.not_run > 0 {
        return (MutantSuiteVerdict::Inconclusive, gate_failures);
    }

    (MutantSuiteVerdict::Pass, gate_failures)
}
