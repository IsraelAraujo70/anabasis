//! Directory suite runner (`anabasis suite <DIR>`): pre-validates all `*.yaml`
//! specs before touching any service or slot, runs them concurrently across
//! available slots with a retry-once policy and optional time budget, copies
//! replays of non-passing specs safely (without following escaping symlinks),
//! aggregates TLA+ action coverage + minimal uncovered-action witnesses via
//! [`crate::formal::compute_model_coverage`], and writes redacted `suite.json`
//! and `suite.md`.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fs::File;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::cli::{EXIT_FAIL, EXIT_INCONCLUSIVE, EXIT_OK};
use crate::config::ProjectConfig;
use crate::containers::{self, RunningContainers};
use crate::formal::{
    self, FormalReport, FormalStatus, ModelCoverageReport, SuiteFormalRun, WitnessBudget,
    WitnessStatus,
};
use crate::lifecycle::{
    RunOnceOptions, SlotContext, SlotReservation, Workbench, create_unique_dir, utc_timestamp,
};
use crate::redact;
use crate::replay;
use crate::runner::{FORGED_IP_NOTICE, FormalSummary, Outcome, RunResult};
use crate::spec::{FormalSpec, ReproductionSpec};

/// Hard character ceiling for `suite.md` (below GitHub's 65,536-char comment limit).
pub const MAX_SUITE_MARKDOWN_CHARS: usize = 60_000;

/// Maximum file size copied for `replay.html` or `replay.md` (64 MiB).
const MAX_REPLAY_COPY_BYTES: u64 = 64 << 20;

/// Maximum file size read for `steps.jsonl` when extracting `failed_step` (64 MiB).
const MAX_STEPS_READ_BYTES: u64 = 64 << 20;

/// Zero-width space inserted to neutralize GitHub auto-links (`@user`, `#123`, `://`, `www.`).
const ZERO_WIDTH_SPACE: char = '\u{200B}';

static WWW_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)(www)\.").expect("static regex"));

/// Final verdict of one reproduction spec in a suite run (Contract Section 6.2).
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
pub enum SuiteStatus {
    Pass,
    /// Failed on both attempts.
    Fail,
    /// Failed on the first attempt and passed on retry.
    Flaky,
    /// Environment/setup error or unconfirmed single failure paired with inconclusive.
    Inconclusive,
    /// Time budget (`--budget-min`) expired before the spec started.
    NotRun,
}

impl SuiteStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            SuiteStatus::Pass => "Pass",
            SuiteStatus::Fail => "Fail",
            SuiteStatus::Flaky => "Flaky",
            SuiteStatus::Inconclusive => "Inconclusive",
            SuiteStatus::NotRun => "NotRun",
        }
    }
}

/// One discovered and pre-validated reproduction spec ready to run in a suite.
#[derive(Debug, Clone)]
pub struct LoadedSpec {
    pub id: String,
    pub file: PathBuf,
    pub spec: ReproductionSpec,
}

/// Result of one execution attempt of a spec inside the suite queue.
#[derive(Debug, Clone)]
pub struct Attempt {
    pub outcome: Outcome,
    pub summary: String,
    pub evidence_dir: Option<PathBuf>,
    pub steps_file: Option<PathBuf>,
    pub replay_html: Option<PathBuf>,
    pub formal: Option<FormalSummary>,
    pub formal_report: Option<FormalReport>,
}

impl Attempt {
    pub fn from_run_result(res: RunResult) -> Self {
        Self {
            outcome: res.outcome,
            summary: res.summary,
            evidence_dir: Some(res.evidence_dir),
            steps_file: Some(res.steps_file),
            replay_html: res.replay,
            formal: res.formal,
            formal_report: res.formal_report,
        }
    }

    pub fn inconclusive(summary: impl Into<String>) -> Self {
        Self {
            outcome: Outcome::Inconclusive,
            summary: redact::text(&summary.into(), &[]),
            evidence_dir: None,
            steps_file: None,
            replay_html: None,
            formal: None,
            formal_report: None,
        }
    }
}

/// Identifies where a non-passing spec stopped: either a concrete step mismatch/error
/// from `steps.jsonl` or a TLA+ formal conformance failure.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct FailedStep {
    /// `"step"` for a concrete step mismatch/error, or `"formal"` for a TLA+ failure.
    pub source: String,
    /// Step index (`0` for environment/lifecycle/fixture pre-steps, `1..=N` for spec steps,
    /// or `None` if a formal failure has no linked concrete step).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub index: Option<usize>,
    /// Concrete step name or formal invariant/spec name.
    pub name: String,
    /// Concrete step `type` (`"http"`, `"sql"`, `"lifecycle"`, ...) or formal status
    /// (`"mismatch"`, `"invariant"`, `"error"`, ...).
    pub kind: String,
    /// Redacted reason explaining why the step or formal check failed.
    pub reason: String,
    /// Raw redacted `steps.jsonl` line or failed formal observation (when available).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub evidence: Option<Value>,
}

impl FailedStep {
    pub fn redacted(&self) -> Self {
        Self {
            source: redact::text(&self.source, &[]),
            index: self.index,
            name: redact::text(&self.name, &[]),
            kind: redact::text(&self.kind, &[]),
            reason: redact::text(&self.reason, &[]),
            evidence: self.evidence.as_ref().map(|v| redact::value(v, &[])),
        }
    }
}

/// Result of one reproduction spec inside [`SuiteOutput`].
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct SuiteItem {
    pub id: String,
    pub title: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tags: Vec<String>,
    pub file: PathBuf,
    pub status: SuiteStatus,
    pub summary: String,
    /// Path to the cited attempt's `steps.jsonl` (or evidence directory).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub evidence: Option<PathBuf>,
    /// Relative path inside the suite output directory (`replays/<id>.html`) for
    /// non-passing specs whose replay was safely copied.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub replay: Option<String>,
    /// Step or formal check where a non-passing spec stopped.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failed_step: Option<FailedStep>,
    /// `true` when the spec declared `requires.forge_origin_ip: true`.
    pub forged_ip: bool,
    /// `true` when the first attempt was `Inconclusive` and the retry `Pass`ed.
    #[serde(default, skip_serializing_if = "is_false")]
    pub retried_after_inconclusive: bool,
    /// Non-fatal warning note (e.g. `retried_after_inconclusive: ...`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub warning: Option<String>,
    /// Compact formal conformance summary of the cited attempt (when formal ran).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub formal: Option<FormalSummary>,
    pub attempts: usize,
    pub duration_ms: u64,

    /// Internal: evidence directory of the cited attempt (for safe replay copy / step read).
    #[serde(skip)]
    pub(crate) attempt_evidence_dir: Option<PathBuf>,
    /// Internal: source `replay.html` path from the cited attempt.
    #[serde(skip)]
    pub(crate) attempt_replay_html: Option<PathBuf>,
    /// Internal: full redacted formal report from the cited attempt.
    #[serde(skip)]
    pub(crate) attempt_formal_report: Option<FormalReport>,
}

fn is_false(b: &bool) -> bool {
    !*b
}

impl SuiteItem {
    /// Returns a redacted copy of this item safe for `suite.json` and `suite.md`.
    pub fn redacted(&self) -> Self {
        Self {
            id: redact::text(&self.id, &[]),
            title: redact::text(&self.title, &[]),
            tags: self.tags.iter().map(|t| redact::text(t, &[])).collect(),
            file: self.file.clone(),
            status: self.status,
            summary: redact::text(&self.summary, &[]),
            evidence: self.evidence.clone(),
            replay: self.replay.as_deref().map(|r| redact::text(r, &[])),
            failed_step: self.failed_step.as_ref().map(FailedStep::redacted),
            forged_ip: self.forged_ip,
            retried_after_inconclusive: self.retried_after_inconclusive,
            warning: self.warning.as_deref().map(|w| redact::text(w, &[])),
            formal: self.formal.clone(),
            attempts: self.attempts,
            duration_ms: self.duration_ms,
            attempt_evidence_dir: self.attempt_evidence_dir.clone(),
            attempt_replay_html: self.attempt_replay_html.clone(),
            attempt_formal_report: self.attempt_formal_report.as_ref().map(|r| r.redacted(&[])),
        }
    }
}

/// Aggregated TLA+ model coverage entry serialized under `suite.json`'s `formal_coverage`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct FormalModelCoverage {
    /// Logical TLA+ spec reference declared in the suite specs (e.g. `WalletLedger.tla`).
    pub spec: String,
    /// Redacted [`ModelCoverageReport`] returned by [`formal::compute_model_coverage`].
    #[serde(flatten)]
    pub report: ModelCoverageReport,
}

impl FormalModelCoverage {
    pub fn redacted(&self) -> Self {
        Self {
            spec: redact::text(&self.spec, &[]),
            report: self.report.redacted(&[]),
        }
    }
}

/// Complete redacted output of `anabasis suite`, written to `suite.json` and stdout.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct SuiteOutput {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sha: Option<String>,
    pub dir: PathBuf,
    pub out_dir: PathBuf,
    pub parallel: u8,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub budget_min: Option<u64>,
    pub duration_ms: u64,
    pub total: usize,
    pub passed: usize,
    pub failed: usize,
    pub flaky: usize,
    pub inconclusive: usize,
    pub not_run: usize,
    /// Direct subdirectories containing `*.yaml` files that were skipped (suite is non-recursive).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub skipped_subdirs: Vec<PathBuf>,
    /// Spec IDs that declared `requires.forge_origin_ip: true`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub forged_ip_specs: Vec<String>,
    pub items: Vec<SuiteItem>,
    /// Aggregated TLA+ action coverage and minimal uncovered-action witnesses per model.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub formal_coverage: Vec<FormalModelCoverage>,
    /// Non-fatal warnings if a referenced TLA+ model could not be loaded for coverage.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub formal_coverage_warnings: Vec<String>,
}

impl SuiteOutput {
    /// Exit code per Contract Section 6.3:
    /// - `0`: all specs `Pass`
    /// - `1`: any `Fail` or `Flaky`
    /// - `2`: no `Fail`/`Flaky`, but any `Inconclusive` or `NotRun` (or empty suite)
    pub fn exit_code(&self) -> u8 {
        if self.failed + self.flaky > 0 {
            EXIT_FAIL
        } else if self.inconclusive + self.not_run > 0 || self.total == 0 {
            EXIT_INCONCLUSIVE
        } else {
            EXIT_OK
        }
    }

    /// Returns a fully redacted copy safe to write to `suite.json` and print to stdout.
    pub fn redacted(&self) -> Self {
        Self {
            sha: self.sha.as_deref().map(|s| redact::text(s, &[])),
            dir: self.dir.clone(),
            out_dir: self.out_dir.clone(),
            parallel: self.parallel,
            budget_min: self.budget_min,
            duration_ms: self.duration_ms,
            total: self.total,
            passed: self.passed,
            failed: self.failed,
            flaky: self.flaky,
            inconclusive: self.inconclusive,
            not_run: self.not_run,
            skipped_subdirs: self.skipped_subdirs.clone(),
            forged_ip_specs: self
                .forged_ip_specs
                .iter()
                .map(|id| redact::text(id, &[]))
                .collect(),
            items: self.items.iter().map(SuiteItem::redacted).collect(),
            formal_coverage: self
                .formal_coverage
                .iter()
                .map(FormalModelCoverage::redacted)
                .collect(),
            formal_coverage_warnings: self
                .formal_coverage_warnings
                .iter()
                .map(|w| redact::text(w, &[]))
                .collect(),
        }
    }

