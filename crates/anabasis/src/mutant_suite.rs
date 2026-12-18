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

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::cli::{EXIT_FAIL, EXIT_INCONCLUSIVE, EXIT_OK};
use crate::config::MutantPolicy;
use crate::formal::{FormalStatus, VerdictEffect, verdict_effect_for};
use crate::lifecycle::{
    SlotContext, Workbench, create_unique_dir, utc_timestamp, verify_clean_worktree,
};
use crate::mutant::{self, ValidatedPatch};
use crate::pair::{self, PairRun, RUNS_PER_SIDE, RunSide, formal_status_label, short_sha_display};
use crate::provider;
use crate::redact;
use crate::runner::{FORGED_IP_NOTICE, FormalSummary, Outcome, RunResult};
use crate::spec::ReproductionSpec;
use crate::suite::{self, LoadedSpec};

/// Maximum `steps.jsonl` size read when inspecting concrete step verdicts (64 MiB).
const MAX_STEPS_READ_BYTES: u64 = 64 << 20;

/// Maximum characters per Markdown table cell summary (applied via `redact::marked`).
const MAX_MD_CELL_CHARS: usize = 160;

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

/// Overall verdict of a `mutant-suite` run.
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

/// Compact summary of one clean or mutant sub-run inside `mutant_suite.json`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct MutantRunSummary {
    pub spec_id: String,
    pub side: RunSide,
    pub n: usize,
    pub outcome: Outcome,
    pub concrete_failed: bool,
    pub formal_failed: bool,
    pub summary: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub formal: Option<FormalSummary>,
    pub duration_ms: u64,
    pub steps_file: PathBuf,
}

impl MutantRunSummary {
    fn from_pair_run(spec_id: &str, pair_run: &PairRun, signal: &SingleRunSignal) -> Self {
        Self {
            spec_id: redact::text(spec_id, &[]),
            side: pair_run.side,
            n: pair_run.n,
            outcome: pair_run.run.outcome,
            concrete_failed: signal.concrete == ChannelStatus::Fail,
            formal_failed: signal.formal == ChannelStatus::Fail,
            summary: redact::text(&pair_run.run.summary, &[]),
            formal: pair_run.run.formal.clone(),
            duration_ms: u64::try_from(pair_run.run.duration_ms).unwrap_or(u64::MAX),
            steps_file: pair_run.run.steps_file.clone(),
        }
    }

    fn redacted(&self) -> Self {
        Self {
            spec_id: redact::text(&self.spec_id, &[]),
            side: self.side,
            n: self.n,
            outcome: self.outcome,
            concrete_failed: self.concrete_failed,
            formal_failed: self.formal_failed,
            summary: redact::text(&self.summary, &[]),
            formal: self.formal.clone(),
            duration_ms: self.duration_ms,
            steps_file: self.steps_file.clone(),
        }
    }
}

/// Evaluation record for one `*.diff` mutant patch.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct MutantSuiteItem {
    /// Patch filename (e.g. `01-breaks-http-only.diff`).
    pub name: String,
    pub file: PathBuf,
    pub hash: String,
    pub files: Vec<String>,
    pub classification: MutantClassification,
    pub concrete_killed: bool,
    pub formal_killed: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub concrete_reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub formal_status: Option<FormalStatus>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub formal_invariant: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub formal_reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    pub duration_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub evidence_dir: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub runs: Vec<MutantRunSummary>,
}

impl MutantSuiteItem {
    fn redacted(&self) -> Self {
        Self {
            name: redact::text(&self.name, &[]),
            file: self.file.clone(),
            hash: redact::text(&self.hash, &[]),
            files: self.files.iter().map(|f| redact::text(f, &[])).collect(),
            classification: self.classification,
            concrete_killed: self.concrete_killed,
            formal_killed: self.formal_killed,
            concrete_reason: self
                .concrete_reason
                .as_deref()
                .map(|r| redact::text(r, &[])),
            formal_status: self.formal_status,
            formal_invariant: self
                .formal_invariant
                .as_deref()
                .map(|r| redact::text(r, &[])),
            formal_reason: self.formal_reason.as_deref().map(|r| redact::text(r, &[])),
            reason: self.reason.as_deref().map(|r| redact::text(r, &[])),
            duration_ms: self.duration_ms,
            evidence_dir: self.evidence_dir.clone(),
            runs: self.runs.iter().map(MutantRunSummary::redacted).collect(),
        }
    }
}

/// Complete redacted output of `anabasis mutant-suite`, written to `mutant_suite.json`
/// and printed to stdout.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct MutantSuiteOutput {
    pub spec_id: String,
    pub spec_ids: Vec<String>,
    pub title: String,
    pub spec_path: PathBuf,
    pub mutants_dir: PathBuf,
    pub out_dir: PathBuf,
    pub sha: String,
    pub has_formal: bool,
    pub clean_status: CleanStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub clean_reason: Option<String>,
    pub verdict: MutantSuiteVerdict,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub gate_failures: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_score: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_formal_score: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub budget_min: Option<u64>,
    #[serde(flatten)]
    pub scores: MutantSuiteScores,
    pub duration_ms: u64,
    pub clean_runs: Vec<MutantRunSummary>,
    pub mutants: Vec<MutantSuiteItem>,
    pub json_path: PathBuf,
    pub markdown_path: PathBuf,
}

impl MutantSuiteOutput {
    /// Exit code consistent with the v2 CLI contract.
    pub fn exit_code(&self) -> u8 {
        self.verdict.exit_code()
    }

