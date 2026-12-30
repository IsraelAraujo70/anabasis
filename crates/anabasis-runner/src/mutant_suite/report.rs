//! Report structures, redaction, JSON serialization, and Markdown rendering for
//! `anabasis mutant` with a folder.

use std::path::PathBuf;

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use crate::formal::FormalStatus;
use crate::pair::{PairRun, RunSide, short_sha_display};
use crate::redact;
use crate::runner::{FormalSummary, Outcome};

use super::score::{
    ChannelStatus, CleanStatus, MutantClassification, MutantSuiteScores, MutantSuiteVerdict,
    SingleRunSignal,
};

/// Maximum characters per Markdown table cell summary (applied via `redact::marked`).
const MAX_MD_CELL_CHARS: usize = 160;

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
    pub(super) fn from_pair_run(
        spec_id: &str,
        pair_run: &PairRun,
        signal: &SingleRunSignal,
    ) -> Self {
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

/// Complete redacted output of `anabasis mutant` with a folder, written to `mutant_suite.json`
/// and printed to stdout.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct MutantSuiteOutput {
    pub spec_id: String,
    pub spec_ids: Vec<String>,
    /// How many tests the file has, when `--name` left some out.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub out_of: Option<usize>,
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
            out_of: self.out_of,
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
        if let Some(all) = self.out_of {
            md.push_str(&format!(
                "- **Tests:** only {} of the {all} of the file were chosen (`--name`)\n",
                self.spec_ids.len()
            ));
        }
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
                            Some(inv) => {
                                format!("{} (`{}`)", status.as_str(), md_code_inner(inv, 48))
                            }
                            None => status.as_str().to_string(),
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
