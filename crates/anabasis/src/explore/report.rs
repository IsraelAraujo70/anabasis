//! Exploration report schema (`ShrunkRepro`, `ExploreReport`), redaction,
//! JSON/Markdown rendering, bounded dual-track replay copying, and filesystem helpers.

use std::fs::File;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::formal::FormalStatus;
use crate::interleave::InterleaveSummary;
use crate::redact;
use crate::runner::RunResult;
use crate::synthesize::ActionMap;

use super::SeenActions;
use super::compile::FORBIDDEN_STEP_PREFIX;
use super::driver::{CandidateEvent, CandidateTrace};
use super::shrink::FailureKind;

/// Maximum file size copied for `replay.html` or `replay.md` (64 MiB).
const MAX_COPIED_REPLAY_BYTES: u64 = 64 * 1024 * 1024;

/// Longest bug summary: a forbidden call takes the state, the guard and what the API changed.
const MAX_SUMMARY_CHARS: usize = 600;

/// Metadata for one discovered and automatically shrunk failing reproduction.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ShrunkRepro {
    pub id: String,
    pub original_steps: usize,
    pub shrunk_steps: usize,
    pub kind: String,
    pub summary: String,
    pub yaml_path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub replay_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub formal_status: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub invariant_name: Option<String>,
}

impl ShrunkRepro {
    pub fn redacted(&self) -> Self {
        Self {
            id: redact::text(&self.id, &[]),
            original_steps: self.original_steps,
            shrunk_steps: self.shrunk_steps,
            kind: redact::text(&self.kind, &[]),
            summary: redact::text(&redact::marked(&self.summary, MAX_SUMMARY_CHARS), &[]),
            yaml_path: redact::text(&self.yaml_path, &[]),
            replay_path: self.replay_path.as_deref().map(|p| redact::text(p, &[])),
            formal_status: self.formal_status.as_deref().map(|s| redact::text(s, &[])),
            invariant_name: self.invariant_name.as_deref().map(|s| redact::text(s, &[])),
        }
    }
}

/// An action of the model that no run saw the service do.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct CoverageGap {
    pub action: String,
    pub reason: String,
}

/// Totals of `anabasis explore --interleave`, over the iterations with a concurrent burst.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct InterleaveTotals {
    /// Clean runs made, one per schedule.
    pub schedules: usize,
    /// Single switches tried, added over all searches. A single switch stops a request before one
    /// of its commands and lets another run to its end.
    #[serde(default)]
    pub switches_tried: usize,
    /// Single switches there are, added the same way; at least this many when `total_at_least`.
    #[serde(default)]
    pub switches_total: usize,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub total_at_least: bool,
    /// Iterations in which every burst had its order controlled.
    pub controlled: usize,
    pub uncontrolled: usize,
    /// Why the order was not controlled, the last time.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

impl InterleaveTotals {
    /// Every single switch of every search was tried.
    pub fn complete(&self) -> bool {
        !self.total_at_least && self.switches_tried == self.switches_total
    }

    pub(super) fn add(&mut self, summary: &InterleaveSummary) {
        self.schedules += summary.schedules;
        // A run whose order was not controlled stopped at its first schedule: more `--interleave`
        // would not change it, and the line below already says why.
        if summary.uncontrolled().is_none() {
            for reach in &summary.reach {
                self.switches_tried += reach.switches_tried;
                self.switches_total += reach.switches_total;
                self.total_at_least |= reach.total_at_least;
            }
        }
        match summary.uncontrolled() {
            None => self.controlled += 1,
            Some((_, why)) => {
                self.uncontrolled += 1;
                self.reason = Some(why.to_string());
            }
        }
    }
}