    /// Returns a fully redacted copy safe for `mutant_suite.json`, `mutant_suite.md`, and stdout.
    pub fn redacted(&self) -> Self {
        Self {
            spec_id: redact::text(&self.spec_id, &[]),
            spec_ids: self.spec_ids.iter().map(|s| redact::text(s, &[])).collect(),
            title: redact::text(&self.title, &[]),
            spec_path: self.spec_path.clone(),
            mutants_dir: self.mutants_dir.clone(),
            out_dir: self.out_dir.clone(),
            sha: redact::text(&self.sha, &[]),
            has_formal: self.has_formal,
            clean_status: self.clean_status,
            clean_reason: self.clean_reason.as_deref().map(|r| redact::text(r, &[])),
            verdict: self.verdict,
            gate_failures: self
                .gate_failures
                .iter()
                .map(|g| redact::text(g, &[]))
                .collect(),
            min_score: self.min_score,
            min_formal_score: self.min_formal_score,
            budget_min: self.budget_min,
            scores: self.scores.clone(),
            duration_ms: self.duration_ms,
            clean_runs: self
                .clean_runs
                .iter()
                .map(MutantRunSummary::redacted)
                .collect(),
            mutants: self.mutants.iter().map(MutantSuiteItem::redacted).collect(),
            json_path: self.json_path.clone(),
            markdown_path: self.markdown_path.clone(),
        }
    }

    /// Renders `mutant_suite.md`: scoreboard header, concrete/formal/combined score
    /// table, classification breakdown, gate failures, and per-mutant details.
    pub fn render_markdown(&self) -> String {
        let short = short_sha_display(&self.sha);
        let mut md = format!(
            "# Anabasis Formal Mutation Score (`{}` @ `{}`)\n\n",
            md_code_inner(&self.spec_id, 80),
            md_code_inner(short, 16),
        );

        md.push_str(&format!(
            "- **Verdict:** `{}` (clean baseline: `{}`)\n",
            self.verdict.as_str(),
            self.clean_status.as_str(),
        ));
        md.push_str(&format!(
            "- **Mutants:** {} total, {} evaluated ({} killed by both, {} formal only, {} concrete only, {} survived, {} flaky, {} inconclusive, {} not run)\n",
            self.scores.total_mutants,
            self.scores.evaluated_mutants,
            self.scores.killed_by_both,
            self.scores.killed_by_formal_only,
            self.scores.killed_by_concrete_only,
            self.scores.survived,
            self.scores.flaky,
            self.scores.inconclusive,
            self.scores.not_run,
        ));
        md.push_str(&format!(
            "- **Duration:** {}\n",
            format_duration_ms(self.duration_ms)
        ));

        if !self.has_formal {
            md.push_str(
                "\n> **Note:** None of the evaluated specs declare a `formal:` TLA+ block; formal mutation score is `0.0%`.\n",
            );
        }

        if let Some(reason) = &self.clean_reason {
            md.push_str(&format!(
                "\n> **Clean baseline notice:** {}\n",
                md_prose(reason, MAX_MD_CELL_CHARS)
            ));
        }

        if !self.gate_failures.is_empty() {
            md.push_str("\n## Gate Failures\n\n");
            for failure in &self.gate_failures {
                md.push_str(&format!("- {}\n", md_prose(failure, MAX_MD_CELL_CHARS)));
            }
        }

        let combined_killed = self.scores.killed_by_both
            + self.scores.killed_by_formal_only
            + self.scores.killed_by_concrete_only;
        let concrete_killed = self.scores.killed_by_both + self.scores.killed_by_concrete_only;
        let formal_killed = self.scores.killed_by_both + self.scores.killed_by_formal_only;

        let min_score_cell = self
            .min_score
            .map(|m| format!(">= {m:.2}%"))
            .unwrap_or_else(|| "—".to_string());
        let min_formal_cell = self
            .min_formal_score
            .map(|m| format!(">= {m:.2}%"))
            .unwrap_or_else(|| "—".to_string());

        md.push_str("\n## Scores\n\n");
        md.push_str("| Metric | Score | Killed / Evaluated | Gate |\n");
        md.push_str("| --- | ---: | ---: | ---: |\n");
        md.push_str(&format!(
            "| Combined Mutation Score | **{:.2}%** | {} / {} | {} |\n",
            self.scores.combined_score_pct,
            combined_killed,
            self.scores.evaluated_mutants,
            min_score_cell,
        ));
        md.push_str(&format!(
            "| Formal (TLA+) Mutation Score | **{:.2}%** | {} / {} | {} |\n",
            self.scores.formal_score_pct,
            formal_killed,
            self.scores.evaluated_mutants,
            min_formal_cell,
        ));
        md.push_str(&format!(
            "| Concrete Mutation Score | **{:.2}%** | {} / {} | — |\n",
            self.scores.concrete_score_pct, concrete_killed, self.scores.evaluated_mutants,
        ));

        md.push_str("\n## Mutants\n\n");
        md.push_str("| Mutant | Classification | Concrete | Formal (TLA+) | Reason |\n");
        md.push_str("| --- | --- | --- | --- | --- |\n");
        for item in &self.mutants {
            let concrete_cell = match item.classification {
                MutantClassification::NotRun => "not run".to_string(),
                MutantClassification::Inconclusive => "inconclusive".to_string(),
                MutantClassification::Flaky => "flaky".to_string(),
                _ if item.concrete_killed => "killed".to_string(),
                _ => "passed".to_string(),
            };
            let is_advisory = item.runs.iter().any(|r| {
                r.formal
                    .as_ref()
                    .is_some_and(|f| f.mode == crate::spec::FormalMode::Advisory)
            });
            let formal_cell = match item.classification {
                MutantClassification::NotRun => "not run".to_string(),
                _ => match item.formal_status {
                    Some(status) => {
                        let base = match &item.formal_invariant {
                            Some(inv) => format!(
                                "{} (`{}`)",
                                formal_status_label(status),
                                md_code_inner(inv, 48)
                            ),
                            None => formal_status_label(status).to_string(),
                        };
                        if is_advisory {
                            format!("{base} (advisory)")
                        } else {
                            base
                        }
                    }
                    None if item.formal_killed => "killed".to_string(),
                    None => "—".to_string(),
                },
            };
            let reason_text = format_item_reason(item);
            md.push_str(&format!(
                "| `{}` | `{}` | {} | {} | {} |\n",
                md_code_inner(&item.name, 80),
                item.classification.as_str(),
                concrete_cell,
                formal_cell,
                md_prose(&reason_text, MAX_MD_CELL_CHARS),
            ));
        }

        md
    }
}

