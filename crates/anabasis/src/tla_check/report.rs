//! Results of `anabasis check`: judging a run against its expectation, the
//! JSON report (`check.json`) and the Markdown summary (`check.md`).

use std::fmt::Write as _;
use std::fs::File;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use serde::Serialize;

use super::CheckOptions;
use super::manifest::{Check, Expect, Shard};
use super::runner::{Actual, RunResult, TraceStep};
use crate::cli::{EXIT_FAIL, EXIT_INCONCLUSIVE, EXIT_INVALID_INPUT, EXIT_OK};
use crate::redact;

/// Hard character ceiling for `check.md` (below GitHub's 65,536-char comment limit).
pub const MAX_CHECK_MARKDOWN_CHARS: usize = 60_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ItemStatus {
    /// The result is what the manifest expects.
    Ok,
    /// The result differs from what the manifest expects.
    Unexpected,
    /// A time or state limit stopped the check before a verdict.
    Budget,
    /// The spec or configuration cannot be read or parsed.
    Invalid,
    /// The total time budget ran out before this check started.
    NotRun,
}

/// What the checker found, in report form.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct ActualView {
    /// `pass`, `violates`, `error`, `budget` or `invalid`.
    pub verdict: &'static str,
    /// For `violates`: `invariant`, `property` or `deadlock`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
    /// For `violates`: the invariant or property that was violated.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub invariant: Option<String>,
    /// For `budget`: `timeout` or `max_states`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub budget: Option<&'static str>,
}

#[derive(Debug, Clone, Serialize)]
pub struct CheckItem {
    pub name: String,
    pub spec: String,
    pub cfg: String,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub tags: Vec<String>,
    pub expect: Expect,
    pub status: ItemStatus,
    pub actual: ActualView,
    pub message: String,
    pub distinct_states: u64,
    pub generated_states: u64,
    pub depth: u64,
    pub duration_ms: u64,
    /// Workers the check had (`0`: it did not run). They change its duration only.
    pub workers: usize,
    pub trace_len: usize,
    /// The counterexample, step by step. Kept for unexpected results (and always
    /// for a single model); an expected violation reports only `trace_len`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub trace: Option<Vec<TraceStep>>,
}

#[derive(Debug, Clone, Serialize)]
pub struct CheckOutput {
    /// `single` (one spec) or `manifest`.
    pub mode: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub manifest: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub shard: Option<Shard>,
    pub jobs: usize,
    /// Workers in all, shared by the checks running at the same time.
    pub workers: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub budget_min: Option<u64>,
    pub duration_ms: u64,
    pub total: usize,
    pub ok: usize,
    pub unexpected: usize,
    pub budget: usize,
    pub invalid: usize,
    pub not_run: usize,
    pub checks: Vec<CheckItem>,
    /// Directory `check.json` and `check.md` were written to.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub out_dir: Option<PathBuf>,
}

impl CheckOutput {
    /// `0` all as expected; `1` a result differs; `2` a limit stopped a check (or
    /// the budget left some unrun); `3` invalid input. Invalid input wins over a
    /// mismatch, a mismatch over a limit: the more serious reading comes first.
    pub fn exit_code(&self) -> u8 {
        if self.invalid > 0 {
            EXIT_INVALID_INPUT
        } else if self.unexpected > 0 {
            EXIT_FAIL
        } else if self.budget + self.not_run > 0 {
            EXIT_INCONCLUSIVE
        } else {
            EXIT_OK
        }
    }
}

fn view(actual: &Actual) -> ActualView {
    let mut v = ActualView {
        verdict: "pass",
        kind: None,
        invariant: None,
        budget: None,
    };
    match actual {
        Actual::Pass => {}
        Actual::Violates { kind, name } => {
            v.verdict = "violates";
            v.kind = Some(kind.clone());
            v.invariant = Some(name.clone());
        }
        Actual::Error(_) => v.verdict = "error",
        Actual::Budget(kind) => {
            v.verdict = "budget";
            v.budget = Some(kind.label());
        }
        Actual::Invalid(_) => v.verdict = "invalid",
    }
    v
}