    /// Renders `suite.md`: scoreboard header, short summary table, failure/retry details
    /// with relative replay links, and TLA+ formal action coverage + minimal witnesses.
    ///
    /// All dynamic text is sanitized against Markdown/GitHub injection and redacted, and
    /// total output is capped at [`MAX_SUITE_MARKDOWN_CHARS`].
    pub fn render_markdown(&self) -> String {
        let target_ref = self.sha.as_deref().map(short_sha).unwrap_or("local");
        let retried_pass = self
            .items
            .iter()
            .filter(|i| i.status == SuiteStatus::Pass && i.retried_after_inconclusive)
            .count();

        let mut parts = Vec::new();
        for (count, label) in [
            (self.failed, "failed"),
            (self.flaky, "flaky"),
            (self.inconclusive, "inconclusive"),
            (self.not_run, "not run"),
            (retried_pass, "retried after inconclusive"),
        ] {
            if count > 0 {
                parts.push(format!("{count} {label}"));
            }
        }
        let breakdown = if parts.is_empty() {
            String::new()
        } else {
            format!(" ({})", parts.join(", "))
        };

        let mut md = format!(
            "# Anabasis Suite Report (`{}`)\n\nSuite on `{}`: **{} / {} passed**{} in {}.\n",
            md_code_inner(target_ref, 32),
            md_code_inner(target_ref, 32),
            self.passed,
            self.total,
            breakdown,
            format_duration_ms(self.duration_ms),
        );

        if !self.forged_ip_specs.is_empty() {
            let names: Vec<String> = self
                .forged_ip_specs
                .iter()
                .map(|id| md_inline_code(id, 80))
                .collect();
            md.push_str(&format!(
                "\n> **Notice:** {FORGED_IP_NOTICE} Specs: {}.\n",
                names.join(", ")
            ));
        }

        if !self.skipped_subdirs.is_empty() {
            let names: Vec<String> = self
                .skipped_subdirs
                .iter()
                .map(|p| md_path_code(p))
                .collect();
            md.push_str(&format!(
                "\n> **Note:** Subdirectories with `*.yaml` specs were not executed (suite is non-recursive): {}.\n",
                names.join(", ")
            ));
        }

        // Short summary table
        md.push_str("\n## Summary\n\n");
        md.push_str("| Spec | Verdict | Attempts | Duration | Formal | Replay |\n");
        md.push_str("| --- | --- | ---: | ---: | --- | --- |\n");
        for item in &self.items {
            let verdict_cell = if item.retried_after_inconclusive {
                "Pass (retried)".to_string()
            } else {
                item.status.as_str().to_string()
            };
            let formal_cell = match &item.formal {
                Some(f) => format!(
                    "{} ({}/{})",
                    formal_status_label(f.status),
                    f.matched,
                    f.observations
                ),
                None => "—".to_string(),
            };
            let replay_cell = match &item.replay {
                Some(rel) => format_replay_link(rel),
                None => "—".to_string(),
            };
            let forged_marker = if item.forged_ip { " (forged IP)" } else { "" };
            md.push_str(&format!(
                "| {}{} | {} | {} | {} | {} | {} |\n",
                md_inline_code(&item.id, 80),
                forged_marker,
                verdict_cell,
                item.attempts,
                format_duration_ms(item.duration_ms),
                md_prose(&formal_cell, 80),
                replay_cell,
            ));
        }

        // Detailed entries for non-passing specs and retried-after-inconclusive passes
        let notable: Vec<&SuiteItem> = self
            .items
            .iter()
            .filter(|i| i.status != SuiteStatus::Pass || i.retried_after_inconclusive)
            .collect();
        if !notable.is_empty() {
            md.push_str("\n## Findings & Warnings\n\n");
            for item in notable {
                let heading = match (item.status, item.retried_after_inconclusive) {
                    (SuiteStatus::Pass, true) => "Pass (retried after inconclusive)",
                    (status, _) => status.as_str(),
                };
                md.push_str(&format!("- **{heading}** {}", md_inline_code(&item.id, 80)));
                let primary_text = if item.status == SuiteStatus::Pass {
                    item.warning.as_deref().unwrap_or(&item.summary)
                } else {
                    &item.summary
                };
                if !primary_text.is_empty() {
                    md.push_str(&format!(": {}", md_prose(primary_text, 240)));
                }
                if let Some(failed) = &item.failed_step {
                    let loc = match failed.index {
                        Some(idx) => format!("step #{idx} '{}'", failed.name),
                        None => format!("'{}'", failed.name),
                    };
                    md.push_str(&format!(
                        " — Failed at {} ({}): {}",
                        md_prose(&loc, 120),
                        md_inline_code(&failed.kind, 40),
                        md_prose(&failed.reason, 200),
                    ));
                }
                if let Some(ev) = &item.evidence {
                    md.push_str(&format!(" Evidence: {}", md_path_code(ev)));
                }
                if let Some(rel) = &item.replay {
                    md.push_str(&format!(" Replay: {}", format_replay_link(rel)));
                }
                md.push('\n');
            }
        }

        // Formal TLA+ coverage and minimal witnesses
        if !self.formal_coverage.is_empty() || !self.formal_coverage_warnings.is_empty() {
            md.push_str("\n## Formal TLA+ Coverage\n");
            for cov in &self.formal_coverage {
                let rep = &cov.report;
                md.push_str(&format!(
                    "\n### {} — {}/{} actions covered ({:.1}%)\n\n",
                    md_inline_code(&cov.spec, 120),
                    rep.covered_actions.len(),
                    rep.total_actions,
                    rep.coverage_pct,
                ));

                if !rep.covered_actions.is_empty() {
                    md.push_str("| Covered Action | Executions | Specs |\n");
                    md.push_str("| --- | ---: | --- |\n");
                    for act in &rep.covered_actions {
                        let specs_str = act
                            .spec_ids
                            .iter()
                            .map(|id| md_inline_code(id, 60))
                            .collect::<Vec<_>>()
                            .join(", ");
                        md.push_str(&format!(
                            "| {} | {} | {} |\n",
                            md_inline_code(&act.action, 80),
                            act.executions,
                            specs_str,
                        ));
                    }
                }

                if !rep.uncovered_actions.is_empty() {
                    md.push_str("\n#### Uncovered Actions & Minimal Witnesses\n\n");
                    md.push_str(
                        "| Uncovered Action | Status | Minimal Witness (`Init -> ...`) |\n",
                    );
                    md.push_str("| --- | --- | --- |\n");
                    for gap in &rep.uncovered_actions {
                        let status_str = match gap.status {
                            WitnessStatus::Found => "witness found",
                            WitnessStatus::Unreachable => "unreachable",
                            WitnessStatus::UnreachableWithinBudget => "unreachable within budget",
                        };
                        let witness_cell = match (&gap.status, &gap.witness) {
                            (WitnessStatus::Found, Some(steps)) => {
                                md_inline_code(&format_witness_path(steps), 400)
                            }
                            (WitnessStatus::Unreachable, _) => {
                                format!("unreachable ({} states explored)", gap.states_explored)
                            }
                            (WitnessStatus::UnreachableWithinBudget, _) => format!(
                                "not reached within budget ({} states explored; max_states={}, max_depth={})",
                                gap.states_explored, rep.budget.max_states, rep.budget.max_depth
                            ),
                            _ => "—".to_string(),
                        };
                        md.push_str(&format!(
                            "| {} | {} | {} |\n",
                            md_inline_code(&gap.action, 80),
                            status_str,
                            witness_cell,
                        ));
                    }
                }
            }
            for warn in &self.formal_coverage_warnings {
                md.push_str(&format!(
                    "\n- **Coverage warning:** {}\n",
                    md_prose(warn, 240)
                ));
            }
        }

        // Single-exit redaction + hard character ceiling (guaranteed <= MAX_SUITE_MARKDOWN_CHARS).
        let capped = redact::text(&redact::marked(&md, MAX_SUITE_MARKDOWN_CHARS - 2), &[]);
        if capped.ends_with('\n') {
            capped
        } else {
            format!("{capped}\n")
        }
    }
}

/// Options controlling [`run_suite`].
#[derive(Debug, Clone, Default)]
pub struct SuiteOptions<'a> {
    pub sha: Option<&'a str>,
    pub parallel: u8,
    pub budget_min: Option<u64>,
    /// Optional exact duration override (used by tests to verify sub-minute deadlines).
    pub budget_override: Option<Duration>,
    pub out_dir: Option<&'a Path>,
    pub skip_formal: bool,
    /// Optional tag filter: specs must contain at least one of these tags.
    pub tags: &'a [String],
}

/// One valid spec entry emitted by `anabasis suite --list`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SuiteListEntry {
    pub id: String,
    pub title: String,
    pub tags: Vec<String>,
    pub file: PathBuf,
    pub has_formal: bool,
}

/// JSON output emitted by `anabasis suite --list`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SuiteListOutput {
    pub dir: PathBuf,
    pub total: usize,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tags_filter: Vec<String>,
    pub specs: Vec<SuiteListEntry>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub skipped_subdirs: Vec<PathBuf>,
}

impl SuiteListOutput {
    /// Renders a concise human-readable Markdown table of matched specs.
    pub fn render_table(&self) -> String {
        let mut out = String::from("| ID | Title | Tags | Formal |\n| --- | --- | --- | --- |\n");
        for spec in &self.specs {
            let tags_cell = if spec.tags.is_empty() {
                "—".to_string()
            } else {
                spec.tags.join(", ")
            };
            let formal_cell = if spec.has_formal { "yes" } else { "no" };
            out.push_str(&format!(
                "| `{}` | {} | {} | {} |\n",
                spec.id,
                md_prose(&spec.title, 120),
                md_prose(&tags_cell, 80),
                formal_cell,
            ));
        }
        out
    }
}

/// Filters pre-validated suite specs by `tags` (OR semantics: matches if spec carries
/// any requested tag). Rejects invalid tag syntax or empty match set (exit `3`).
pub fn filter_specs_by_tags(specs: Vec<LoadedSpec>, tags: &[String]) -> Result<Vec<LoadedSpec>> {
    if tags.is_empty() {
        return Ok(specs);
    }
    for tag in tags {
        if !crate::spec::is_valid_tag(tag) {
            bail!("--tag '{tag}': invalid tag (must match ^[a-z0-9][a-z0-9_-]{{0,63}}$)");
        }
    }
    let filtered: Vec<LoadedSpec> = specs
        .into_iter()
        .filter(|loaded| loaded.spec.tags.iter().any(|t| tags.contains(t)))
        .collect();
    if filtered.is_empty() {
        bail!(
            "no reproduction specs matched --tag filter [{}]",
            tags.join(", ")
        );
    }
    Ok(filtered)
}

/// Discovers, validates, and optionally tag-filters specs in `dir` without executing anything.
pub fn list_suite_specs(
    workbench: &Workbench,
    dir: &Path,
    tags: &[String],
) -> Result<SuiteListOutput> {
    let (all_specs, skipped_subdirs) = discover_and_validate_specs(dir, &workbench.config)?;
    let matched = filter_specs_by_tags(all_specs, tags)?;
    let specs: Vec<SuiteListEntry> = matched
        .into_iter()
        .map(|item| SuiteListEntry {
            id: redact::text(&item.id, &[]),
            title: redact::text(&item.spec.title, &[]),
            tags: item.spec.tags,
            file: item.file,
            has_formal: item.spec.formal.is_some(),
        })
        .collect();
    Ok(SuiteListOutput {
        dir: dir.to_path_buf(),
        total: specs.len(),
        tags_filter: tags.to_vec(),
        specs,
        skipped_subdirs,
    })
}