/// Complete redacted report emitted to `explore.json` and stdout by `anabasis explore`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ExploreReport {
    pub spec: String,
    pub seed: u64,
    pub iterations: usize,
    pub unique_states: usize,
    pub total_actions: usize,
    pub covered_actions: Vec<String>,
    pub uncovered_actions: Vec<String>,
    pub coverage_pct: f64,
    /// Actions only the test did, in place of something outside the service. Not covered.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub simulated_actions: Vec<String>,
    /// Why each action of `uncovered_actions` is there, and what would cover it.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub gaps: Vec<CoverageGap>,
    /// The actions the caller said have to happen (`--require`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub required_actions: Vec<String>,
    /// Those no run saw the service do, each with the reason its `gaps` entry gives. Any one of
    /// them keeps the result from being green.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub missing_required: Vec<CoverageGap>,
    /// Every walk turned on a random part of the actions (`--swarm`).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub swarm: bool,
    /// `--budget-min` ended the exploration before `--iterations` did.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub stopped_by_budget: bool,
    pub bugs_found: usize,
    pub inconclusive_runs: usize,
    /// Requests for an action the model forbids in the state they were sent in.
    #[serde(default)]
    pub forbidden_calls: usize,
    pub duration_ms: u64,
    pub shrunk_repros: Vec<ShrunkRepro>,
    /// What `--interleave` did.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub interleave: Option<InterleaveTotals>,
    /// Number of iterations that completed with `Outcome::Pass` (used for exit code).
    #[serde(skip)]
    pub(crate) passed_runs: usize,
    /// Output directory where `explore.json`, `explore.md`, and `repro-*.yaml` were written.
    #[serde(skip)]
    pub out_dir: PathBuf,
}

impl ExploreReport {
    /// Exit code per the contract:
    /// - `1` if one or more real bugs were discovered (`bugs_found > 0`).
    /// - `0` if no bugs were found and at least one iteration passed (`passed_runs > 0`).
    /// - `2` if no iteration passed (all runs were `Inconclusive` / environment errors).
    /// - `4` if nothing went wrong, but an action given in `--require` was never seen done by
    ///   the service.
    pub fn exit_code(&self) -> u8 {
        if self.bugs_found > 0 {
            crate::cli::EXIT_FAIL
        } else if self.passed_runs > 0 && !self.never_controlled() {
            if self.missing_required.is_empty() {
                crate::cli::EXIT_OK
            } else {
                crate::cli::EXIT_NOT_OBSERVED
            }
        } else {
            crate::cli::EXIT_INCONCLUSIVE
        }
    }

    /// Says which of `required` no run saw the service do, with the reason of its gap.
    pub(super) fn require(mut self, required: &[String]) -> Self {
        self.required_actions = required.to_vec();
        self.missing_required = required
            .iter()
            .filter(|action| !self.covered_actions.contains(action))
            .map(|action| {
                self.gaps
                    .iter()
                    .find(|gap| &gap.action == action)
                    .cloned()
                    .unwrap_or_else(|| CoverageGap {
                        action: action.clone(),
                        reason: "no run saw the service do it".to_string(),
                    })
            })
            .collect();
        self
    }

    /// `--interleave` was asked for, and no burst had its order controlled.
    fn never_controlled(&self) -> bool {
        self.interleave.as_ref().is_some_and(|i| i.controlled == 0)
    }