/// Holds a result against the expectation: the status and a one-line reason.
pub fn judge(expect: &Expect, actual: &Actual, states: u64) -> (ItemStatus, String) {
    match (expect, actual) {
        (_, Actual::Invalid(msg)) => (ItemStatus::Invalid, msg.clone()),
        (_, Actual::Budget(kind)) => (
            ItemStatus::Budget,
            format!(
                "stopped by the {} limit before a verdict ({states} distinct states so far)",
                kind.label()
            ),
        ),
        (_, Actual::Error(msg)) => (ItemStatus::Unexpected, format!("the checker failed: {msg}")),
        (Expect::Pass, Actual::Pass) => (ItemStatus::Ok, "holds".to_string()),
        (Expect::Pass, Actual::Violates { kind, name }) => (
            ItemStatus::Unexpected,
            format!("expected to pass, but violates {name} ({kind})"),
        ),
        (Expect::Violates(want), Actual::Pass) => (
            ItemStatus::Unexpected,
            format!(
                "expected to violate {want}, but the model passed: it no longer catches this bug"
            ),
        ),
        (Expect::Violates(want), Actual::Violates { kind, name }) if want == name => (
            ItemStatus::Ok,
            format!("violates {name} ({kind}), as expected"),
        ),
        (Expect::Violates(want), Actual::Violates { kind, name }) => (
            ItemStatus::Unexpected,
            format!("expected to violate {want}, but violates {name} ({kind}) instead"),
        ),
    }
}

pub fn item_of(
    check: &Check,
    result: RunResult,
    workers: usize,
    elapsed: Duration,
    full_trace: bool,
) -> CheckItem {
    let (status, message) = judge(&check.expect, &result.actual, result.distinct);
    let keep_trace = !result.trace.is_empty() && (full_trace || status == ItemStatus::Unexpected);
    let trace_len = result.trace.len();
    CheckItem {
        name: check.name.clone(),
        spec: check.spec_label.clone(),
        cfg: check.cfg_label.clone(),
        tags: check.tags.clone(),
        expect: check.expect.clone(),
        status,
        actual: view(&result.actual),
        message,
        distinct_states: result.distinct,
        generated_states: result.generated,
        depth: result.depth,
        duration_ms: elapsed.as_millis() as u64,
        workers,
        trace_len,
        trace: keep_trace.then_some(result.trace),
    }
}

pub fn not_run(check: &Check) -> CheckItem {
    CheckItem {
        name: check.name.clone(),
        spec: check.spec_label.clone(),
        cfg: check.cfg_label.clone(),
        tags: check.tags.clone(),
        expect: check.expect.clone(),
        status: ItemStatus::NotRun,
        actual: ActualView {
            verdict: "budget",
            kind: None,
            invariant: None,
            budget: None,
        },
        message: "not started: the total time budget ran out".into(),
        distinct_states: 0,
        generated_states: 0,
        depth: 0,
        duration_ms: 0,
        workers: 0,
        trace_len: 0,
        trace: None,
    }
}

pub fn build_output(
    mode: &'static str,
    manifest: Option<String>,
    options: &CheckOptions,
    workers: usize,
    checks: Vec<CheckItem>,
    elapsed: Duration,
) -> CheckOutput {
    let count = |s: ItemStatus| checks.iter().filter(|c| c.status == s).count();
    CheckOutput {
        mode,
        manifest,
        shard: options.selection.shard,
        jobs: options.jobs,
        workers,
        budget_min: options.budget_min,
        duration_ms: elapsed.as_millis() as u64,
        total: checks.len(),
        ok: count(ItemStatus::Ok),
        unexpected: count(ItemStatus::Unexpected),
        budget: count(ItemStatus::Budget),
        invalid: count(ItemStatus::Invalid),
        not_run: count(ItemStatus::NotRun),
        checks,
        out_dir: None,
    }
}