// -----------------------------------------------------------------------------
// Discovery & total pre-validation (refuses entire suite with exit 3 on any error)
// -----------------------------------------------------------------------------

/// Discovers and validates **every** `*.yaml` reproduction spec in `dir` (non-recursive,
/// sorted alphabetically by filename) before running anything.
///
/// Refuses the entire suite if:
/// - `dir` does not exist or is not a directory;
/// - `dir` contains no `*.yaml` files;
/// - any `.yml` file exists in `dir`;
/// - any broken symlink or symlink pointing outside `dir` exists in `dir`;
/// - any `*.yaml` entry is not a regular file;
/// - any spec fails parsing or `validate_against_config`;
/// - two specs declare the same `id`.
pub fn discover_and_validate_specs(
    dir: &Path,
    config: &ProjectConfig,
) -> Result<(Vec<LoadedSpec>, Vec<PathBuf>)> {
    let dir_meta = std::fs::metadata(dir)
        .with_context(|| format!("suite directory '{}' is not accessible", dir.display()))?;
    if !dir_meta.is_dir() {
        bail!("suite path '{}' is not a directory", dir.display());
    }
    let dir_canon = dir
        .canonicalize()
        .with_context(|| format!("failed to canonicalize suite directory '{}'", dir.display()))?;

    let entries = sorted_dir_entries(dir)?;
    let mut errors = Vec::new();
    let mut yaml_files = Vec::new();
    let mut skipped_subdirs = Vec::new();

    for path in entries {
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
                        "{}: broken symlink in suite directory",
                        path.display()
                    ));
                    continue;
                }
                Ok(real) if !real.starts_with(&dir_canon) => {
                    errors.push(format!(
                        "{}: symlink points outside suite directory",
                        path.display()
                    ));
                    continue;
                }
                Ok(_) => {}
            }
        }

        let ext = path.extension().and_then(|x| x.to_str());
        if ext.is_some_and(|e| e.eq_ignore_ascii_case("yml")) {
            errors.push(format!(
                "{}: extension must be .yaml (found .{})",
                path.display(),
                ext.unwrap_or("yml")
            ));
            continue;
        }

        if ext == Some("yaml") {
            let meta = match std::fs::metadata(&path) {
                Ok(m) => m,
                Err(e) => {
                    errors.push(format!("{}: unreadable spec file ({e})", path.display()));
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
            yaml_files.push(path);
            continue;
        }

        // Detect direct subdirectories that contain `*.yaml` specs so the report can warn
        // the reader that they were skipped (suite is non-recursive).
        if !sym_meta.file_type().is_symlink() && sym_meta.is_dir() {
            match subdir_has_yaml(&path) {
                Ok(true) => skipped_subdirs.push(path),
                Ok(false) => {}
                Err(e) => {
                    errors.push(format!(
                        "{}: failed to inspect subdirectory ({e:#})",
                        path.display()
                    ));
                }
            }
        }
    }

    if yaml_files.is_empty() && errors.is_empty() {
        bail!(
            "no reproduction specs (*.yaml) found in '{}'",
            dir.display()
        );
    }

    let mut by_id: BTreeMap<String, PathBuf> = BTreeMap::new();
    let mut loaded = Vec::with_capacity(yaml_files.len());
    for file in yaml_files {
        match ReproductionSpec::load(&file)
            .and_then(|spec| spec.validate_against_config(config).map(|()| spec))
        {
            Ok(spec) => {
                if let Some(prev) = by_id.insert(spec.id.clone(), file.clone()) {
                    errors.push(format!(
                        "duplicate spec id '{}' in {} and {}",
                        spec.id,
                        prev.display(),
                        file.display()
                    ));
                } else {
                    loaded.push(LoadedSpec {
                        id: spec.id.clone(),
                        file,
                        spec,
                    });
                }
            }
            Err(err) => {
                errors.push(format!("{}: {err:#}", file.display()));
            }
        }
    }

    if !errors.is_empty() {
        bail!("suite refused before execution:\n- {}", errors.join("\n- "));
    }

    Ok((loaded, skipped_subdirs))
}

fn sorted_dir_entries(dir: &Path) -> Result<Vec<PathBuf>> {
    let ctx = || format!("failed to read directory '{}'", dir.display());
    let mut paths = Vec::new();
    for entry in std::fs::read_dir(dir).with_context(ctx)? {
        paths.push(entry.with_context(ctx)?.path());
    }
    paths.sort_by(|a, b| a.file_name().cmp(&b.file_name()));
    Ok(paths)
}