    /// Returns a copy with all dynamic strings scrubbed through [`crate::redact`].
    pub fn redacted(&self) -> Self {
        Self {
            spec: redact::text(&self.spec, &[]),
            seed: self.seed,
            iterations: self.iterations,
            unique_states: self.unique_states,
            total_actions: self.total_actions,
            covered_actions: self
                .covered_actions
                .iter()
                .map(|a| redact::text(a, &[]))
                .collect(),
            uncovered_actions: self
                .uncovered_actions
                .iter()
                .map(|a| redact::text(a, &[]))
                .collect(),
            coverage_pct: self.coverage_pct,
            simulated_actions: self
                .simulated_actions
                .iter()
                .map(|a| redact::text(a, &[]))
                .collect(),
            gaps: self
                .gaps
                .iter()
                .map(|gap| CoverageGap {
                    action: redact::text(&gap.action, &[]),
                    reason: redact::text(&gap.reason, &[]),
                })
                .collect(),
            required_actions: self
                .required_actions
                .iter()
                .map(|a| redact::text(a, &[]))
                .collect(),
            missing_required: self
                .missing_required
                .iter()
                .map(|gap| CoverageGap {
                    action: redact::text(&gap.action, &[]),
                    reason: redact::text(&gap.reason, &[]),
                })
                .collect(),
            swarm: self.swarm,
            stopped_by_budget: self.stopped_by_budget,
            bugs_found: self.bugs_found,
            inconclusive_runs: self.inconclusive_runs,
            forbidden_calls: self.forbidden_calls,
            duration_ms: self.duration_ms,
            shrunk_repros: self
                .shrunk_repros
                .iter()
                .map(ShrunkRepro::redacted)
                .collect(),
            interleave: self.interleave.as_ref().map(|i| InterleaveTotals {
                reason: i.reason.as_deref().map(|r| redact::text(r, &[])),
                ..i.clone()
            }),
            passed_runs: self.passed_runs,
            out_dir: self.out_dir.clone(),
        }
    }

