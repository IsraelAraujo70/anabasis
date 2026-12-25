//! Suite report types (`SuiteItem`, `SuiteOutput`), redaction, atomic `suite.json` /
//! `suite.md` writing, and Markdown sanitization helpers.

use std::fs::File;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;
use std::time::Duration;

use anyhow::{Context, Result};
use regex::Regex;
use serde::{Deserialize, Serialize};

use crate::cause::{Cause, CauseCounts, PhaseTimings};
use crate::cli::{EXIT_FAIL, EXIT_INCONCLUSIVE, EXIT_OK};
use crate::formal::{FormalReport, FormalStatus, WitnessStatus};
use crate::redact;
use crate::runner::{FORGED_IP_NOTICE, FormalSummary};

use super::formal_coverage::{FormalModelCoverage, RankedGap, rank_uncovered};
use super::replays::{FailedStep, ensure_destination_not_symlink};
use super::scheduler::SuiteStatus;

/// Hard character ceiling for `suite.md` (below GitHub's 65,536-char comment limit).
pub const MAX_SUITE_MARKDOWN_CHARS: usize = 60_000;

const CAUSE_LEGEND: &str = "product = assertion or conformance failed; environment = services, ports, health, providers, or containers; spec = fixture, SQL, or projection invalid; limit = formal bounds or time budget";

/// Zero-width space inserted to neutralize GitHub auto-links (`@user`, `#123`, `://`, `www.`).
const ZERO_WIDTH_SPACE: char = '\u{200B}';

static WWW_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)(www)\.").expect("static regex"));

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
    /// Why a non-passing spec did not pass: `product`, `environment`, `spec`, or `limit`.
    /// Absent for `Pass`. Never changes the exit code.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cause: Option<Cause>,
    /// Wall-clock time per phase, summed over this spec's attempts.
    #[serde(default)]
    pub phases: PhaseTimings,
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
            cause: self.cause,
            phases: self.phases,
            attempts: self.attempts,
            duration_ms: self.duration_ms,
            attempt_evidence_dir: self.attempt_evidence_dir.clone(),
            attempt_replay_html: self.attempt_replay_html.clone(),
            attempt_formal_report: self.attempt_formal_report.as_ref().map(|r| r.redacted(&[])),
        }
    }
}

/// Complete redacted output of `anabasis run <DIR>`, written to `suite.json` and stdout.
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
    /// Non-passing specs by cause (product, environment, spec, limit).
    #[serde(default)]
    pub causes: CauseCounts,
    /// Wall-clock time per phase, summed over every spec and attempt (specs may run in
    /// parallel, so this can exceed `duration_ms`).
    #[serde(default)]
    pub phase_totals: PhaseTimings,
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
    /// Every uncovered action of every model, most important first (coverable ones, then those that
    /// need a bigger search, then those the model cannot fire). Each says why it is where it is and
    /// what to do next. Only orders: coverage and verdicts are the same without it.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub uncovered_by_risk: Vec<RankedGap>,
    /// Non-fatal warnings if a referenced TLA+ model could not be loaded for coverage.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub formal_coverage_warnings: Vec<String>,
}

/// How many uncovered actions `suite.md` lists by risk before pointing at `suite.json`.
const RISK_ROWS_IN_MARKDOWN: usize = 15;

impl SuiteOutput {
    /// The uncovered actions that matter most, with why and what to do next.
    fn render_risk_section(&self, md: &mut String) {
        if self.uncovered_by_risk.is_empty() {
            return;
        }
        let tier = |t: u8| {
            self.uncovered_by_risk
                .iter()
                .filter(|g| g.risk.kind.tier() == t)
                .count()
        };
        md.push_str("\n### Uncovered actions by risk\n\n");
        md.push_str(
            "The risk of an action is the sum of the weights of the invariants of its model that read a variable the action changes. An invariant weighs the share of the model's actions that do not change anything it reads, so one that nearly every action touches (a type check) weighs almost nothing. It only orders the list: coverage and verdicts do not depend on it.\n\n",
        );
        md.push_str("| # | Model | Action | Risk | Why here | Next step |\n");
        md.push_str("| ---: | --- | --- | ---: | --- | --- |\n");
        let shown: Vec<&RankedGap> = self
            .uncovered_by_risk
            .iter()
            .filter(|g| g.risk.kind.tier() == 0)
            .take(RISK_ROWS_IN_MARKDOWN)
            .collect();
        for g in &shown {
            md.push_str(&format!(
                "| {} | {} | {} | {:.2} | {} | {} |\n",
                g.rank,
                md_inline_code(&g.spec, 60),
                md_inline_code(&g.risk.action, 60),
                g.risk.score,
                md_prose(&g.risk.reason, 240),
                md_prose(&g.risk.next_step, 240),
            ));
        }
        let coverable = tier(0);
        md.push_str(&format!(
            "\n{} can be covered now ({} listed above), {} need a bigger witness search first, {} cannot be fired by the model. All of them, in this order, are in `uncovered_by_risk` of `suite.json`.\n",
            coverable,
            shown.len(),
            tier(1),
            tier(2),
        ));
    }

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
            causes: self.causes,
            phase_totals: self.phase_totals,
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
            uncovered_by_risk: self
                .uncovered_by_risk
                .iter()
                .map(RankedGap::redacted)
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