fn status_word(status: ItemStatus) -> &'static str {
    match status {
        ItemStatus::Ok => "ok",
        ItemStatus::Unexpected => "FAIL",
        ItemStatus::Budget => "LIMIT",
        ItemStatus::Invalid => "INVALID",
        ItemStatus::NotRun => "NOT RUN",
    }
}

/// One stderr line per finished check.
pub fn progress_line(item: &CheckItem) -> String {
    redact::one_line(&format!(
        "{:<7} {}: {} ({} states, {})",
        status_word(item.status),
        item.name,
        item.message,
        item.distinct_states,
        format_duration_ms(item.duration_ms)
    ))
}

fn format_duration_ms(ms: u64) -> String {
    if ms < 1000 {
        format!("{ms}ms")
    } else if ms < 60_000 {
        format!("{:.1}s", ms as f64 / 1000.0)
    } else {
        format!("{}m{:02}s", ms / 60_000, (ms % 60_000) / 1000)
    }
}

fn md_cell(text: &str) -> String {
    let single_line = text.split_whitespace().collect::<Vec<_>>().join(" ");
    redact::text(&single_line, &[]).replace('|', "\\|")
}

fn push_trace(md: &mut String, trace: &[TraceStep]) {
    md.push_str("```text\n");
    for (i, step) in trace.iter().enumerate() {
        let how = match (&step.action, i) {
            (_, 0) => "Initial state".to_string(),
            (Some(action), _) => format!("Action {action}"),
            (None, _) => "Step".to_string(),
        };
        let _ = writeln!(md, "State {}: {}", i + 1, redact::one_line(&how));
        for (var, value) in &step.state.0 {
            // A trace value never needs more than one line to be read; the
            // checker already prints sets and records on one.
            let value = if redact::is_secret_field(var) {
                redact::REDACTED.to_string()
            } else {
                redact::text(&value.replace(['\r', '\n'], " "), &[]).replace("```", "'''")
            };
            let _ = writeln!(md, "  {var} = {value}");
        }
    }
    md.push_str("```\n\n");
}

impl CheckOutput {
    /// The Markdown summary, redacted, within [`MAX_CHECK_MARKDOWN_CHARS`].
    pub fn render_markdown(&self) -> String {
        let mut md = String::new();
        md.push_str("# Anabasis Check Report\n\n");
        let verdict = match self.exit_code() {
            EXIT_OK => "PASS (every check as expected)",
            EXIT_FAIL => "FAIL (a result differs from the expectation)",
            EXIT_INCONCLUSIVE => "INCONCLUSIVE (a limit stopped a check)",
            _ => "INVALID (a spec, configuration or manifest cannot be used)",
        };
        md.push_str("| Metric | Value |\n| --- | --- |\n");
        let _ = writeln!(md, "| Verdict | **{verdict}** |");
        if let Some(m) = &self.manifest {
            let _ = writeln!(md, "| Manifest | `{}` |", md_cell(m));
        }
        if let Some(s) = self.shard {
            let _ = writeln!(md, "| Shard | {}/{} |", s.k, s.n);
        }
        let _ = writeln!(md, "| Checks | {} |", self.total);
        let _ = writeln!(md, "| As expected | {} |", self.ok);
        let _ = writeln!(md, "| Differ from expected | {} |", self.unexpected);
        let _ = writeln!(md, "| Stopped by a limit | {} |", self.budget);
        let _ = writeln!(md, "| Invalid input | {} |", self.invalid);
        let _ = writeln!(md, "| Not run | {} |", self.not_run);
        let _ = writeln!(
            md,
            "| Duration | {} |\n",
            format_duration_ms(self.duration_ms)
        );

        let attention: Vec<&CheckItem> = self
            .checks
            .iter()
            .filter(|c| c.status != ItemStatus::Ok)
            .collect();
        if !attention.is_empty() {
            md.push_str("## Needs attention\n\n");
            for item in attention {
                let _ = writeln!(
                    md,
                    "### {} `{}`\n",
                    status_word(item.status),
                    md_cell(&item.name)
                );
                let _ = writeln!(md, "- Expected: `{}`", md_cell(&item.expect.label()));
                let _ = writeln!(md, "- Result: {}", md_cell(&item.message));
                let _ = writeln!(
                    md,
                    "- Spec: `{}`, config: `{}`\n",
                    md_cell(&item.spec),
                    md_cell(&item.cfg)
                );
                if let Some(trace) = &item.trace {
                    md.push_str("Counterexample:\n\n");
                    push_trace(&mut md, trace);
                }
            }
        }

        let met: Vec<&CheckItem> = self
            .checks
            .iter()
            .filter(|c| c.status == ItemStatus::Ok)
            .collect();
        if !met.is_empty() {
            md.push_str("## As expected\n\n| Check | Expected | States | Time |\n| --- | --- | --- | --- |\n");
            for item in met {
                let _ = writeln!(
                    md,
                    "| `{}` | `{}` | {} | {} |",
                    md_cell(&item.name),
                    md_cell(&item.expect.label()),
                    item.distinct_states,
                    format_duration_ms(item.duration_ms)
                );
            }
            md.push('\n');
        }
        truncate_markdown(md)
    }
}