    /// Renders a human-readable Markdown summary (`explore.md`).
    pub fn render_markdown(&self) -> String {
        let clean = self.redacted();
        let mut md = String::new();
        md.push_str("# Anabasis Explore Report\n\n");

        let verdict = if clean.bugs_found > 0 {
            format!("FAIL ({} bug(s) discovered)", clean.bugs_found)
        } else if clean.passed_runs > 0 && clean.never_controlled() {
            "INCONCLUSIVE (no concurrent burst had its order controlled)".to_string()
        } else if clean.passed_runs > 0 && !clean.missing_required.is_empty() {
            let names: Vec<&str> = clean
                .missing_required
                .iter()
                .map(|gap| gap.action.as_str())
                .collect();
            format!(
                "NOT GREEN (no bug, but required action not seen done by the service: {})",
                names.join(", ")
            )
        } else if clean.passed_runs > 0 {
            "PASS (no bugs discovered)".to_string()
        } else {
            "INCONCLUSIVE (no successful iterations)".to_string()
        };

        md.push_str("| Metric | Value |\n");
        md.push_str("| --- | --- |\n");
        md.push_str(&format!("| Verdict | **{verdict}** |\n"));
        md.push_str(&format!("| TLA+ Spec | `{}` |\n", md_cell(&clean.spec)));
        md.push_str(&format!("| Seed | `{}` |\n", clean.seed));
        md.push_str(&format!("| Iterations | {} |\n", clean.iterations));
        md.push_str(&format!("| Unique States | {} |\n", clean.unique_states));
        md.push_str(&format!(
            "| Action Coverage | {}/{} ({:.1}%) |\n",
            clean.covered_actions.len(),
            clean.total_actions,
            clean.coverage_pct
        ));
        if clean.swarm {
            md.push_str("| Swarm | each walk turned on a random part of the actions |\n");
        }
        if clean.stopped_by_budget {
            md.push_str("| Time budget | reached: fewer iterations ran than asked |\n");
        }
        if !clean.required_actions.is_empty() {
            md.push_str(&format!(
                "| Required Actions | {} of {} seen done by the service |\n",
                clean.required_actions.len() - clean.missing_required.len(),
                clean.required_actions.len()
            ));
        }
        md.push_str(&format!("| Bugs Found | {} |\n", clean.bugs_found));
        md.push_str(&format!(
            "| Inconclusive Runs | {} |\n",
            clean.inconclusive_runs
        ));
        md.push_str(&format!(
            "| Forbidden Calls Tried | {} |\n",
            clean.forbidden_calls
        ));
        if let Some(i) = &clean.interleave {
            let reason = i.reason.as_deref().map(|r| format!(" ({})", md_cell(r)));
            let reach = if i.schedules == 0 || i.complete() {
                String::new()
            } else {
                // Said once for the whole exploration, not once per run.
                let at_least = if i.total_at_least { "at least " } else { "" };
                format!(
                    "; only {} of {at_least}{} single switches were tried, so a race at a command that was never switched may be missed: raise `--interleave` to try more",
                    i.switches_tried, i.switches_total
                )
            };
            md.push_str(&format!(
                "| Interleaving | {} schedules; order controlled in {} runs, not controlled in {}{}{reach} |\n",
                i.schedules,
                i.controlled,
                i.uncontrolled,
                reason.unwrap_or_default()
            ));
        }
        md.push_str(&format!(
            "| Duration | {} |\n\n",
            format_duration_ms(clean.duration_ms)
        ));

        md.push_str("## TLA+ Action Coverage\n\n");
        if clean.covered_actions.is_empty() {
            md.push_str("- **Covered:** _none_\n");
        } else {
            let list: Vec<String> = clean
                .covered_actions
                .iter()
                .map(|a| format!("`{}`", md_cell(a)))
                .collect();
            md.push_str(&format!("- **Covered:** {}\n", list.join(", ")));
        }
        if clean.gaps.is_empty() {
            md.push_str("- **Uncovered:** _none_\n\n");
        } else {
            md.push_str("\n| Uncovered | Why |\n| --- | --- |\n");
            for gap in &clean.gaps {
                md.push_str(&format!(
                    "| `{}` | {} |\n",
                    md_cell(&gap.action),
                    md_cell(&gap.reason)
                ));
            }
            md.push('\n');
        }

        if !clean.missing_required.is_empty() {
            md.push_str("## Required Actions Not Seen\n\n| Required | Why |\n| --- | --- |\n");
            for gap in &clean.missing_required {
                md.push_str(&format!(
                    "| `{}` | {} |\n",
                    md_cell(&gap.action),
                    md_cell(&gap.reason)
                ));
            }
            md.push('\n');
        }

        md.push_str("## Discovered Bugs\n\n");
        if clean.shrunk_repros.is_empty() {
            md.push_str("No bugs discovered.\n");
        } else {
            md.push_str(
                "| Bug | Kind | Steps (orig → shrunk) | Formal / Invariant | Repro YAML | Dual-Track Replay | Summary |\n",
            );
            md.push_str("| --- | --- | --- | --- | --- | --- | --- |\n");
            for repro in &clean.shrunk_repros {
                let formal_cell = match (&repro.formal_status, &repro.invariant_name) {
                    (Some(st), Some(inv)) => format!("`{}` (`{}`)", md_cell(st), md_cell(inv)),
                    (Some(st), None) => format!("`{}`", md_cell(st)),
                    (None, Some(inv)) => format!("`{}`", md_cell(inv)),
                    (None, None) => "—".to_string(),
                };
                let yaml_link = format_md_link(&repro.yaml_path);
                let replay_link = repro
                    .replay_path
                    .as_deref()
                    .map(format_md_link)
                    .unwrap_or_else(|| "—".to_string());
                md.push_str(&format!(
                    "| `{}` | `{}` | {} → {} | {} | {} | {} | {} |\n",
                    md_cell(&repro.id),
                    md_cell(&repro.kind),
                    repro.original_steps,
                    repro.shrunk_steps,
                    formal_cell,
                    yaml_link,
                    replay_link,
                    md_cell(&repro.summary),
                ));
            }
        }

        md
    }
}

/// Serializes [`ExploreReport`] to pretty-printed JSON after passing the full
/// JSON tree through the single-exit [`redact::value`] pipeline.
pub fn serialize_redacted_json(report: &ExploreReport) -> Result<String> {
    let clean_report = report.redacted();
    let raw =
        serde_json::to_value(&clean_report).context("failed to serialize explore report JSON")?;
    let clean = redact::value(&raw, &[]);
    serde_json::to_string_pretty(&clean).context("failed to format explore.json")
}