        let causes = self.causes.describe();
        if !causes.is_empty() {
            md.push_str(&format!(
                "\nNot passed, by cause: **{}**. ({})\n",
                causes, CAUSE_LEGEND
            ));
        }
        let phases = &self.phase_totals;
        if phases.total_ms() > 0 {
            md.push_str(&format!(
                "\nTime by phase (summed over specs and attempts): teardown {} · database {} · startup {} · steps {} · probes {} · formal {}.\n",
                format_duration_ms(phases.teardown_ms),
                format_duration_ms(phases.database_ms),
                format_duration_ms(phases.startup_ms),
                format_duration_ms(phases.steps_ms),
                format_duration_ms(phases.probes_ms),
                format_duration_ms(phases.formal_ms),
            ));
        }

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
        md.push_str("| Spec | Verdict | Cause | Attempts | Duration | Formal | Replay |\n");
        md.push_str("| --- | --- | --- | ---: | ---: | --- | --- |\n");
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
            let cause_cell = item.cause.map_or("—", Cause::as_str);
            md.push_str(&format!(
                "| {}{} | {} | {} | {} | {} | {} | {} |\n",
                md_inline_code(&item.id, 80),
                forged_marker,
                verdict_cell,
                cause_cell,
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
            .filter(|i| {
                i.status != SuiteStatus::Pass || i.retried_after_inconclusive || i.warning.is_some()
            })
            .collect();
        if !notable.is_empty() {
            md.push_str("\n## Findings & Warnings\n\n");
            for item in notable {
                let heading = match (item.status, item.retried_after_inconclusive) {
                    (SuiteStatus::Pass, true) => "Pass (retried after inconclusive)",
                    (SuiteStatus::Pass, false) => "Pass (with warning)",
                    (status, _) => status.as_str(),
                };
                let cause_tag = item
                    .cause
                    .map(|c| format!(" [{}]", c.as_str()))
                    .unwrap_or_default();
                md.push_str(&format!(
                    "- **{heading}**{cause_tag} {}",
                    md_inline_code(&item.id, 80)
                ));
                let primary_text = if item.status == SuiteStatus::Pass {
                    item.warning.as_deref().unwrap_or(&item.summary)
                } else {
                    &item.summary
                };
                // A warning of a pass can be long, and its last words say what to do.
                let room = if item.status == SuiteStatus::Pass {
                    480
                } else {
                    240
                };
                if !primary_text.is_empty() {
                    md.push_str(&format!(": {}", md_prose(primary_text, room)));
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
            self.render_risk_section(&mut md);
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

                for (actions, what) in [
                    (&rep.inferred_actions, "Inferred, never observed"),
                    (
                        &rep.simulated_actions,
                        "Simulated by the test, never done by the service",
                    ),
                ] {
                    if !actions.is_empty() {
                        let names: Vec<String> = actions
                            .iter()
                            .map(|a| md_inline_code(&a.action, 80))
                            .collect();
                        md.push_str(&format!(
                            "\n{what} ({}, not counted as covered): {}\n",
                            actions.len(),
                            names.join(", "),
                        ));
                    }
                }

                if !rep.uncovered_actions.is_empty() {
                    md.push_str("\n#### Uncovered Actions & Minimal Witnesses\n\n");
                    md.push_str(
                        "| Uncovered Action | Status | Minimal Witness (`Init -> ...`) |\n",
                    );
                    md.push_str("| --- | --- | --- |\n");
                    let position = |action: &str| {
                        cov.risk
                            .as_ref()
                            .and_then(|r| r.actions.iter().position(|a| a.action == action))
                            .unwrap_or(usize::MAX)
                    };
                    let mut gaps: Vec<_> = rep.uncovered_actions.iter().collect();
                    gaps.sort_by_key(|g| position(&g.action));
                    for gap in gaps {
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
    let causes = CauseCounts::from_causes(
        items
            .iter()
            .filter(|i| i.status != SuiteStatus::Pass)
            .filter_map(|i| i.cause),
    );
    let mut phase_totals = PhaseTimings::default();
    for item in &items {
        phase_totals.add(&item.phases);
    }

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
        causes,
        phase_totals,
        skipped_subdirs,
        forged_ip_specs,
        items,
        uncovered_by_risk: rank_uncovered(&formal_coverage),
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

pub(super) fn formal_status_label(status: FormalStatus) -> &'static str {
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

pub(super) fn short_sha(sha: &str) -> &str {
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

pub(super) fn md_prose(text: &str, max: usize) -> String {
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