/// Serializes [`MutantSuiteOutput`] to pretty-printed JSON after passing every value
/// through the single-exit [`crate::redact::value`] pipeline.
pub fn serialize_redacted_json(output: &MutantSuiteOutput) -> Result<String> {
    let redacted = output.redacted();
    let val = serde_json::to_value(&redacted)
        .context("failed to convert MutantSuiteOutput to JSON value")?;
    let safe_val = redact::value(&val, &[]);
    serde_json::to_string_pretty(&safe_val)
        .context("failed to serialize redacted mutant_suite.json")
}

// -----------------------------------------------------------------------------
// Pre-validation (exit 3 before touching any slot, lock, or worktree)
// -----------------------------------------------------------------------------

/// Validates `--min-score` / `--min-formal-score` percentage bounds (`0.0..=100.0`).
pub fn validate_score_threshold(flag: &str, value: Option<f64>) -> Result<Option<f64>> {
    match value {
        None => Ok(None),
        Some(pct) if pct.is_finite() && (0.0..=100.0).contains(&pct) => Ok(Some(pct)),
        Some(pct) => bail!("{flag} must be a finite percentage in 0.0..=100.0, got {pct}"),
    }
}

/// Discovers and strictly pre-validates every `*.diff` file in `mutants_dir`
/// (non-recursive, sorted alphabetically by filename) against `policy` and `repo`.
///
/// Any invalid directory, empty patch set, escaping/broken symlink, or single patch
/// violating `MutantPolicy` causes the entire suite to be refused (exit `3`) before
/// any slot or worktree is touched.
pub fn discover_and_validate_mutants(
    mutants_dir: &Path,
    repo: &Path,
    policy: &MutantPolicy,
) -> Result<Vec<(String, ValidatedPatch)>> {
    let dir_meta = std::fs::metadata(mutants_dir).with_context(|| {
        format!(
            "mutants directory '{}' is not accessible",
            mutants_dir.display()
        )
    })?;
    if !dir_meta.is_dir() {
        bail!(
            "mutants path '{}' is not a directory",
            mutants_dir.display()
        );
    }
    let dir_canon = mutants_dir.canonicalize().with_context(|| {
        format!(
            "failed to canonicalize mutants directory '{}'",
            mutants_dir.display()
        )
    })?;

    let mut entries: Vec<PathBuf> = std::fs::read_dir(mutants_dir)
        .with_context(|| format!("failed to read mutants directory {}", mutants_dir.display()))?
        .collect::<std::io::Result<Vec<_>>>()
        .with_context(|| format!("failed to enumerate {}", mutants_dir.display()))?
        .into_iter()
        .map(|e| e.path())
        .collect();
    entries.sort_by(|a, b| a.file_name().cmp(&b.file_name()));

    let mut errors = Vec::new();
    let mut diff_files = Vec::new();

    for path in entries {
        let ext = path.extension().and_then(|e| e.to_str());
        if ext != Some("diff") {
            continue;
        }
        let sym_meta = match std::fs::symlink_metadata(&path) {
            Ok(m) => m,
            Err(e) => {
                errors.push(format!("{}: cannot inspect entry ({e})", path.display()));
                continue;
            }
        };
        if sym_meta.file_type().is_symlink() {
            match path.canonicalize() {
                Err(_) => {
                    errors.push(format!(
                        "{}: broken symlink in mutants directory",
                        path.display()
                    ));
                    continue;
                }
                Ok(real) if !real.starts_with(&dir_canon) => {
                    errors.push(format!(
                        "{}: symlink points outside mutants directory",
                        path.display()
                    ));
                    continue;
                }
                Ok(_) => {}
            }
        }
        let meta = match std::fs::metadata(&path) {
            Ok(m) => m,
            Err(e) => {
                errors.push(format!("{}: unreadable patch file ({e})", path.display()));
                continue;
            }
        };
        if !meta.is_file() {
            errors.push(format!(
                "{}: is not a readable regular file",
                path.display()
            ));
            continue;
        }
        diff_files.push(path);
    }

    if diff_files.is_empty() && errors.is_empty() {
        bail!(
            "no mutant patches (*.diff) found in '{}'",
            mutants_dir.display()
        );
    }

    let mut validated = Vec::with_capacity(diff_files.len());
    for file in diff_files {
        let name = file
            .file_name()
            .and_then(|n| n.to_str())
            .map(str::to_string)
            .unwrap_or_else(|| file.display().to_string());
        match mutant::read_and_validate_patch(&file, repo, policy) {
            Ok(patch) => validated.push((name, patch)),
            Err(err) => errors.push(format!("{name}: {err:#}")),
        }
    }

    if !errors.is_empty() {
        bail!(
            "mutant-suite refused ({} patch error(s)):\n  - {}",
            errors.len(),
            errors.join("\n  - ")
        );
    }

    Ok(validated)
}