fn truncate_markdown(md: String) -> String {
    // Single-exit redaction + ceiling, as the other reports: the cut goes through `redact`.
    const CEILING: usize = MAX_CHECK_MARKDOWN_CHARS - 200;
    if md.chars().count() <= CEILING {
        return redact::text(&md, &[]);
    }
    let mut cut = redact::text(&redact::marked(&md, CEILING), &[]);
    // Never leave a code fence open.
    if cut.matches("```").count() % 2 == 1 {
        cut.push_str("\n```\n");
    }
    cut.push_str("\n_Output truncated; the full report is in `check.json`._\n");
    cut
}

/// Serializes the output to pretty JSON after the redaction pass every command uses.
pub fn serialize_redacted_json(output: &CheckOutput) -> Result<String> {
    let raw = serde_json::to_value(output).context("failed to serialize check output to JSON")?;
    let clean = redact::value(&raw, &[]);
    serde_json::to_string_pretty(&clean).context("failed to format check.json")
}

/// Writes `check.json` and `check.md` into `dir` (created if missing).
pub fn write_outputs(dir: &Path, output: &CheckOutput) -> Result<()> {
    std::fs::create_dir_all(dir)
        .with_context(|| format!("failed to create output directory '{}'", dir.display()))?;
    let json = serialize_redacted_json(output)?;
    write_atomic(&dir.join("check.json"), &format!("{json}\n"))?;
    write_atomic(&dir.join("check.md"), &output.render_markdown())
}

fn write_atomic(path: &Path, content: &str) -> Result<()> {
    if let Ok(meta) = std::fs::symlink_metadata(path)
        && meta.file_type().is_symlink()
    {
        bail!("refusing to write through the symlink '{}'", path.display());
    }
    let mut tmp_name = path.file_name().unwrap_or_default().to_os_string();
    tmp_name.push(".tmp");
    let tmp = path.with_file_name(tmp_name);
    let mut file = File::create(&tmp)
        .with_context(|| format!("failed to create temp file '{}'", tmp.display()))?;
    file.write_all(content.as_bytes())
        .with_context(|| format!("failed to write '{}'", tmp.display()))?;
    file.sync_all()
        .with_context(|| format!("failed to sync '{}'", tmp.display()))?;
    drop(file);
    std::fs::rename(&tmp, path).with_context(|| format!("failed to replace '{}'", path.display()))
}