fn subdir_has_yaml(subdir: &Path) -> Result<bool> {
    for entry in sorted_dir_entries(subdir)? {
        if entry.extension().is_some_and(|e| e == "yaml") {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Validates `--parallel` and `--sha` against the [`Workbench`] configuration before running.
pub fn validate_suite_params(workbench: &Workbench, opts: &SuiteOptions<'_>) -> Result<()> {
    if opts.parallel == 0 {
        bail!("--parallel must be at least 1");
    }
    if let Some(sha_ref) = opts.sha
        && workbench.repo.is_none()
    {
        bail!(
            "'anabasis suite --sha {sha_ref}' requires Level 2 configuration with 'repo' (or --repo)"
        );
    }
    if opts.parallel > 1 && workbench.config.slots.is_none() && workbench.config.lifecycle.is_none()
    {
        bail!(
            "--parallel {} requires Level 2 configuration with 'slots' or 'lifecycle' configured (Level 1 runs sequentially with --parallel 1)",
            opts.parallel
        );
    }
    if opts.parallel > workbench.slots {
        bail!(
            "--parallel ({}) cannot exceed available slots ({}); pass --slots or increase slots.default",
            opts.parallel,
            workbench.slots
        );
    }
    Ok(())
}

// -----------------------------------------------------------------------------
// Retry classification & parallel worker queue
// -----------------------------------------------------------------------------

/// Combines 0, 1, or 2 execution attempts into the Contract Section 6.2 suite verdict:
/// - `[]` -> `NotRun`
/// - `[Pass]` -> `Pass` (no retry)
/// - `[Fail, Fail]` -> `Fail` (cites attempt 1)
/// - `[Fail, Pass]` -> `Flaky` (cites attempt 0, the failure)
/// - `[Inconclusive, Inconclusive]` -> `Inconclusive` (cites attempt 1)
/// - `[Fail, Inconclusive]` -> `Inconclusive` (cites attempt 0, the failure)
/// - `[Inconclusive, Fail]` -> `Inconclusive` (cites attempt 1, the failure)
/// - `[Inconclusive, Pass]` -> `Pass` with `retried_after_inconclusive = true` and warning
pub fn classify_attempts(
    attempts: &[Attempt],
) -> (SuiteStatus, String, Option<usize>, bool, Option<String>) {
    let from_outcome = |o: Outcome| match o {
        Outcome::Pass => SuiteStatus::Pass,
        Outcome::Fail => SuiteStatus::Fail,
        Outcome::Inconclusive => SuiteStatus::Inconclusive,
    };

    let (first, second) = match attempts {
        [] => return (SuiteStatus::NotRun, String::new(), None, false, None),
        [only] => {
            return (
                from_outcome(only.outcome),
                only.summary.clone(),
                Some(0),
                false,
                None,
            );
        }
        [a, .., b] => (a, b),
    };

    match (first.outcome, second.outcome) {
        (Outcome::Fail, Outcome::Fail) | (Outcome::Inconclusive, Outcome::Inconclusive) => (
            from_outcome(second.outcome),
            second.summary.clone(),
            Some(1),
            false,
            None,
        ),
        (Outcome::Inconclusive, Outcome::Pass) => (
            SuiteStatus::Pass,
            second.summary.clone(),
            Some(1),
            true,
            Some(format!(
                "retried_after_inconclusive: first attempt was inconclusive: {}",
                first.summary
            )),
        ),
        (Outcome::Fail, Outcome::Pass) => (
            SuiteStatus::Flaky,
            format!(
                "failed on first attempt and passed on retry. First failure: {}",
                first.summary
            ),
            Some(0),
            false,
            None,
        ),
        (Outcome::Fail, Outcome::Inconclusive) => (
            SuiteStatus::Inconclusive,
            format!(
                "failed on first attempt ({}) and retry was inconclusive: {}",
                first.summary, second.summary
            ),
            Some(0),
            false,
            None,
        ),
        (Outcome::Inconclusive, Outcome::Fail) => (
            SuiteStatus::Inconclusive,
            format!(
                "first attempt was inconclusive ({}) and retry failed: {}",
                first.summary, second.summary
            ),
            Some(1),
            false,
            None,
        ),
        // Passing specs are not retried; if a caller passes two attempts starting with Pass,
        // preserve the second outcome cleanly.
        (Outcome::Pass, _) => (
            from_outcome(second.outcome),
            second.summary.clone(),
            Some(1),
            false,
            None,
        ),
    }
}

/// Executes `specs` concurrently across `parallel` worker threads using a shared queue.
///
/// - Passing specs execute once; failing/inconclusive specs retry once.
/// - Once `budget` elapses, no new spec starts and remaining specs are recorded as `NotRun`.
/// - Results are always returned in the exact original order of `specs`.
pub fn execute_queue<F>(
    specs: &[LoadedSpec],
    parallel: usize,
    budget: Option<Duration>,
    run_attempt: F,
) -> Vec<SuiteItem>
where
    F: Fn(&LoadedSpec) -> Attempt + Sync,
{
    execute_queue_with_state(
        specs,
        parallel,
        budget,
        || (),
        |_, loaded| run_attempt(loaded),
    )
}

/// Like [`execute_queue`], giving each worker thread its own RAII state created once
/// via `init_worker` and dropped when the worker exits (used for `scope: suite` containers).
pub fn execute_queue_with_state<S, Init, F>(
    specs: &[LoadedSpec],
    parallel: usize,
    budget: Option<Duration>,
    init_worker: Init,
    run_attempt: F,
) -> Vec<SuiteItem>
where
    Init: Fn() -> S + Sync,
    F: Fn(&mut S, &LoadedSpec) -> Attempt + Sync,
{
    let suite_start = Instant::now();
    let queue: Mutex<VecDeque<usize>> = Mutex::new((0..specs.len()).collect());
    let results: Mutex<Vec<Option<SuiteItem>>> = Mutex::new(vec![None; specs.len()]);
    let workers = parallel.max(1).min(specs.len().max(1));

    std::thread::scope(|scope| {
        for _ in 0..workers {
            scope.spawn(|| {
                let mut worker_state = init_worker();
                loop {
                    let next_idx = {
                        let mut q = queue.lock().unwrap_or_else(|e| e.into_inner());
                        q.pop_front()
                    };
                    let Some(idx) = next_idx else {
                        return;
                    };

                    let loaded = &specs[idx];
                    let t0 = Instant::now();
                    let mut attempts = Vec::new();
                    if budget.is_none_or(|limit| suite_start.elapsed() < limit) {
                        attempts.push(run_attempt(&mut worker_state, loaded));
                        if attempts[0].outcome != Outcome::Pass {
                            attempts.push(run_attempt(&mut worker_state, loaded));
                        }
                    }

                    let (status, summary, cited, retried_after_inconclusive, warning) =
                        classify_attempts(&attempts);
                    let cited_attempt = cited.and_then(|n| attempts.get(n));

                    let evidence = cited_attempt
                        .and_then(|a| a.steps_file.clone().or_else(|| a.evidence_dir.clone()));
                    let attempt_evidence_dir = cited_attempt.and_then(|a| a.evidence_dir.clone());
                    let attempt_replay_html = cited_attempt.and_then(|a| a.replay_html.clone());
                    let formal = cited_attempt.and_then(|a| a.formal.clone());
                    let attempt_formal_report = cited_attempt.and_then(|a| a.formal_report.clone());

                    let item = SuiteItem {
                        id: loaded.id.clone(),
                        title: loaded.spec.title.clone(),
                        tags: loaded.spec.tags.clone(),
                        file: loaded.file.clone(),
                        status,
                        summary,
                        evidence,
                        replay: None,
                        failed_step: None,
                        forged_ip: loaded.spec.requires.forge_origin_ip,
                        retried_after_inconclusive,
                        warning,
                        formal,
                        attempts: attempts.len(),
                        duration_ms: u64::try_from(t0.elapsed().as_millis()).unwrap_or(u64::MAX),
                        attempt_evidence_dir,
                        attempt_replay_html,
                        attempt_formal_report,
                    }
                    .redacted();

                    let mut slots = results.lock().unwrap_or_else(|e| e.into_inner());
                    slots[idx] = Some(item);
                }
            });
        }
    });

    results
        .into_inner()
        .unwrap_or_else(|e| e.into_inner())
        .into_iter()
        .flatten()
        .collect()
}

// -----------------------------------------------------------------------------
// Safe replay copying & `failed_step` extraction
// -----------------------------------------------------------------------------

/// Resolves a source artifact inside `evidence_dir` strictly without following
/// symlinks or escaping `evidence_dir`.
fn resolve_safe_source_file(
    evidence_dir: &Path,
    candidate: &Path,
    expected_name: &str,
    max_bytes: u64,
) -> Result<PathBuf> {
    if candidate.file_name().and_then(|s| s.to_str()) != Some(expected_name) {
        bail!(
            "refusing artifact '{}': expected filename '{expected_name}'",
            candidate.display()
        );
    }

    let base_sym = std::fs::symlink_metadata(evidence_dir).with_context(|| {
        format!(
            "failed to inspect evidence directory '{}'",
            evidence_dir.display()
        )
    })?;
    if base_sym.file_type().is_symlink() || !base_sym.is_dir() {
        bail!(
            "refusing evidence directory '{}': must be a non-symlink directory",
            evidence_dir.display()
        );
    }
    let base_canon = evidence_dir.canonicalize().with_context(|| {
        format!(
            "failed to canonicalize evidence directory '{}'",
            evidence_dir.display()
        )
    })?;

    let sym_meta = std::fs::symlink_metadata(candidate)
        .with_context(|| format!("failed to inspect artifact '{}'", candidate.display()))?;
    if sym_meta.file_type().is_symlink() {
        bail!(
            "refusing to read symlink artifact '{}' (symlink escape rejected)",
            candidate.display()
        );
    }
    if !sym_meta.is_file() {
        bail!(
            "refusing artifact '{}': not a regular file",
            candidate.display()
        );
    }
    if sym_meta.len() > max_bytes {
        bail!(
            "refusing artifact '{}': {} bytes exceeds limit of {max_bytes} bytes",
            candidate.display(),
            sym_meta.len()
        );
    }

    let real = candidate
        .canonicalize()
        .with_context(|| format!("failed to canonicalize artifact '{}'", candidate.display()))?;
    if !real.starts_with(&base_canon) {
        bail!(
            "refusing artifact '{}': resolves outside evidence directory '{}' (symlink escape rejected)",
            candidate.display(),
            evidence_dir.display()
        );
    }
    Ok(real)
}

/// Ensures `<out_dir>/replays` exists as a real non-symlink directory contained inside `out_dir`,
/// and that destination files are not pre-existing symlinks.
fn prepare_safe_replays_dir(out_dir: &Path) -> Result<PathBuf> {
    let out_canon = out_dir.canonicalize().with_context(|| {
        format!(
            "failed to canonicalize suite output directory '{}'",
            out_dir.display()
        )
    })?;
    let replays_dir = out_dir.join("replays");
    if replays_dir.exists() || std::fs::symlink_metadata(&replays_dir).is_ok() {
        let meta = std::fs::symlink_metadata(&replays_dir)?;
        if meta.file_type().is_symlink() || !meta.is_dir() {
            bail!(
                "refusing destination '{}': must be a non-symlink directory",
                replays_dir.display()
            );
        }
    } else {
        std::fs::create_dir(&replays_dir).with_context(|| {
            format!(
                "failed to create replays directory '{}'",
                replays_dir.display()
            )
        })?;
    }
    let replays_canon = replays_dir.canonicalize()?;
    if !replays_canon.starts_with(&out_canon) {
        bail!(
            "refusing destination '{}': resolves outside suite output directory",
            replays_dir.display()
        );
    }
    Ok(replays_dir)
}

fn ensure_destination_not_symlink(dest: &Path) -> Result<()> {
    match std::fs::symlink_metadata(dest) {
        Ok(meta) if meta.file_type().is_symlink() => {
            bail!(
                "refusing to overwrite symlink destination '{}'",
                dest.display()
            );
        }
        Ok(_) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e.into()),
    }
}

/// Extracts [`FailedStep`] for a non-passing item from its `steps.jsonl` (first line with
/// `verdict != "match"`) or, if all concrete steps matched, from its non-conforming
/// [`FormalReport`].
pub fn extract_failed_step(
    evidence_dir: Option<&Path>,
    steps_file: Option<&Path>,
    formal_report: Option<&FormalReport>,
) -> Option<FailedStep> {
    if let (Some(ev_dir), Some(steps_path)) = (evidence_dir, steps_file)
        && let Ok(safe_steps) =
            resolve_safe_source_file(ev_dir, steps_path, "steps.jsonl", MAX_STEPS_READ_BYTES)
        && let Ok(raw) = std::fs::read_to_string(&safe_steps)
    {
        for line in raw.lines() {
            let Ok(parsed) = serde_json::from_str::<Value>(line) else {
                continue;
            };
            let Some(verdict) = parsed.get("verdict").and_then(Value::as_str) else {
                continue;
            };
            if verdict != "match" {
                let index = parsed
                    .get("step")
                    .and_then(Value::as_u64)
                    .and_then(|n| usize::try_from(n).ok());
                let name = parsed
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or("unnamed step")
                    .to_string();
                let kind = parsed
                    .get("type")
                    .and_then(Value::as_str)
                    .unwrap_or("unknown")
                    .to_string();
                let reason = parsed
                    .get("detail")
                    .and_then(Value::as_str)
                    .unwrap_or(verdict)
                    .to_string();
                return Some(
                    FailedStep {
                        source: "step".to_string(),
                        index,
                        name,
                        kind,
                        reason,
                        evidence: Some(redact::value(&parsed, &[])),
                    }
                    .redacted(),
                );
            }
        }
    }

    if let Some(report) = formal_report
        && report.status != FormalStatus::Conforms
    {
        let diag = report.diagnostics.as_ref();
        let status_label = formal_status_label(report.status);
        let name = diag
            .and_then(|d| d.step_name.clone())
            .or_else(|| diag.and_then(|d| d.invariant_name.clone()))
            .unwrap_or_else(|| format!("formal:{status_label}"));
        return Some(
            FailedStep {
                source: "formal".to_string(),
                index: diag.and_then(|d| d.step_index),
                name,
                kind: status_label.to_string(),
                reason: report.message.clone(),
                evidence: diag.and_then(|d| d.failed_observation.clone()),
            }
            .redacted(),
        );
    }

    None
}

/// For every non-passing item (`Fail`, `Flaky`, `Inconclusive`), extracts `failed_step`
/// and safely copies `replay.html` + `replay.md` to `<out_dir>/replays/<id>.{html,md}`.
///
/// Passing (`Pass`) and unstarted (`NotRun`) items never copy replays or carry `failed_step`.
/// Symlinks or files escaping the evidence directory are rejected without losing suite results,
/// and partial copies are cleaned up immediately.
pub fn collect_failed_replays(out_dir: &Path, items: &mut [SuiteItem]) {
    for item in items.iter_mut() {
        if matches!(item.status, SuiteStatus::Pass | SuiteStatus::NotRun) {
            item.replay = None;
            item.failed_step = None;
            continue;
        }

        item.failed_step = extract_failed_step(
            item.attempt_evidence_dir.as_deref(),
            item.evidence.as_deref(),
            item.attempt_formal_report.as_ref(),
        );

        let (Some(ev_dir), Some(html_src)) = (
            item.attempt_evidence_dir.as_deref(),
            item.attempt_replay_html.as_deref(),
        ) else {
            continue;
        };

        if !is_safe_replay_id(&item.id) {
            item.replay = None;
            eprintln!(
                "anabasis: replay for '{}' was not copied: unsafe spec id for filename",
                redact::text(&item.id, &[])
            );
            continue;
        }

        let rel_html = format!("replays/{}.html", item.id);
        let dest_html = out_dir.join("replays").join(format!("{}.html", item.id));
        let dest_md = out_dir.join("replays").join(format!("{}.md", item.id));

        let copy_pair = || -> Result<()> {
            let safe_html = resolve_safe_source_file(
                ev_dir,
                html_src,
                replay::HTML_FILE,
                MAX_REPLAY_COPY_BYTES,
            )?;
            let md_src = html_src.with_file_name(replay::MARKDOWN_FILE);
            let safe_md = resolve_safe_source_file(
                ev_dir,
                &md_src,
                replay::MARKDOWN_FILE,
                MAX_REPLAY_COPY_BYTES,
            )?;

            prepare_safe_replays_dir(out_dir)?;
            ensure_destination_not_symlink(&dest_html)?;
            ensure_destination_not_symlink(&dest_md)?;

            std::fs::copy(&safe_html, &dest_html).with_context(|| {
                format!(
                    "failed to copy {} to {}",
                    safe_html.display(),
                    dest_html.display()
                )
            })?;
            std::fs::copy(&safe_md, &dest_md).with_context(|| {
                format!(
                    "failed to copy {} to {}",
                    safe_md.display(),
                    dest_md.display()
                )
            })?;
            Ok(())
        };

        match copy_pair() {
            Ok(()) => {
                item.replay = Some(rel_html);
            }
            Err(err) => {
                let _ = std::fs::remove_file(&dest_html);
                let _ = std::fs::remove_file(&dest_md);
                item.replay = None;
                eprintln!(
                    "anabasis: replay for '{}' was not copied: {}",
                    redact::text(&item.id, &[]),
                    redact::text(&format!("{err:#}"), &[])
                );
            }
        }
    }
}

// -----------------------------------------------------------------------------
// Formal TLA+ model coverage aggregation + minimal witnesses
// -----------------------------------------------------------------------------

/// Canonical grouping key for a TLA+ model configuration across specs in a suite.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct FormalModelKey {
    spec_key: String,
    cfg_key: Option<String>,
    specification: Option<String>,
    init: Option<String>,
    next: Option<String>,
    constants_json: String,
    invariants: Vec<String>,
    respect_constraints: bool,
}

struct FormalModelGroup {
    spec_label: String,
    representative: FormalSpec,
    runs: Vec<SuiteFormalRun>,
}

fn canonical_formal_key(
    formal: &FormalSpec,
    workbench: &Workbench,
    search_roots: &[PathBuf],
) -> FormalModelKey {
    let (spec_key, cfg_key) =
        match formal::resolve_formal_paths(formal, &workbench.config.formal, search_roots) {
            Ok(resolved) => {
                let sp = resolved
                    .spec_path
                    .canonicalize()
                    .unwrap_or(resolved.spec_path);
                let cp = resolved
                    .cfg_path
                    .map(|p| p.canonicalize().unwrap_or(p).display().to_string());
                (sp.display().to_string(), cp)
            }
            Err(_) => (formal.spec.clone(), formal.cfg.clone()),
        };

    let constants_json =
        serde_json::to_string(&formal.constants).unwrap_or_else(|_| "{}".to_string());
    let invariants: Vec<String> = formal
        .invariants
        .iter()
        .cloned()
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();

    FormalModelKey {
        spec_key,
        cfg_key,
        specification: formal.specification.clone(),
        init: formal.init.clone(),
        next: formal.next.clone(),
        constants_json,
        invariants,
        respect_constraints: formal.constraints.unwrap_or(true),
    }
}

fn build_suite_formal_search_roots(
    workbench: &Workbench,
    suite_dir: &Path,
    resolved_sha: Option<&str>,
) -> Vec<PathBuf> {
    let mut roots = Vec::new();
    let mut push_unique = |p: PathBuf| {
        if !p.as_os_str().is_empty() && !roots.iter().any(|existing| existing == &p) {
            roots.push(p);
        }
    };

    if let (Some(sha), Some(_)) = (resolved_sha, &workbench.repo) {
        for cand in workbench.clean_worktree_candidates(sha) {
            if cand.is_dir() {
                push_unique(cand);
                break;
            }
        }
    }
    if let Some(repo) = &workbench.repo
        && repo.is_dir()
    {
        push_unique(repo.clone());
    }
    push_unique(workbench.config_dir.clone());
    push_unique(suite_dir.to_path_buf());
    roots
}

/// Groups formal reports across all specs in the suite by canonical TLA+ model key
/// and calls [`formal::compute_model_coverage`] for each referenced model.
fn compute_suite_formal_coverage(
    workbench: &Workbench,
    suite_dir: &Path,
    resolved_sha: Option<&str>,
    specs: &[LoadedSpec],
    items: &[SuiteItem],
) -> (Vec<FormalModelCoverage>, Vec<String>) {
    let search_roots = build_suite_formal_search_roots(workbench, suite_dir, resolved_sha);
    let mut groups: BTreeMap<FormalModelKey, FormalModelGroup> = BTreeMap::new();

    for (loaded, item) in specs.iter().zip(items.iter()) {
        let Some(formal_spec) = &loaded.spec.formal else {
            continue;
        };
        let key = canonical_formal_key(formal_spec, workbench, &search_roots);
        let group = groups.entry(key).or_insert_with(|| FormalModelGroup {
            spec_label: formal_spec.spec.clone(),
            representative: formal_spec.clone(),
            runs: Vec::new(),
        });

        // Only passing specs contribute conforming formal behavior traces to action coverage.
        if item.status == SuiteStatus::Pass
            && let Some(report) = &item.attempt_formal_report
        {
            group.runs.push(SuiteFormalRun {
                spec_id: item.id.clone(),
                report: report.clone(),
            });
        }
    }

    let mut coverage = Vec::new();
    let mut warnings = Vec::new();

    for group in groups.into_values() {
        let budget = WitnessBudget {
            respect_constraints: group.representative.constraints.unwrap_or(true),
            ..WitnessBudget::default()
        };
        match formal::compute_model_coverage(
            &group.representative,
            &workbench.config.formal,
            &search_roots,
            &group.runs,
            budget,
        ) {
            Ok(report) => {
                coverage.push(
                    FormalModelCoverage {
                        spec: group.spec_label,
                        report,
                    }
                    .redacted(),
                );
            }
            Err(err) => {
                let msg = redact::text(
                    &format!(
                        "failed to compute formal coverage for '{}': {err}",
                        group.spec_label
                    ),
                    &[],
                );
                eprintln!("anabasis: {msg}");
                warnings.push(msg);
            }
        }
    }

    (coverage, warnings)
}

// -----------------------------------------------------------------------------
// Main suite orchestrator (`run_suite`)
// -----------------------------------------------------------------------------

/// Runs an entire reproduction suite from `dir`:
/// 1. Validates CLI/parallel/slot parameters and pre-validates EVERY `*.yaml` in `dir`
///    (returns `Err` -> exit `3` before touching services/slots).
/// 2. Resolves `--sha` (or `HEAD` when Level 2 `repo` is configured).
/// 3. Executes specs concurrently across up to `opts.parallel` slots with retry-once
///    and optional `--budget-min`.
/// 4. Copies replays for non-passing specs safely to `<out>/replays/<id>.{html,md}`.
/// 5. Aggregates TLA+ formal action coverage and minimal witnesses (unless `--no-formal`).
/// 6. Atomically writes redacted `suite.json` and `suite.md` into `<out>`.
pub fn run_suite(workbench: &Workbench, dir: &Path, opts: SuiteOptions<'_>) -> Result<SuiteOutput> {
    validate_suite_params(workbench, &opts)?;
    let (all_specs, skipped_subdirs) = discover_and_validate_specs(dir, &workbench.config)?;
    let specs = filter_specs_by_tags(all_specs, opts.tags)?;

    let resolved_sha: Option<String> = match opts.sha {
        Some(sha_ref) => Some(workbench.resolve_sha(sha_ref)?),
        None if workbench.repo.is_some() => Some(workbench.resolve_sha("HEAD")?),
        None => None,
    };

    let out_dir = match opts.out_dir {
        Some(custom) => {
            std::fs::create_dir_all(custom).with_context(|| {
                format!(
                    "failed to create suite output directory '{}'",
                    custom.display()
                )
            })?;
            custom.to_path_buf()
        }
        None => {
            let suffix = resolved_sha.as_deref().map(short_sha).unwrap_or("local");
            create_unique_dir(
                &workbench.workdir.join("suite"),
                &format!("{}-{suffix}", utc_timestamp()),
            )?
        }
    };

    let budget = opts.budget_override.or_else(|| {
        opts.budget_min
            .map(|m| Duration::from_secs(m.saturating_mul(60)))
    });

    let started = Instant::now();
    let sha_ref = resolved_sha.as_deref();
    let skip_formal = opts.skip_formal;
    let use_suite_containers = containers::has_suite_scoped_containers(&workbench.config);

    // Per-worker RAII state for `scope: suite` containers.
    // Field declaration order guarantees `suite_containers` drops (removing Docker containers)
    // BEFORE `reservation` drops (releasing the slot lock).
    struct SuiteWorkerState {
        initialized: bool,
        suite_containers: Option<RunningContainers>,
        startup_err: Option<String>,
        reservation: Option<Arc<SlotReservation>>,
    }

    impl SuiteWorkerState {
        fn ensure_started(&mut self, workbench: &Workbench, sha_ref: Option<&str>) {
            if self.initialized {
                return;
            }
            self.initialized = true;
            if workbench.config.is_level2() || sha_ref.is_some() {
                let sha = sha_ref.unwrap_or("");
                match workbench.reserve_slots(&[sha]) {
                    Ok(mut reserved) => {
                        if let Some(res) = reserved.pop() {
                            match RunningContainers::start_suite_containers(
                                &workbench.config,
                                &res.context,
                            ) {
                                Ok(running) => {
                                    self.suite_containers = Some(running);
                                    self.reservation = Some(res);
                                }
                                Err(err) => {
                                    self.startup_err = Some(format!("{err:#}"));
                                }
                            }
                        } else {
                            self.startup_err =
                                Some("failed to reserve slot for suite containers".to_string());
                        }
                    }
                    Err(err) => {
                        self.startup_err = Some(format!("{err:#}"));
                    }
                }
            } else {
                match SlotContext::new(
                    &workbench.config,
                    0,
                    "",
                    workbench.workdir.clone(),
                    workbench.config_dir.clone(),
                )
                .and_then(|ctx| RunningContainers::start_suite_containers(&workbench.config, &ctx))
                {
                    Ok(running) => {
                        self.suite_containers = Some(running);
                    }
                    Err(err) => {
                        self.startup_err = Some(format!("{err:#}"));
                    }
                }
            }
        }
    }

    let mut items = execute_queue_with_state(
        &specs,
        usize::from(opts.parallel),
        budget,
        || SuiteWorkerState {
            initialized: false,
            suite_containers: None,
            startup_err: None,
            reservation: None,
        },
        |state, loaded| {
            if use_suite_containers {
                state.ensure_started(workbench, sha_ref);
                if let Some(err) = &state.startup_err {
                    return Attempt::inconclusive(format!("suite containers startup: {err}"));
                }
            }

            let attempt_dir = match create_unique_dir(
                &workbench.evidence_root(),
                &format!("run-{}-{}", utc_timestamp(), loaded.id),
            ) {
                Ok(d) => d,
                Err(err) => {
                    return Attempt::inconclusive(format!(
                        "failed to create attempt evidence dir: {err:#}"
                    ));
                }
            };

            let spec_dir = loaded
                .file
                .parent()
                .filter(|p| !p.as_os_str().is_empty())
                .unwrap_or(dir);

            match workbench.run_once(
                &loaded.spec,
                RunOnceOptions {
                    sha: sha_ref,
                    reservation: state.reservation.as_deref(),
                    reused_containers: state.suite_containers.as_ref(),
                    out_dir: Some(&attempt_dir),
                    spec_dir: Some(spec_dir),
                    skip_formal,
                    generate_replay: true,
                    ..RunOnceOptions::default()
                },
            ) {
                Ok(result) => Attempt::from_run_result(result),
                Err(err) => Attempt::inconclusive(format!("run failed to start: {err:#}")),
            }
        },
    );

    collect_failed_replays(&out_dir, &mut items);

    let (formal_coverage, formal_coverage_warnings) = if skip_formal {
        (Vec::new(), Vec::new())
    } else {
        compute_suite_formal_coverage(workbench, dir, sha_ref, &specs, &items)
    };

    let output = build_suite_output(
        resolved_sha,
        dir.to_path_buf(),
        out_dir.clone(),
        opts.parallel,
        opts.budget_min,
        started.elapsed(),
        skipped_subdirs,
        items,
        formal_coverage,
        formal_coverage_warnings,
    )
    .redacted();

    write_suite_outputs(&out_dir, &output)?;
    Ok(output)
}

#[allow(clippy::too_many_arguments)]
pub fn build_suite_output(
    sha: Option<String>,
    dir: PathBuf,
    out_dir: PathBuf,
    parallel: u8,
    budget_min: Option<u64>,
    duration: Duration,
    skipped_subdirs: Vec<PathBuf>,
    items: Vec<SuiteItem>,
    formal_coverage: Vec<FormalModelCoverage>,
    formal_coverage_warnings: Vec<String>,
) -> SuiteOutput {
    let count = |s: SuiteStatus| items.iter().filter(|i| i.status == s).count();
    let forged_ip_specs: Vec<String> = items
        .iter()
        .filter(|i| i.forged_ip)
        .map(|i| i.id.clone())
        .collect();

    SuiteOutput {
        sha,
        dir,
        out_dir,
        parallel,
        budget_min,
        duration_ms: u64::try_from(duration.as_millis()).unwrap_or(u64::MAX),
        total: items.len(),
        passed: count(SuiteStatus::Pass),
        failed: count(SuiteStatus::Fail),
        flaky: count(SuiteStatus::Flaky),
        inconclusive: count(SuiteStatus::Inconclusive),
        not_run: count(SuiteStatus::NotRun),
        skipped_subdirs,
        forged_ip_specs,
        items,
        formal_coverage,
        formal_coverage_warnings,
    }
}

/// Serializes `output` through [`redact::value`] and atomically writes `suite.json` and
/// `suite.md` inside `out_dir`.
pub fn write_suite_outputs(out_dir: &Path, output: &SuiteOutput) -> Result<()> {
    let redacted = output.redacted();
    let redacted_json = serialize_redacted_json(&redacted)?;
    let markdown = redacted.render_markdown();

    let json_path = out_dir.join("suite.json");
    let md_path = out_dir.join("suite.md");
    ensure_destination_not_symlink(&json_path)?;
    ensure_destination_not_symlink(&md_path)?;

    write_atomic(&json_path, &format!("{redacted_json}\n"))?;
    write_atomic(&md_path, &markdown)?;
    Ok(())
}

fn is_safe_replay_id(id: &str) -> bool {
    !id.is_empty()
        && id != "."
        && id != ".."
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

/// Serializes [`SuiteOutput`] to pretty-printed JSON after passing the full JSON tree
/// through the single-exit [`redact::value`] pipeline.
pub fn serialize_redacted_json(output: &SuiteOutput) -> Result<String> {
    let raw = serde_json::to_value(output).context("failed to serialize suite output to JSON")?;
    let clean = redact::value(&raw, &[]);
    serde_json::to_string_pretty(&clean).context("failed to format suite.json")
}

fn write_atomic(path: &Path, content: &str) -> Result<()> {
    let mut tmp_name = path.file_name().unwrap_or_default().to_os_string();
    tmp_name.push(".tmp");
    let tmp_path = path.with_file_name(tmp_name);
    let mut tmp = File::create(&tmp_path)
        .with_context(|| format!("failed to create temp file '{}'", tmp_path.display()))?;
    tmp.write_all(content.as_bytes())
        .with_context(|| format!("failed to write temp file '{}'", tmp_path.display()))?;
    tmp.sync_all()
        .with_context(|| format!("failed to sync temp file '{}'", tmp_path.display()))?;
    drop(tmp);
    std::fs::rename(&tmp_path, path).with_context(|| {
        format!(
            "failed to replace '{}' from '{}'",
            path.display(),
            tmp_path.display()
        )
    })?;
    Ok(())
}

// -----------------------------------------------------------------------------
// Markdown formatting & sanitization helpers
// -----------------------------------------------------------------------------

fn formal_status_label(status: FormalStatus) -> &'static str {
    match status {
        FormalStatus::Conforms => "conforms",
        FormalStatus::Mismatch => "mismatch",
        FormalStatus::Invariant => "invariant",
        FormalStatus::Limit => "limit",
        FormalStatus::TraceError => "trace-error",
        FormalStatus::Assumption => "assumption",
        FormalStatus::Error => "error",
    }
}

fn short_sha(sha: &str) -> &str {
    let end = sha.len().min(7);
    if sha.is_char_boundary(end) {
        &sha[..end]
    } else {
        sha
    }
}

fn format_duration_ms(ms: u64) -> String {
    if ms < 1_000 {
        format!("{ms}ms")
    } else if ms < 60_000 {
        format!("{}.{}s", ms / 1_000, (ms % 1_000) / 100)
    } else {
        let total_s = ms / 1_000;
        let mins = total_s / 60;
        let secs = total_s % 60;
        format!("{mins}m {secs}s")
    }
}

fn format_witness_path(steps: &[crate::formal::WitnessStep]) -> String {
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
        .join(" -> ")
}

fn format_replay_link(rel: &str) -> String {
    let clean = redact::text(rel, &[]).replace(['\r', '\n', ')', '(', ']', '[', '`', '|'], "");
    format!("[`{clean}`]({clean})")
}

fn md_prose(text: &str, max: usize) -> String {
    let single_line = text.split_whitespace().collect::<Vec<_>>().join(" ");
    let bounded = redact::text(&redact::marked(&single_line, max), &[]);
    let no_scheme = bounded.replace("://", ":\u{200B}//");
    let no_www = WWW_RE.replace_all(&no_scheme, "$1\u{200B}.");

    let mut out = String::with_capacity(no_www.len());
    for c in no_www.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '@' | '#' => {
                out.push(c);
                out.push(ZERO_WIDTH_SPACE);
            }
            '|' => out.push('│'),
            '\\' | '`' | '*' | '_' | '[' | ']' | '~' => {
                out.push('\\');
                out.push(c);
            }
            c => out.push(c),
        }
    }
    out
}