/// Loads and validates either a single `.yaml` spec file or a directory of `*.yaml` specs.
fn load_target_specs(spec_target: &Path, workbench: &Workbench) -> Result<(Vec<LoadedSpec>, bool)> {
    let meta = std::fs::metadata(spec_target)
        .with_context(|| format!("spec target '{}' is not accessible", spec_target.display()))?;
    if meta.is_dir() {
        let (specs, _skipped) = suite::discover_and_validate_specs(spec_target, &workbench.config)?;
        Ok((specs, true))
    } else if meta.is_file() {
        let ext = spec_target.extension().and_then(|e| e.to_str());
        if ext != Some("yaml") {
            bail!(
                "spec target '{}' must be a .yaml spec file or a directory",
                spec_target.display()
            );
        }
        let spec = ReproductionSpec::load(spec_target)?;
        spec.validate_against_config(&workbench.config)?;
        let loaded = LoadedSpec {
            id: spec.id.clone(),
            file: spec_target.to_path_buf(),
            spec,
        };
        Ok((vec![loaded], false))
    } else {
        bail!(
            "spec target '{}' is neither a regular file nor a directory",
            spec_target.display()
        );
    }
}

// -----------------------------------------------------------------------------
// Signal inspection & classification
// -----------------------------------------------------------------------------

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

fn format_item_reason(item: &MutantSuiteItem) -> String {
    match item.classification {
        MutantClassification::KilledByBoth => {
            let mut parts = Vec::new();
            if let Some(c) = &item.concrete_reason {
                parts.push(format!("concrete: {c}"));
            }
            if let Some(f) = &item.formal_reason {
                parts.push(f.clone());
            }
            if parts.is_empty() {
                "killed by concrete assertions and TLA+ model".to_string()
            } else {
                parts.join("; ")
            }
        }
        MutantClassification::KilledByFormalOnly => item
            .formal_reason
            .clone()
            .unwrap_or_else(|| "killed by TLA+ formal model".to_string()),
        MutantClassification::KilledByConcreteOnly => item
            .concrete_reason
            .clone()
            .unwrap_or_else(|| "killed by concrete step assertion".to_string()),
        MutantClassification::Survived => item
            .reason
            .clone()
            .unwrap_or_else(|| "survived both concrete and formal checks".to_string()),
        MutantClassification::Flaky
        | MutantClassification::Inconclusive
        | MutantClassification::NotRun => item
            .reason
            .clone()
            .unwrap_or_else(|| item.classification.as_str().to_string()),
    }
}

fn md_prose(input: &str, max_chars: usize) -> String {
    let single_line = input.replace(['\r', '\n', '\t'], " ");
    let bounded = redact::text(&redact::marked(&single_line, max_chars), &[]);
    bounded.replace('|', "\\|")
}

fn md_code_inner(input: &str, max_chars: usize) -> String {
    let single_line = input.replace(['\r', '\n', '\t', '`'], " ");
    let bounded = redact::text(&redact::marked(&single_line, max_chars), &[]);
    bounded.replace('|', "\\|")
}