fn times(n: usize) -> String {
    match n {
        1 => "once".to_string(),
        n => format!("{n} times"),
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) fn build_explore_report(
    spec: String,
    seed: u64,
    iterations: usize,
    unique_states: usize,
    declared_actions: &[String],
    action_map: &ActionMap,
    seen: &SeenActions,
    passed_runs: usize,
    inconclusive_runs: usize,
    forbidden_calls: usize,
    duration: Duration,
    shrunk_repros: Vec<ShrunkRepro>,
    out_dir: PathBuf,
) -> ExploreReport {
    let covered_actions: Vec<String> = declared_actions
        .iter()
        .filter(|a| seen.covered.contains(*a))
        .cloned()
        .collect();
    let uncovered_actions: Vec<String> = declared_actions
        .iter()
        .filter(|a| !seen.covered.contains(*a))
        .cloned()
        .collect();
    let simulated_actions = uncovered_actions
        .iter()
        .filter(|a| seen.simulated.contains(*a))
        .cloned()
        .collect();
    let gap = |action: &String| {
        let (answered, refused) = seen.answers.get(action).copied().unwrap_or_default();
        let reason = if let Some(why) = action_map.cannot_exercise(action) {
            why.to_string()
        } else if answered > 0 && refused == answered {
            format!(
                "called {}, refused every time: see why the service refuses it",
                times(answered)
            )
        } else if seen.inferred.contains(action) {
            "only inferred: no value read shows what it did".to_string()
        } else if answered > 0 {
            format!(
                "called {}, refused {refused}, and no run that conforms shows it happened",
                times(answered)
            )
        } else {
            "no walk that conforms got to it: raise --iterations or --max-depth (a call of several \
             steps is not made while an internal action may disable it)"
                .to_string()
        };
        CoverageGap {
            action: action.clone(),
            reason,
        }
    };
    let gaps = uncovered_actions.iter().map(gap).collect();
    let total_actions = declared_actions.len();
    let coverage_pct = if total_actions == 0 {
        100.0
    } else {
        (((covered_actions.len() as f64) * 100.0 / (total_actions as f64)) * 10.0).round() / 10.0
    };

    ExploreReport {
        spec,
        seed,
        iterations,
        unique_states,
        total_actions,
        covered_actions,
        uncovered_actions,
        coverage_pct,
        simulated_actions,
        gaps,
        required_actions: Vec::new(),
        missing_required: Vec::new(),
        swarm: false,
        stopped_by_budget: false,
        bugs_found: shrunk_repros.len(),
        inconclusive_runs,
        forbidden_calls,
        duration_ms: u64::try_from(duration.as_millis()).unwrap_or(u64::MAX),
        shrunk_repros,
        interleave: None,
        passed_runs,
        out_dir,
    }
    .redacted()
}

pub(super) fn build_bug_title(
    root_name: &str,
    kind: &FailureKind,
    forbidden_call: Option<&str>,
    bug_idx: usize,
) -> String {
    if let Some(call) = forbidden_call {
        return format!(
            "Explore bug #{bug_idx}: {call} not refused where the model forbids it ({root_name})"
        );
    }
    match kind {
        FailureKind::FormalInvariant(Some(inv)) => {
            format!("Explore bug #{bug_idx}: invariant {inv} violated ({root_name})")
        }
        FailureKind::FormalInvariant(None) => {
            format!("Explore bug #{bug_idx}: formal invariant violated ({root_name})")
        }
        FailureKind::FormalMismatch => {
            format!("Explore bug #{bug_idx}: TLA+ conformance mismatch ({root_name})")
        }
        FailureKind::ConcreteProof => {
            format!("Explore bug #{bug_idx}: concrete proof step failed ({root_name})")
        }
    }
}

pub(super) fn build_bug_summary(result: &RunResult) -> String {
    let raw = if let Some(report) = &result.formal_report
        && matches!(
            report.status,
            FormalStatus::Invariant | FormalStatus::Mismatch
        )
        && !report.message.trim().is_empty()
    {
        report.message.as_str()
    } else {
        result.summary.as_str()
    };
    redact::text(&redact::marked(raw, redact::MAX_ONE_LINE), &[])
}

/// When the failing step is a forbidden call: the call, and one line with what was asked, in what
/// state, why the model forbids it there and what the API did.
pub(super) fn describe_forbidden_call(
    trace: &CandidateTrace,
    result: &RunResult,
) -> Option<(String, String)> {
    let Some(CandidateEvent::Forbidden {
        transition, reason, ..
    }) = trace.events.last()
    else {
        return None;
    };
    let answer = match &result.formal_report {
        Some(report)
            if matches!(
                report.status,
                FormalStatus::Invariant | FormalStatus::Mismatch
            ) =>
        {
            // The checker stopped at the last observation, or an earlier step is the one to blame.
            let failed = report.diagnostics.as_ref()?.failed_observation_index?;
            if failed != report.trace_jsonl.len() {
                return None;
            }
            let last = result.observations.last()?;
            if !last.step_name.starts_with(FORBIDDEN_STEP_PREFIX) {
                return None;
            }
            let status = last.statuses.first()?;
            format!(
                "answered {status} and {}",
                describe_change(&report.trace_jsonl)
            )
        }
        _ => {
            let (step, detail) = result.summary.strip_prefix('\'')?.split_once("': ")?;
            if !step.starts_with(FORBIDDEN_STEP_PREFIX) {
                return None;
            }
            format!("did not refuse it: {detail}")
        }
    };
    let call = transition
        .action_label
        .clone()
        .unwrap_or_else(|| transition.action.clone());
    let line = format!("{call} was requested {reason}; the API {answer}.");
    let summary = redact::text(&redact::marked(&line, MAX_SUMMARY_CHARS), &[]);
    Some((call, summary))
}

/// What changed between the last two observed states.
fn describe_change(trace_jsonl: &[String]) -> String {
    let state = |line: &String| -> Option<Value> {
        let mut obs: Value = serde_json::from_str(line).ok()?;
        Some(obs["state"].take())
    };
    let [.., before, after] = trace_jsonl else {
        return "nothing was observed before it".to_string();
    };
    let (Some(before), Some(after)) = (state(before), state(after)) else {
        return "its state could not be read".to_string();
    };
    let mut changes = Vec::new();
    collect_changes("", &before, &after, &mut changes);
    if changes.is_empty() {
        "changed nothing that is observed".to_string()
    } else {
        format!("changed {}", changes.join(", "))
    }
}

fn collect_changes(path: &str, before: &Value, after: &Value, out: &mut Vec<String>) {
    if let (Value::Object(old), Value::Object(new)) = (before, after) {
        for (key, value) in new {
            // A variable that one of the two does not observe says nothing.
            if let Some(previous) = old.get(key) {
                let path = if path.is_empty() {
                    key.clone()
                } else {
                    format!("{path}.{key}")
                };
                collect_changes(&path, previous, value, out);
            }
        }
    } else if before != after {
        out.push(format!("{path} from {before} to {after}"));
    }
}

pub(super) fn copy_bug_replay(
    out_dir: &Path,
    result: &RunResult,
    bug_idx: usize,
) -> Option<String> {
    let src_html = result.replay.as_deref()?;
    let html_name = format!("repro-{bug_idx}-replay.html");
    let md_name = format!("repro-{bug_idx}-replay.md");

    let dest_html = out_dir.join(&html_name);
    if copy_regular_file_bounded(src_html, &dest_html, MAX_COPIED_REPLAY_BYTES).is_err() {
        return None;
    }

    let src_md = result.evidence_dir.join(crate::replay::MARKDOWN_FILE);
    if src_md.is_file() {
        let dest_md = out_dir.join(&md_name);
        let _ = copy_regular_file_bounded(&src_md, &dest_md, MAX_COPIED_REPLAY_BYTES);
    }

    Some(html_name)
}

pub(super) fn write_explore_outputs(out_dir: &Path, report: &ExploreReport) -> Result<()> {
    let redacted = report.redacted();
    let json = serialize_redacted_json(&redacted)?;
    let md = redacted.render_markdown();

    let json_path = out_dir.join("explore.json");
    let md_path = out_dir.join("explore.md");
    ensure_destination_not_symlink(&json_path)?;
    ensure_destination_not_symlink(&md_path)?;

    write_atomic(&json_path, &format!("{json}\n"))?;
    write_atomic(&md_path, &md)?;
    Ok(())
}

// -----------------------------------------------------------------------------
// Filesystem & Formatting Helpers
// -----------------------------------------------------------------------------

fn copy_regular_file_bounded(src: &Path, dst: &Path, max_bytes: u64) -> Result<()> {
    let meta = std::fs::symlink_metadata(src)
        .with_context(|| format!("failed to stat '{}'", src.display()))?;
    if meta.file_type().is_symlink() || !meta.file_type().is_file() {
        bail!("refusing to copy non-regular file '{}'", src.display());
    }
    if meta.len() > max_bytes {
        bail!(
            "refusing to copy oversized file '{}' ({} bytes > {} max)",
            src.display(),
            meta.len(),
            max_bytes
        );
    }
    ensure_destination_not_symlink(dst)?;
    let bytes =
        std::fs::read(src).with_context(|| format!("failed to read '{}'", src.display()))?;
    write_atomic_bytes(dst, &bytes)
}

pub(super) fn ensure_destination_not_symlink(path: &Path) -> Result<()> {
    if let Ok(meta) = std::fs::symlink_metadata(path)
        && meta.file_type().is_symlink()
    {
        bail!(
            "refusing to write through symlink destination '{}'",
            path.display()
        );
    }
    Ok(())
}

pub(super) fn write_atomic(path: &Path, content: &str) -> Result<()> {
    write_atomic_bytes(path, content.as_bytes())
}

fn write_atomic_bytes(path: &Path, bytes: &[u8]) -> Result<()> {
    let mut tmp_name = path.file_name().unwrap_or_default().to_os_string();
    tmp_name.push(".tmp");
    let tmp_path = path.with_file_name(tmp_name);
    let mut tmp = File::create(&tmp_path)
        .with_context(|| format!("failed to create temp file '{}'", tmp_path.display()))?;
    tmp.write_all(bytes)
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

pub(super) fn create_unique_dir(parent: &Path, base_name: &str) -> Result<PathBuf> {
    std::fs::create_dir_all(parent)
        .with_context(|| format!("failed to create directory '{}'", parent.display()))?;
    let mut candidate = parent.join(base_name);
    if !candidate.exists() && std::fs::create_dir(&candidate).is_ok() {
        return Ok(candidate);
    }
    for n in 2..10_000u32 {
        candidate = parent.join(format!("{base_name}-{n}"));
        if !candidate.exists() && std::fs::create_dir(&candidate).is_ok() {
            return Ok(candidate);
        }
    }
    bail!(
        "failed to create unique directory under '{}' with prefix '{base_name}'",
        parent.display()
    )
}

pub(super) fn utc_timestamp() -> String {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    format!("{secs}")
}

pub(super) fn short_sha(sha: &str) -> &str {
    let end = sha.len().min(7);
    if sha.is_char_boundary(end) {
        &sha[..end]
    } else {
        sha
    }
}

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

fn format_md_link(rel: &str) -> String {
    let clean = redact::text(rel, &[]).replace(['\r', '\n', ')', '(', ']', '[', '`', '|'], "");
    format!("[`{clean}`]({clean})")
}

fn md_cell(text: &str) -> String {
    let single_line = text.split_whitespace().collect::<Vec<_>>().join(" ");
    redact::text(&single_line, &[]).replace('|', "\\|")
}