fn md_code_inner(text: &str, max: usize) -> String {
    let single_line = text.split_whitespace().collect::<Vec<_>>().join(" ");
    let bounded = redact::text(&redact::marked(&single_line, max), &[]);
    bounded.replace('`', "'").replace('|', "│")
}

fn md_inline_code(text: &str, max: usize) -> String {
    format!("`{}`", md_code_inner(text, max))
}

fn md_path_code(path: &Path) -> String {
    let raw = path
        .display()
        .to_string()
        .replace(['\r', '\n', '`', '|'], " ");
    format!("`{}`", redact::text(&raw, &[]))
}

// -----------------------------------------------------------------------------
// Unit tests
// -----------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn level1_config() -> ProjectConfig {
        ProjectConfig::parse_str(
            r#"version: 2
services:
  api:
    url: http://127.0.0.1:3000
"#,
        )
        .unwrap()
    }

    fn level2_config(default_slots: u8, max_slots: u8) -> ProjectConfig {
        ProjectConfig::parse_str(&format!(
            r#"version: 2
services:
  api:
    port: 18080
slots:
  default: {default_slots}
  max: {max_slots}
lifecycle:
  up: "true"
  down: "true"
"#
        ))
        .unwrap()
    }

    fn make_spec_yaml(id: &str, forged_ip: bool) -> String {
        let header_block = if forged_ip {
            "    headers:\n      x-forwarded-for: \"192.0.2.1\"\n"
        } else {
            ""
        };
        format!(
            r#"id: {id}
title: Spec {id}
source: test
requires:
  forge_origin_ip: {forged_ip}
steps:
  - type: http
    name: check status
    service: api
    method: GET
    path: /health
{header_block}    expect:
      status: 200
"#
        )
    }

    fn loaded_specs(ids: &[&str]) -> Vec<LoadedSpec> {
        ids.iter()
            .map(|id| {
                let spec = ReproductionSpec::parse_str(&make_spec_yaml(id, false)).unwrap();
                LoadedSpec {
                    id: (*id).to_string(),
                    file: PathBuf::from(format!("{id}.yaml")),
                    spec,
                }
            })
            .collect()
    }

    fn attempt(outcome: Outcome, summary: &str) -> Attempt {
        Attempt {
            outcome,
            summary: summary.to_string(),
            evidence_dir: Some(PathBuf::from(format!("/ev/{summary}"))),
            steps_file: Some(PathBuf::from(format!("/ev/{summary}/steps.jsonl"))),
            replay_html: None,
            formal: None,
            formal_report: None,
        }
    }

    fn run_scripted(
        ids: &[&str],
        script: &[(&str, &[Outcome])],
        parallel: usize,
        budget: Option<Duration>,
    ) -> SuiteOutput {
        let specs = loaded_specs(ids);
        let counts: BTreeMap<String, AtomicUsize> = ids
            .iter()
            .map(|id| ((*id).to_string(), AtomicUsize::new(0)))
            .collect();
        let items = execute_queue(&specs, parallel, budget, |loaded| {
            let n = counts[&loaded.id].fetch_add(1, Ordering::SeqCst);
            let outcomes = script
                .iter()
                .find(|(id, _)| *id == loaded.id)
                .map(|(_, o)| *o)
                .unwrap();
            attempt(outcomes[n], &format!("{}-{}", loaded.id, n + 1))
        });
        build_suite_output(
            Some("0123456789abcdef0123456789abcdef01234567".into()),
            PathBuf::from("specs"),
            PathBuf::from("out"),
            parallel as u8,
            None,
            Duration::from_millis(1500),
            Vec::new(),
            items,
            Vec::new(),
            Vec::new(),
        )
    }

    #[test]
    fn retry_matrix_covers_all_combinations_and_exit_codes() {
        // 1. All Pass -> 1 attempt each, exit 0
        let all_pass = run_scripted(
            &["a", "b"],
            &[("a", &[Outcome::Pass]), ("b", &[Outcome::Pass])],
            2,
            None,
        );
        assert_eq!(
            (all_pass.total, all_pass.passed, all_pass.exit_code()),
            (2, 2, EXIT_OK)
        );
        assert!(all_pass.items.iter().all(|i| i.attempts == 1));

        // 2. Fail+Fail -> Fail, Fail+Pass -> Flaky (cites first failing attempt), exit 1
        let fail_and_flaky = run_scripted(
            &["f", "fl"],
            &[
                ("f", &[Outcome::Fail, Outcome::Fail]),
                ("fl", &[Outcome::Fail, Outcome::Pass]),
            ],
            1,
            None,
        );
        assert_eq!(fail_and_flaky.items[0].status, SuiteStatus::Fail);
        assert_eq!(fail_and_flaky.items[0].attempts, 2);
        assert_eq!(
            fail_and_flaky.items[0].evidence,
            Some(PathBuf::from("/ev/f-2/steps.jsonl"))
        );
        assert_eq!(fail_and_flaky.items[1].status, SuiteStatus::Flaky);
        assert_eq!(fail_and_flaky.items[1].attempts, 2);
        assert_eq!(
            fail_and_flaky.items[1].evidence,
            Some(PathBuf::from("/ev/fl-1/steps.jsonl"))
        );
        assert_eq!(
            (
                fail_and_flaky.failed,
                fail_and_flaky.flaky,
                fail_and_flaky.exit_code()
            ),
            (1, 1, EXIT_FAIL)
        );

        // 3. Inconclusive+Pass -> Pass with retried_after_inconclusive warning, exit 0 alone
        let retried = run_scripted(
            &["r"],
            &[("r", &[Outcome::Inconclusive, Outcome::Pass])],
            1,
            None,
        );
        assert_eq!(retried.items[0].status, SuiteStatus::Pass);
        assert!(retried.items[0].retried_after_inconclusive);
        assert!(
            retried.items[0]
                .warning
                .as_deref()
                .is_some_and(|w| w.contains("retried_after_inconclusive"))
        );
        assert_eq!(retried.exit_code(), EXIT_OK);
        let md = retried.render_markdown();
        assert!(md.contains("retried after inconclusive"), "{md}");
        assert!(md.contains("Pass (retried after inconclusive)"), "{md}");

        // 4. Fail+Inconclusive, Inconclusive+Fail, Inconclusive+Inconclusive -> Inconclusive, exit 2
        let inc = run_scripted(
            &["fi", "if", "ii"],
            &[
                ("fi", &[Outcome::Fail, Outcome::Inconclusive]),
                ("if", &[Outcome::Inconclusive, Outcome::Fail]),
                ("ii", &[Outcome::Inconclusive, Outcome::Inconclusive]),
            ],
            1,
            None,
        );
        for item in &inc.items {
            assert_eq!(item.status, SuiteStatus::Inconclusive, "{}", item.id);
        }
        assert_eq!(
            inc.items[0].evidence,
            Some(PathBuf::from("/ev/fi-1/steps.jsonl"))
        );
        assert_eq!(
            inc.items[1].evidence,
            Some(PathBuf::from("/ev/if-2/steps.jsonl"))
        );
        assert_eq!(
            inc.items[2].evidence,
            Some(PathBuf::from("/ev/ii-2/steps.jsonl"))
        );
        assert_eq!(inc.exit_code(), EXIT_INCONCLUSIVE);

        // 5. Fail/Flaky wins over Inconclusive/NotRun -> exit 1
        let mixed = run_scripted(
            &["fl", "ii"],
            &[
                ("fl", &[Outcome::Fail, Outcome::Pass]),
                ("ii", &[Outcome::Inconclusive, Outcome::Inconclusive]),
            ],
            1,
            None,
        );
        assert_eq!(mixed.exit_code(), EXIT_FAIL);

        // 6. Empty output -> exit 2
        let empty = build_suite_output(
            None,
            PathBuf::from("specs"),
            PathBuf::from("out"),
            1,
            None,
            Duration::ZERO,
            Vec::new(),
            Vec::new(),
            Vec::new(),
            Vec::new(),
        );
        assert_eq!(empty.exit_code(), EXIT_INCONCLUSIVE);
    }

    #[test]
    fn budget_marks_unstarted_specs_not_run_with_exit_2() {
        let ran = AtomicUsize::new(0);
        let specs = loaded_specs(&["a", "b", "c"]);
        let items = execute_queue(&specs, 1, Some(Duration::ZERO), |_| {
            ran.fetch_add(1, Ordering::SeqCst);
            attempt(Outcome::Pass, "ok")
        });
        let out = build_suite_output(
            None,
            PathBuf::from("specs"),
            PathBuf::from("out"),
            1,
            Some(0),
            Duration::ZERO,
            Vec::new(),
            items,
            Vec::new(),
            Vec::new(),
        );
        assert_eq!(ran.load(Ordering::SeqCst), 0);
        assert_eq!(
            (out.not_run, out.passed, out.exit_code()),
            (3, 0, EXIT_INCONCLUSIVE)
        );

        // Budget expiring mid-suite runs first spec and leaves the rest NotRun.
        let items_mid = execute_queue(&specs, 1, Some(Duration::from_millis(30)), |_| {
            std::thread::sleep(Duration::from_millis(45));
            attempt(Outcome::Pass, "ok")
        });
        assert_eq!(items_mid[0].status, SuiteStatus::Pass);
        assert_eq!(items_mid[1].status, SuiteStatus::NotRun);
        assert_eq!(items_mid[2].status, SuiteStatus::NotRun);
    }

    #[test]
    fn parallel_execution_preserves_directory_order() {
        let ids = ["a", "b", "c", "d", "e", "f"];
        let specs = loaded_specs(&ids);
        let items = execute_queue(&specs, 6, None, |loaded| {
            let pos = ids.iter().position(|id| *id == loaded.id).unwrap() as u64;
            std::thread::sleep(Duration::from_millis(15 * (6 - pos)));
            attempt(Outcome::Pass, &loaded.id)
        });
        let returned: Vec<&str> = items.iter().map(|i| i.id.as_str()).collect();
        assert_eq!(returned, ids);
    }

    #[test]
    fn pre_validation_refuses_empty_yml_duplicate_id_invalid_spec_and_symlinks() {
        let cfg = level1_config();

        // Missing directory
        let missing = tempfile::tempdir().unwrap();
        let err = discover_and_validate_specs(&missing.path().join("nope"), &cfg).unwrap_err();
        assert!(err.to_string().contains("not accessible"), "{err:#}");

        // Empty directory
        let empty = tempfile::tempdir().unwrap();
        let err = discover_and_validate_specs(empty.path(), &cfg).unwrap_err();
        assert!(err.to_string().contains("no reproduction specs"), "{err:#}");

        // `.yml` file refused
        let yml_dir = tempfile::tempdir().unwrap();
        std::fs::write(yml_dir.path().join("a.yaml"), make_spec_yaml("a", false)).unwrap();
        std::fs::write(yml_dir.path().join("b.yml"), make_spec_yaml("b", false)).unwrap();
        let err = discover_and_validate_specs(yml_dir.path(), &cfg).unwrap_err();
        assert!(
            err.to_string().contains("extension must be .yaml"),
            "{err:#}"
        );

        // Duplicate `id` refused
        let dup_dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dup_dir.path().join("01.yaml"),
            make_spec_yaml("same-id", false),
        )
        .unwrap();
        std::fs::write(
            dup_dir.path().join("02.yaml"),
            make_spec_yaml("same-id", false),
        )
        .unwrap();
        let err = discover_and_validate_specs(dup_dir.path(), &cfg).unwrap_err();
        assert!(
            err.to_string().contains("duplicate spec id 'same-id'"),
            "{err:#}"
        );

        // Spec referencing unknown service refused against ProjectConfig
        let bad_svc_dir = tempfile::tempdir().unwrap();
        std::fs::write(
            bad_svc_dir.path().join("bad.yaml"),
            r#"id: bad-svc
title: Unknown service
source: test
steps:
  - type: http
    name: call unknown
    service: ghost-api
    method: GET
    path: /
    expect:
      status: 200
"#,
        )
        .unwrap();
        let err = discover_and_validate_specs(bad_svc_dir.path(), &cfg).unwrap_err();
        assert!(err.to_string().contains("ghost-api"), "{err:#}");

        // Subdirectory with yaml is skipped (not an error) and reported
        let sub_dir = tempfile::tempdir().unwrap();
        std::fs::write(sub_dir.path().join("ok.yaml"), make_spec_yaml("ok", false)).unwrap();
        std::fs::create_dir_all(sub_dir.path().join("nested")).unwrap();
        std::fs::write(
            sub_dir.path().join("nested/sub.yaml"),
            make_spec_yaml("sub", false),
        )
        .unwrap();
        let (loaded, skipped) = discover_and_validate_specs(sub_dir.path(), &cfg).unwrap();
        assert_eq!(loaded.len(), 1);
        assert_eq!(skipped.len(), 1);
        assert!(skipped[0].ends_with("nested"));
    }

    #[cfg(unix)]
    #[test]
    fn pre_validation_refuses_broken_and_escaping_symlinks() {
        use std::os::unix::fs::symlink;
        let cfg = level1_config();

        // Broken symlink
        let dir1 = tempfile::tempdir().unwrap();
        std::fs::write(dir1.path().join("ok.yaml"), make_spec_yaml("ok", false)).unwrap();
        symlink(
            dir1.path().join("does-not-exist.yaml"),
            dir1.path().join("broken.yaml"),
        )
        .unwrap();
        let err = discover_and_validate_specs(dir1.path(), &cfg).unwrap_err();
        assert!(err.to_string().contains("broken symlink"), "{err:#}");

        // Symlink escaping suite directory
        let outside = tempfile::tempdir().unwrap();
        let ext_file = outside.path().join("ext.yaml");
        std::fs::write(&ext_file, make_spec_yaml("ext", false)).unwrap();

        let dir2 = tempfile::tempdir().unwrap();
        std::fs::write(dir2.path().join("ok.yaml"), make_spec_yaml("ok", false)).unwrap();
        symlink(&ext_file, dir2.path().join("escape.yaml")).unwrap();
        let err = discover_and_validate_specs(dir2.path(), &cfg).unwrap_err();
        assert!(
            err.to_string().contains("points outside suite directory"),
            "{err:#}"
        );
    }

    #[test]
    fn validates_parallel_against_level1_and_slots() {
        let dir = tempfile::tempdir().unwrap();

        let wb_l1 = Workbench::from_config(
            level1_config(),
            dir.path().to_path_buf(),
            None,
            None,
            Some(4),
        )
        .unwrap();
        assert!(
            validate_suite_params(
                &wb_l1,
                &SuiteOptions {
                    parallel: 0,
                    ..Default::default()
                }
            )
            .is_err()
        );
        let err_l1 = validate_suite_params(
            &wb_l1,
            &SuiteOptions {
                parallel: 2,
                ..Default::default()
            },
        )
        .unwrap_err();
        assert!(err_l1.to_string().contains("Level 2"), "{err_l1:#}");
        assert!(
            validate_suite_params(
                &wb_l1,
                &SuiteOptions {
                    parallel: 1,
                    ..Default::default()
                }
            )
            .is_ok()
        );

        let wb_l2 = Workbench::from_config(
            level2_config(2, 4),
            dir.path().to_path_buf(),
            None,
            None,
            None,
        )
        .unwrap();
        let err_slots = validate_suite_params(
            &wb_l2,
            &SuiteOptions {
                parallel: 3,
                ..Default::default()
            },
        )
        .unwrap_err();
        assert!(
            err_slots
                .to_string()
                .contains("cannot exceed available slots"),
            "{err_slots:#}"
        );
        assert!(
            validate_suite_params(
                &wb_l2,
                &SuiteOptions {
                    parallel: 2,
                    ..Default::default()
                }
            )
            .is_ok()
        );
    }

    #[test]
    fn collect_failed_replays_copies_non_passing_and_skips_pass_and_partial() {
        let work = tempfile::tempdir().unwrap();
        let out = tempfile::tempdir().unwrap();

        let make_ev = |id: &str, with_md: bool| {
            let ev = work.path().join(id);
            std::fs::create_dir_all(&ev).unwrap();
            std::fs::write(ev.join("replay.html"), format!("html-{id}")).unwrap();
            if with_md {
                std::fs::write(ev.join("replay.md"), format!("md-{id}")).unwrap();
            }
            let steps = ev.join("steps.jsonl");
            let lines = [
                json!({"step": 1, "type": "http", "name": "setup", "role": "setup", "verdict": "match", "detail": "ok"}),
                json!({"step": 2, "type": "http", "name": "assert 404", "role": "proof", "verdict": "mismatch", "detail": "expected 404, got 200"}),
            ];
            std::fs::write(
                &steps,
                lines.iter().map(|l| format!("{l}\n")).collect::<String>(),
            )
            .unwrap();
            (ev.clone(), steps, ev.join("replay.html"))
        };

        let (ev_pass, steps_pass, html_pass) = make_ev("ok", true);
        let (ev_fail, steps_fail, html_fail) = make_ev("fail", true);
        let (ev_nomd, steps_nomd, html_nomd) = make_ev("no-md", false);

        let mut items = vec![
            SuiteItem {
                id: "ok".into(),
                title: "ok".into(),
                tags: Vec::new(),
                file: PathBuf::from("ok.yaml"),
                status: SuiteStatus::Pass,
                summary: "ok".into(),
                evidence: Some(steps_pass),
                replay: None,
                failed_step: None,
                forged_ip: false,
                retried_after_inconclusive: false,
                warning: None,
                formal: None,
                attempts: 1,
                duration_ms: 10,
                attempt_evidence_dir: Some(ev_pass),
                attempt_replay_html: Some(html_pass),
                attempt_formal_report: None,
            },
            SuiteItem {
                id: "fail".into(),
                title: "fail".into(),
                tags: Vec::new(),
                file: PathBuf::from("fail.yaml"),
                status: SuiteStatus::Fail,
                summary: "expected 404".into(),
                evidence: Some(steps_fail),
                replay: None,
                failed_step: None,
                forged_ip: false,
                retried_after_inconclusive: false,
                warning: None,
                formal: None,
                attempts: 2,
                duration_ms: 20,
                attempt_evidence_dir: Some(ev_fail),
                attempt_replay_html: Some(html_fail),
                attempt_formal_report: None,
            },
            SuiteItem {
                id: "no-md".into(),
                title: "no-md".into(),
                tags: Vec::new(),
                file: PathBuf::from("no-md.yaml"),
                status: SuiteStatus::Fail,
                summary: "missing md".into(),
                evidence: Some(steps_nomd),
                replay: None,
                failed_step: None,
                forged_ip: false,
                retried_after_inconclusive: false,
                warning: None,
                formal: None,
                attempts: 2,
                duration_ms: 20,
                attempt_evidence_dir: Some(ev_nomd),
                attempt_replay_html: Some(html_nomd),
                attempt_formal_report: None,
            },
        ];

        collect_failed_replays(out.path(), &mut items);

        // Pass never copies replay or sets failed_step
        assert_eq!(items[0].replay, None);
        assert_eq!(items[0].failed_step, None);
        assert!(!out.path().join("replays/ok.html").exists());

        // Fail copies both html & md and populates failed_step
        assert_eq!(items[1].replay.as_deref(), Some("replays/fail.html"));
        assert_eq!(
            std::fs::read_to_string(out.path().join("replays/fail.html")).unwrap(),
            "html-fail"
        );
        assert_eq!(
            std::fs::read_to_string(out.path().join("replays/fail.md")).unwrap(),
            "md-fail"
        );
        let fs = items[1].failed_step.as_ref().unwrap();
        assert_eq!(fs.source, "step");
        assert_eq!(fs.index, Some(2));
        assert_eq!(fs.name, "assert 404");
        assert_eq!(fs.reason, "expected 404, got 200");

        // Partial copy (missing replay.md) cleans up html and leaves replay = None
        assert_eq!(items[2].replay, None);
        assert!(!out.path().join("replays/no-md.html").exists());
    }

    #[cfg(unix)]
    #[test]
    fn collect_failed_replays_refuses_symlinks_escaping_evidence() {
        use std::os::unix::fs::symlink;

        let outside = tempfile::tempdir().unwrap();
        let secret_file = outside.path().join("secret.txt");
        std::fs::write(&secret_file, "TOP_SECRET_DATA").unwrap();

        let ev = tempfile::tempdir().unwrap();
        symlink(&secret_file, ev.path().join("replay.html")).unwrap();
        std::fs::write(ev.path().join("replay.md"), "md").unwrap();

        let out = tempfile::tempdir().unwrap();
        let mut items = vec![SuiteItem {
            id: "sym".into(),
            title: "sym".into(),
            tags: Vec::new(),
            file: PathBuf::from("sym.yaml"),
            status: SuiteStatus::Fail,
            summary: "boom".into(),
            evidence: None,
            replay: None,
            failed_step: None,
            forged_ip: false,
            retried_after_inconclusive: false,
            warning: None,
            formal: None,
            attempts: 2,
            duration_ms: 10,
            attempt_evidence_dir: Some(ev.path().to_path_buf()),
            attempt_replay_html: Some(ev.path().join("replay.html")),
            attempt_formal_report: None,
        }];

        collect_failed_replays(out.path(), &mut items);
        assert_eq!(items[0].replay, None);
        assert!(!out.path().join("replays/sym.html").exists());
        assert!(!out.path().join("replays/sym.md").exists());

        // Also test symlink on replay.md while replay.html is regular
        let ev2 = tempfile::tempdir().unwrap();
        std::fs::write(ev2.path().join("replay.html"), "<html>ok</html>").unwrap();
        symlink(&secret_file, ev2.path().join("replay.md")).unwrap();

        let mut items2 = vec![SuiteItem {
            id: "sym2".into(),
            title: "sym2".into(),
            tags: Vec::new(),
            file: PathBuf::from("sym2.yaml"),
            status: SuiteStatus::Fail,
            summary: "boom".into(),
            evidence: None,
            replay: None,
            failed_step: None,
            forged_ip: false,
            retried_after_inconclusive: false,
            warning: None,
            formal: None,
            attempts: 2,
            duration_ms: 10,
            attempt_evidence_dir: Some(ev2.path().to_path_buf()),
            attempt_replay_html: Some(ev2.path().join("replay.html")),
            attempt_formal_report: None,
        }];

        collect_failed_replays(out.path(), &mut items2);
        assert_eq!(items2[0].replay, None);
        assert!(!out.path().join("replays/sym2.html").exists());
        assert!(!out.path().join("replays/sym2.md").exists());
    }

    #[test]
    fn suite_markdown_redacts_jwts_neutralizes_mentions_and_caps_length() {
        let jwt = "eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxMjM0NTY3ODkwIn0.dozjgNryP4J3jVmNHl0w5N_XgL0n3I9PlFUP0THsR8U";
        let hostile = format!(
            "line1\r\n@admin #42 https://evil.test <script>alert(1)</script> | {jwt} {}",
            "x".repeat(500)
        );
        let out = run_scripted(&["a"], &[("a", &[Outcome::Fail, Outcome::Fail])], 1, None);
        let mut out = out;
        out.items[0].summary = hostile;
        out.items[0].forged_ip = true;
        out.forged_ip_specs = vec!["a".into()];

        let md = out.render_markdown();
        assert!(!md.contains(jwt), "JWT leaked into suite.md: {md}");
        assert!(md.contains("&lt;redacted-jwt&gt;"), "{md}");
        assert!(!md.contains("<script>"), "raw HTML leaked: {md}");
        assert!(!md.contains("@admin"), "mention not neutralized: {md}");
        assert!(!md.contains("#42"), "issue ref not neutralized: {md}");
        assert!(md.chars().count() <= MAX_SUITE_MARKDOWN_CHARS);

        let json_text = serialize_redacted_json(&out).unwrap();
        assert!(!json_text.contains(jwt), "JWT leaked into suite.json");
        assert!(json_text.contains("<redacted-jwt>"));
    }

    #[test]
    fn extract_failed_step_handles_formal_violations() {
        let ev = tempfile::tempdir().unwrap();
        let steps = ev.path().join("steps.jsonl");
        std::fs::write(
            &steps,
            format!(
                "{}\n",
                json!({"step": 1, "type": "http", "name": "debit", "role": "proof", "verdict": "match", "detail": "status 200"})
            ),
        )
        .unwrap();

        let report = FormalReport {
            spec_path: "WalletLedger.tla".into(),
            cfg_path: Some("WalletLedger.cfg".into()),
            mode: crate::spec::FormalMode::Strict,
            status: FormalStatus::Invariant,
            verdict_effect: formal::VerdictEffect::Fail,
            message: "Invariant AvailableNeverNegative violated".into(),
            observations: 2,
            matched: 1,
            candidates: 1,
            declared_actions: vec!["OpenAndDebit".into()],
            covered_actions: vec!["OpenAndDebit".into()],
            behavior: Vec::new(),
            diagnostics: Some(formal::FormalDiagnostics {
                step_index: Some(1),
                step_name: Some("debit".into()),
                invariant_name: Some("AvailableNeverNegative".into()),
                ..Default::default()
            }),
            trace_jsonl: Vec::new(),
        };

        let failed = extract_failed_step(Some(ev.path()), Some(&steps), Some(&report)).unwrap();
        assert_eq!(failed.source, "formal");
        assert_eq!(failed.index, Some(1));
        assert_eq!(failed.name, "debit");
        assert_eq!(failed.kind, "invariant");
        assert!(failed.reason.contains("AvailableNeverNegative"));
    }

    #[cfg(unix)]
    #[test]
    fn collect_failed_replays_refuses_symlink_dirs_in_source_and_destination() {
        use std::os::unix::fs::symlink;

        let outside = tempfile::tempdir().unwrap();
        std::fs::write(outside.path().join("replay.html"), "external html").unwrap();
        std::fs::write(outside.path().join("replay.md"), "external md").unwrap();

        // Source evidence directory contains a symlinked subdir pointing outside
        let ev = tempfile::tempdir().unwrap();
        symlink(outside.path(), ev.path().join("nested")).unwrap();

        let out = tempfile::tempdir().unwrap();
        let mut items = vec![SuiteItem {
            id: "dir-escape".into(),
            title: "dir-escape".into(),
            tags: Vec::new(),
            file: PathBuf::from("dir-escape.yaml"),
            status: SuiteStatus::Fail,
            summary: "boom".into(),
            evidence: None,
            replay: None,
            failed_step: None,
            forged_ip: false,
            retried_after_inconclusive: false,
            warning: None,
            formal: None,
            attempts: 2,
            duration_ms: 10,
            attempt_evidence_dir: Some(ev.path().to_path_buf()),
            attempt_replay_html: Some(ev.path().join("nested/replay.html")),
            attempt_formal_report: None,
        }];
        collect_failed_replays(out.path(), &mut items);
        assert_eq!(items[0].replay, None);
        assert!(!out.path().join("replays/dir-escape.html").exists());

        // Destination `<out>/replays` is itself a symlink escaping out_dir
        let ev_good = tempfile::tempdir().unwrap();
        std::fs::write(ev_good.path().join("replay.html"), "<html>ok</html>").unwrap();
        std::fs::write(ev_good.path().join("replay.md"), "# ok").unwrap();

        let out2 = tempfile::tempdir().unwrap();
        let dest_escape = tempfile::tempdir().unwrap();
        symlink(dest_escape.path(), out2.path().join("replays")).unwrap();

        let mut items2 = vec![SuiteItem {
            id: "dest-escape".into(),
            title: "dest-escape".into(),
            tags: Vec::new(),
            file: PathBuf::from("dest-escape.yaml"),
            status: SuiteStatus::Fail,
            summary: "boom".into(),
            evidence: None,
            replay: None,
            failed_step: None,
            forged_ip: false,
            retried_after_inconclusive: false,
            warning: None,
            formal: None,
            attempts: 2,
            duration_ms: 10,
            attempt_evidence_dir: Some(ev_good.path().to_path_buf()),
            attempt_replay_html: Some(ev_good.path().join("replay.html")),
            attempt_formal_report: None,
        }];
        collect_failed_replays(out2.path(), &mut items2);
        assert_eq!(items2[0].replay, None);
        assert!(!dest_escape.path().join("dest-escape.html").exists());
    }

    #[test]
    fn execute_queue_with_state_initializes_reuses_and_drops_per_worker_state() {
        let created = Arc::new(AtomicUsize::new(0));
        let dropped = Arc::new(AtomicUsize::new(0));
        let reused_runs = Arc::new(AtomicUsize::new(0));

        struct WorkerGuard {
            runs: usize,
            dropped: Arc<AtomicUsize>,
        }
        impl Drop for WorkerGuard {
            fn drop(&mut self) {
                self.dropped.fetch_add(1, Ordering::SeqCst);
            }
        }

        let specs: Vec<LoadedSpec> = (1..=3)
            .map(|i| {
                let id = format!("spec-{i}");
                let spec = ReproductionSpec::parse_str(&format!(
                    r#"
id: {id}
title: Spec {i}
source: test
steps:
  - type: http
    name: check
    service: api
    method: GET
    path: /ok
    expect:
      status: 200
"#
                ))
                .unwrap();
                LoadedSpec {
                    id,
                    file: PathBuf::from(format!("spec-{i}.yaml")),
                    spec,
                }
            })
            .collect();

        let created_ref = Arc::clone(&created);
        let dropped_ref = Arc::clone(&dropped);
        let reused_ref = Arc::clone(&reused_runs);
        let items = execute_queue_with_state(
            &specs,
            1,
            None,
            || {
                created_ref.fetch_add(1, Ordering::SeqCst);
                WorkerGuard {
                    runs: 0,
                    dropped: Arc::clone(&dropped_ref),
                }
            },
            |state, loaded| {
                state.runs += 1;
                if state.runs > 1 {
                    reused_ref.fetch_add(1, Ordering::SeqCst);
                }
                Attempt {
                    outcome: Outcome::Pass,
                    summary: format!("ok {}", loaded.id),
                    evidence_dir: None,
                    steps_file: None,
                    replay_html: None,
                    formal: None,
                    formal_report: None,
                }
            },
        );

        assert_eq!(items.len(), 3);
        assert!(items.iter().all(|i| i.status == SuiteStatus::Pass));
        assert_eq!(created.load(Ordering::SeqCst), 1);
        assert_eq!(reused_runs.load(Ordering::SeqCst), 2);
        assert_eq!(dropped.load(Ordering::SeqCst), 1);
    }
}