fn format_duration_ms(ms: u64) -> String {
    if ms < 1_000 {
        format!("{ms}ms")
    } else {
        format!("{:.2}s", (ms as f64) / 1_000.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::formal::{FormalDiagnostics, FormalReport};
    use crate::spec::FormalMode;
    use std::process::Command;

    fn make_signal(
        overall: Outcome,
        concrete: ChannelStatus,
        formal: ChannelStatus,
    ) -> SingleRunSignal {
        SingleRunSignal {
            overall,
            concrete,
            formal,
            concrete_reason: (concrete == ChannelStatus::Fail)
                .then(|| "'check': mismatch".to_string()),
            formal_reason: (formal == ChannelStatus::Fail)
                .then(|| "formal invariant: AvailableNeverNegative violated".to_string()),
            formal_status: match formal {
                ChannelStatus::Pass => Some(FormalStatus::Conforms),
                ChannelStatus::Fail => Some(FormalStatus::Invariant),
                ChannelStatus::Inconclusive => Some(FormalStatus::TraceError),
                ChannelStatus::NotApplicable => None,
            },
            formal_invariant: (formal == ChannelStatus::Fail)
                .then(|| "AvailableNeverNegative".to_string()),
        }
    }

    fn make_run_result(
        outcome: Outcome,
        summary: &str,
        steps_file: PathBuf,
        formal: Option<(FormalStatus, FormalMode)>,
        invariant_name: Option<&str>,
    ) -> RunResult {
        let formal_summary = formal.map(|(status, mode)| FormalSummary {
            status,
            mode,
            matched: 2,
            observations: 3,
            covered_actions: 2,
            total_actions: 4,
            report_path: PathBuf::from("/nonexistent/formal.json"),
        });
        let formal_report = formal.map(|(status, mode)| FormalReport {
            spec_path: "WalletLedger.tla".into(),
            cfg_path: None,
            mode,
            status,
            verdict_effect: verdict_effect_for(mode, status),
            message: format!("status {status:?}"),
            observations: 3,
            matched: 2,
            candidates: 1,
            declared_actions: vec!["OpenAndDebit".into(), "Approve".into()],
            covered_actions: vec!["OpenAndDebit".into()],
            behavior: Vec::new(),
            diagnostics: invariant_name.map(|inv| FormalDiagnostics {
                invariant_name: Some(inv.to_string()),
                ..FormalDiagnostics::default()
            }),
            trace_jsonl: Vec::new(),
        });
        RunResult {
            spec_id: "sample".into(),
            outcome,
            summary: summary.into(),
            evidence_dir: PathBuf::from("/nonexistent"),
            steps_dir: PathBuf::from("/nonexistent"),
            steps_file,
            duration_ms: 10,
            proofs: BTreeMap::new(),
            forged_ip: false,
            formal: formal_summary,
            replay: None,
            formal_report,
            observations: Vec::new(),
            secrets: Vec::new(),
        }
    }

    #[test]
    fn scores_formula_excludes_inconclusive_and_not_run() {
        use MutantClassification as C;
        let scores = MutantSuiteScores::from_classifications(&[
            C::KilledByBoth,
            C::KilledByFormalOnly,
            C::KilledByConcreteOnly,
            C::Survived,
            C::Inconclusive,
            C::NotRun,
        ]);
        assert_eq!(scores.total_mutants, 6);
        assert_eq!(scores.evaluated_mutants, 4);
        assert_eq!(scores.killed_by_both, 1);
        assert_eq!(scores.killed_by_formal_only, 1);
        assert_eq!(scores.killed_by_concrete_only, 1);
        assert_eq!(scores.survived, 1);
        assert_eq!(scores.flaky, 0);
        assert_eq!(scores.inconclusive, 1);
        assert_eq!(scores.not_run, 1);
        assert_eq!(scores.combined_score_pct, 75.0);
        assert_eq!(scores.concrete_score_pct, 50.0);
        assert_eq!(scores.formal_score_pct, 50.0);

        // Zero evaluated mutants yields 0.0% across all scores without NaN.
        let empty = MutantSuiteScores::from_classifications(&[C::Inconclusive, C::NotRun]);
        assert_eq!(empty.total_mutants, 2);
        assert_eq!(empty.evaluated_mutants, 0);
        assert_eq!(empty.combined_score_pct, 0.0);
        assert_eq!(empty.concrete_score_pct, 0.0);
        assert_eq!(empty.formal_score_pct, 0.0);

        // Flaky is included in evaluated_mutants denominator (not counted as killed).
        let with_flaky = MutantSuiteScores::from_classifications(&[
            C::KilledByBoth,
            C::KilledByFormalOnly,
            C::Flaky,
        ]);
        assert_eq!(with_flaky.evaluated_mutants, 3);
        assert_eq!(with_flaky.combined_score_pct, 66.67);
        assert_eq!(with_flaky.concrete_score_pct, 33.33);
        assert_eq!(with_flaky.formal_score_pct, 66.67);
    }

    #[test]
    fn classifies_all_five_mutant_categories_and_flaky_inconclusive() {
        use ChannelStatus as Ch;
        use MutantClassification as C;

        // 1. KilledByBoth
        assert_eq!(
            classify_mutant_runs(&[
                make_signal(Outcome::Fail, Ch::Fail, Ch::Fail),
                make_signal(Outcome::Fail, Ch::Fail, Ch::Fail),
            ]),
            C::KilledByBoth
        );

        // 2. KilledByFormalOnly
        assert_eq!(
            classify_mutant_runs(&[
                make_signal(Outcome::Fail, Ch::Pass, Ch::Fail),
                make_signal(Outcome::Fail, Ch::Pass, Ch::Fail),
            ]),
            C::KilledByFormalOnly
        );

        // 3. KilledByConcreteOnly (formal passed or not applicable)
        assert_eq!(
            classify_mutant_runs(&[
                make_signal(Outcome::Fail, Ch::Fail, Ch::Pass),
                make_signal(Outcome::Fail, Ch::Fail, Ch::Pass),
            ]),
            C::KilledByConcreteOnly
        );
        assert_eq!(
            classify_mutant_runs(&[
                make_signal(Outcome::Fail, Ch::Fail, Ch::NotApplicable),
                make_signal(Outcome::Fail, Ch::Fail, Ch::NotApplicable),
            ]),
            C::KilledByConcreteOnly
        );

        // 4. Survived
        assert_eq!(
            classify_mutant_runs(&[
                make_signal(Outcome::Pass, Ch::Pass, Ch::Pass),
                make_signal(Outcome::Pass, Ch::Pass, Ch::Pass),
            ]),
            C::Survived
        );

        // 5. Flaky (overall flips OR channel split flips between runs)
        assert_eq!(
            classify_mutant_runs(&[
                make_signal(Outcome::Fail, Ch::Pass, Ch::Fail),
                make_signal(Outcome::Pass, Ch::Pass, Ch::Pass),
            ]),
            C::Flaky
        );
        assert_eq!(
            classify_mutant_runs(&[
                make_signal(Outcome::Fail, Ch::Fail, Ch::Fail),
                make_signal(Outcome::Fail, Ch::Fail, Ch::Pass),
            ]),
            C::Flaky
        );

        // 6. Inconclusive (missing run, overall inconclusive, or formal trace-error/limit)
        assert_eq!(
            classify_mutant_runs(&[make_signal(Outcome::Fail, Ch::Fail, Ch::Fail)]),
            C::Inconclusive
        );
        assert_eq!(
            classify_mutant_runs(&[
                make_signal(Outcome::Inconclusive, Ch::Pass, Ch::Inconclusive),
                make_signal(Outcome::Inconclusive, Ch::Pass, Ch::Inconclusive),
            ]),
            C::Inconclusive
        );
        assert_eq!(
            classify_mutant_runs(&[
                make_signal(Outcome::Fail, Ch::Fail, Ch::Inconclusive),
                make_signal(Outcome::Fail, Ch::Fail, Ch::Inconclusive),
            ]),
            C::Inconclusive
        );
    }

    #[test]
    fn inspect_run_signal_distinguishes_concrete_vs_formal_with_and_without_steps_jsonl() {
        let dir = tempfile::tempdir().unwrap();

        // Case A: steps.jsonl all match + strict formal invariant -> concrete Pass, formal Fail.
        let steps_formal_only = dir.path().join("formal-only.jsonl");
        std::fs::write(
            &steps_formal_only,
            "{\"step\":1,\"type\":\"http\",\"name\":\"open\",\"role\":\"proof\",\"verdict\":\"match\",\"detail\":\"status 200\"}\n\
             {\"step\":2,\"type\":\"http\",\"name\":\"approve\",\"role\":\"proof\",\"verdict\":\"match\",\"detail\":\"status 200\"}\n",
        )
        .unwrap();
        let r_formal = make_run_result(
            Outcome::Fail,
            "formal invariant: AvailableNeverNegative violated",
            steps_formal_only,
            Some((FormalStatus::Invariant, FormalMode::Strict)),
            Some("AvailableNeverNegative"),
        );
        let sig_formal = inspect_run_signal(&r_formal);
        assert_eq!(sig_formal.concrete, ChannelStatus::Pass);
        assert_eq!(sig_formal.formal, ChannelStatus::Fail);
        assert_eq!(
            sig_formal.formal_invariant.as_deref(),
            Some("AvailableNeverNegative")
        );

        // Case B: steps.jsonl proof mismatch + strict formal mismatch -> both Fail!
        let steps_both = dir.path().join("both.jsonl");
        std::fs::write(
            &steps_both,
            "{\"step\":1,\"type\":\"http\",\"name\":\"open\",\"role\":\"proof\",\"verdict\":\"match\",\"detail\":\"status 200\"}\n\
             {\"step\":2,\"type\":\"http\",\"name\":\"approve\",\"role\":\"proof\",\"verdict\":\"mismatch\",\"detail\":\"expected approved\"}\n",
        )
        .unwrap();
        let r_both = make_run_result(
            Outcome::Fail,
            "'approve': expected approved",
            steps_both,
            Some((FormalStatus::Mismatch, FormalMode::Strict)),
            None,
        );
        let sig_both = inspect_run_signal(&r_both);
        assert_eq!(sig_both.concrete, ChannelStatus::Fail);
        assert_eq!(sig_both.formal, ChannelStatus::Fail);
        assert!(
            sig_both
                .concrete_reason
                .as_deref()
                .unwrap()
                .contains("expected approved")
        );

        // Case C: advisory formal mismatch NEVER counts as formal Fail.
        let r_advisory = make_run_result(
            Outcome::Pass,
            "'approve': status 200",
            PathBuf::from("/nonexistent/steps.jsonl"),
            Some((FormalStatus::Mismatch, FormalMode::Advisory)),
            None,
        );
        let sig_adv = inspect_run_signal(&r_advisory);
        assert_eq!(sig_adv.concrete, ChannelStatus::Pass);
        assert_eq!(sig_adv.formal, ChannelStatus::NotApplicable);

        // Case D: fallback without steps.jsonl recognizes formal-only failure with forged IP notice.
        let r_forged = make_run_result(
            Outcome::Fail,
            &format!("formal mismatch: bad transition\n{FORGED_IP_NOTICE}"),
            PathBuf::from("/nonexistent/steps.jsonl"),
            Some((FormalStatus::Mismatch, FormalMode::Strict)),
            None,
        );
        let sig_forged = inspect_run_signal(&r_forged);
        assert_eq!(sig_forged.concrete, ChannelStatus::Pass);
        assert_eq!(sig_forged.formal, ChannelStatus::Fail);

        // Case E: setup step mismatch in steps.jsonl is concrete Inconclusive, never Fail.
        let steps_setup = dir.path().join("setup.jsonl");
        std::fs::write(
            &steps_setup,
            "{\"step\":1,\"type\":\"http\",\"name\":\"login\",\"role\":\"setup\",\"verdict\":\"mismatch\",\"detail\":\"status 500\"}\n",
        )
        .unwrap();
        let r_setup = make_run_result(
            Outcome::Inconclusive,
            "setup 'login': status 500",
            steps_setup,
            None,
            None,
        );
        let sig_setup = inspect_run_signal(&r_setup);
        assert_eq!(sig_setup.concrete, ChannelStatus::Inconclusive);
        assert_eq!(sig_setup.formal, ChannelStatus::NotApplicable);
    }

    #[test]
    fn verdict_and_exit_code_gates() {
        use MutantClassification as C;
        use MutantSuiteVerdict as V;

        let mixed = MutantSuiteScores::from_classifications(&[
            C::KilledByBoth,
            C::KilledByFormalOnly,
            C::KilledByConcreteOnly,
            C::Survived,
        ]);
        assert_eq!(mixed.combined_score_pct, 75.0);
        assert_eq!(mixed.formal_score_pct, 50.0);

        // Omitted thresholds: any Survived fails (exit 1).
        let (v, fails) = evaluate_verdict(CleanStatus::Pass, &mixed, None, None);
        assert_eq!(v, V::Fail);
        assert_eq!(v.exit_code(), EXIT_FAIL);
        assert!(fails.is_empty());

        // Explicit thresholds satisfied -> Pass (exit 0) even with 1 Survived.
        let (v, fails) = evaluate_verdict(CleanStatus::Pass, &mixed, Some(75.0), Some(50.0));
        assert_eq!(v, V::Pass);
        assert_eq!(v.exit_code(), EXIT_OK);
        assert!(fails.is_empty());

        // --min-formal-score above 50.0 -> Fail (exit 1).
        let (v, fails) = evaluate_verdict(CleanStatus::Pass, &mixed, None, Some(50.1));
        assert_eq!(v, V::Fail);
        assert_eq!(v.exit_code(), EXIT_FAIL);
        assert_eq!(fails.len(), 1);
        assert!(fails[0].contains("--min-formal-score"));

        // --min-score above 75.0 -> Fail (exit 1).
        let (v, fails) = evaluate_verdict(CleanStatus::Pass, &mixed, Some(80.0), Some(50.0));
        assert_eq!(v, V::Fail);
        assert_eq!(v.exit_code(), EXIT_FAIL);
        assert_eq!(fails.len(), 1);
        assert!(fails[0].contains("--min-score"));

        // Exact rational precision: 2/3 (66.666...%) must NOT pass --min-score 66.67.
        let two_thirds = MutantSuiteScores::from_classifications(&[
            C::KilledByBoth,
            C::KilledByFormalOnly,
            C::Survived,
        ]);
        assert_eq!(two_thirds.combined_score_pct, 66.67);
        let (v, _) = evaluate_verdict(CleanStatus::Pass, &two_thirds, Some(66.67), None);
        assert_eq!(v, V::Fail);
        let (v, _) = evaluate_verdict(CleanStatus::Pass, &two_thirds, Some(66.66), None);
        assert_eq!(v, V::Pass);

        // All killed, no thresholds -> Pass (exit 0).
        let all_killed = MutantSuiteScores::from_classifications(&[
            C::KilledByBoth,
            C::KilledByFormalOnly,
            C::KilledByConcreteOnly,
        ]);
        let (v, _) = evaluate_verdict(CleanStatus::Pass, &all_killed, None, None);
        assert_eq!(v, V::Pass);
        assert_eq!(v.exit_code(), EXIT_OK);

        // Inconclusive / NotRun only (no failed gate or survived) -> exit 2.
        let with_not_run = MutantSuiteScores::from_classifications(&[C::KilledByBoth, C::NotRun]);
        let (v, _) = evaluate_verdict(CleanStatus::Pass, &with_not_run, None, None);
        assert_eq!(v, V::Inconclusive);
        assert_eq!(v.exit_code(), EXIT_INCONCLUSIVE);

        // Clean baseline failures short-circuit cleanly.
        let (v, _) = evaluate_verdict(CleanStatus::DoesNotPassClean, &all_killed, None, None);
        assert_eq!(v, V::DoesNotPassClean);
        assert_eq!(v.exit_code(), EXIT_FAIL);
        let (v, _) = evaluate_verdict(CleanStatus::Inconclusive, &all_killed, None, None);
        assert_eq!(v, V::Inconclusive);
        assert_eq!(v.exit_code(), EXIT_INCONCLUSIVE);

        // Multi-spec aggregation combines concrete + formal kills cleanly.
        assert_eq!(
            aggregate_mutant_classifications(&[C::KilledByConcreteOnly, C::KilledByFormalOnly]),
            C::KilledByBoth
        );
        assert_eq!(
            aggregate_mutant_classifications(&[C::Survived, C::KilledByFormalOnly]),
            C::KilledByFormalOnly
        );
        assert_eq!(
            aggregate_mutant_classifications(&[C::Survived, C::Survived]),
            C::Survived
        );
        assert_eq!(
            aggregate_mutant_classifications(&[C::KilledByFormalOnly, C::Inconclusive]),
            C::Inconclusive
        );
    }

    #[test]
    fn threshold_validation_rejects_out_of_range_and_non_finite() {
        assert_eq!(validate_score_threshold("--min-score", None).unwrap(), None);
        assert_eq!(
            validate_score_threshold("--min-score", Some(0.0)).unwrap(),
            Some(0.0)
        );
        assert_eq!(
            validate_score_threshold("--min-score", Some(100.0)).unwrap(),
            Some(100.0)
        );
        assert!(validate_score_threshold("--min-score", Some(-0.1)).is_err());
        assert!(validate_score_threshold("--min-score", Some(100.1)).is_err());
        assert!(validate_score_threshold("--min-formal-score", Some(f64::NAN)).is_err());
        assert!(validate_score_threshold("--min-formal-score", Some(f64::INFINITY)).is_err());
    }

    #[test]
    fn prevalidation_refuses_entire_dir_if_empty_or_any_patch_violates_policy() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("repo");
        std::fs::create_dir_all(repo.join("src")).unwrap();
        let git = |args: &[&str]| {
            let out = Command::new("git")
                .arg("-C")
                .arg(&repo)
                .args(args)
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "{}",
                String::from_utf8_lossy(&out.stderr)
            );
        };
        git(&["init", "-q"]);
        git(&["config", "core.autocrlf", "false"]);
        std::fs::write(repo.join("src/app.js"), "export const x = 1;\n").unwrap();
        git(&["add", "."]);
        git(&[
            "-c",
            "user.email=t@example.test",
            "-c",
            "user.name=t",
            "commit",
            "-q",
            "-m",
            "init",
        ]);

        let policy = MutantPolicy {
            allow_paths: vec!["src/".to_string()],
            ..MutantPolicy::default()
        };

        // Missing directory -> error.
        assert!(
            discover_and_validate_mutants(&dir.path().join("missing"), &repo, &policy).is_err()
        );

        // Empty directory -> error.
        let mutants_dir = dir.path().join("mutants");
        std::fs::create_dir_all(&mutants_dir).unwrap();
        std::fs::write(mutants_dir.join("README.md"), "not a diff").unwrap();
        let err = discover_and_validate_mutants(&mutants_dir, &repo, &policy).unwrap_err();
        assert!(err.to_string().contains("no mutant patches"), "{err:#}");

        // Valid patch + one policy-violating patch (touches package.json) -> whole dir refused!
        std::fs::write(
            mutants_dir.join("01-valid.diff"),
            "\
diff --git a/src/app.js b/src/app.js
--- a/src/app.js
+++ b/src/app.js
@@ -1 +1 @@
-export const x = 1;
+export const x = 2;
",
        )
        .unwrap();
        std::fs::write(
            mutants_dir.join("02-forbidden.diff"),
            "\
diff --git a/package.json b/package.json
--- a/package.json
+++ b/package.json
@@ -1 +1 @@
-{}
+{\"pwn\": true}
",
        )
        .unwrap();

        let err = discover_and_validate_mutants(&mutants_dir, &repo, &policy).unwrap_err();
        assert!(err.to_string().contains("02-forbidden.diff"), "{err:#}");

        // Remove forbidden patch and add forbidden pattern (`process.env`) -> still refused!
        std::fs::remove_file(mutants_dir.join("02-forbidden.diff")).unwrap();
        std::fs::write(
            mutants_dir.join("03-env.diff"),
            "\
diff --git a/src/app.js b/src/app.js
--- a/src/app.js
+++ b/src/app.js
@@ -1 +1 @@
-export const x = 1;
+export const x = process.env.SECRET;
",
        )
        .unwrap();
        let err = discover_and_validate_mutants(&mutants_dir, &repo, &policy).unwrap_err();
        assert!(err.to_string().contains("03-env.diff"), "{err:#}");

        // Remove offending patch -> remaining valid patch accepted!
        std::fs::remove_file(mutants_dir.join("03-env.diff")).unwrap();
        let ok = discover_and_validate_mutants(&mutants_dir, &repo, &policy).unwrap();
        assert_eq!(ok.len(), 1);
        assert_eq!(ok[0].0, "01-valid.diff");
    }

    #[test]
    fn json_and_markdown_redact_jwts_and_format_table() {
        let jwt = "eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxIn0.signature123";
        let scores = MutantSuiteScores::from_classifications(&[
            MutantClassification::KilledByFormalOnly,
            MutantClassification::Survived,
        ]);
        let output = MutantSuiteOutput {
            spec_id: "wallet-spec".into(),
            spec_ids: vec!["wallet-spec".into()],
            title: "Wallet".into(),
            spec_path: PathBuf::from("wallet.yaml"),
            mutants_dir: PathBuf::from("mutants"),
            out_dir: PathBuf::from("out"),
            sha: "abcdef1234567890".into(),
            has_formal: true,
            clean_status: CleanStatus::Pass,
            clean_reason: None,
            verdict: MutantSuiteVerdict::Pass,
            gate_failures: Vec::new(),
            min_score: Some(50.0),
            min_formal_score: Some(50.0),
            budget_min: None,
            scores,
            duration_ms: 1234,
            clean_runs: Vec::new(),
            mutants: vec![MutantSuiteItem {
                name: "01-formal.diff".into(),
                file: PathBuf::from("mutants/01-formal.diff"),
                hash: "112233445566".into(),
                files: vec!["apps/wallet/server.mjs".into()],
                classification: MutantClassification::KilledByFormalOnly,
                concrete_killed: false,
                formal_killed: true,
                concrete_reason: None,
                formal_status: Some(FormalStatus::Invariant),
                formal_invariant: Some("AvailableNeverNegative".into()),
                formal_reason: Some(format!("invariant violated with {jwt}")),
                reason: None,
                duration_ms: 500,
                evidence_dir: None,
                runs: Vec::new(),
            }],
            json_path: PathBuf::from("out/mutant_suite.json"),
            markdown_path: PathBuf::from("out/mutant_suite.md"),
        };

        let json_str = serialize_redacted_json(&output).unwrap();
        assert!(!json_str.contains(jwt), "{json_str}");
        assert!(json_str.contains("<redacted-jwt>"), "{json_str}");

        let md = output.redacted().render_markdown();
        assert!(!md.contains(jwt), "{md}");
        assert!(md.contains("<redacted-jwt>"), "{md}");
        assert!(md.contains("KilledByFormalOnly"), "{md}");
        assert!(md.contains("AvailableNeverNegative"), "{md}");
        assert!(md.contains("50.00%"), "{md}");
    }
}
