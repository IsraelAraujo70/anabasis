//! Results of `anabasis check`: judging a run against its expectation, the
//! JSON report (`check.json`) and the Markdown summary (`check.md`).

use std::fmt::Write as _;
use std::fs::File;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use serde::Serialize;

use super::manifest::{Check, Expect, Shard};
use super::runner::{Actual, RunResult, TraceStep};
use super::{CheckOptions, Model};
use crate::cli::{EXIT_FAIL, EXIT_INCONCLUSIVE, EXIT_INVALID_INPUT, EXIT_OK};
use crate::flow::{Growth, Story};
use crate::markdown::md_cell;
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
    /// For `budget`: `timeout`, `max_states` or `max_memory`.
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
    /// The check in the words of its flow file, when it comes from one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub flow: Option<FlowView>,
    /// How many of its searches were made, when an earlier run answered some.
    #[serde(skip_serializing_if = "Searches::all_made")]
    pub searches: Searches,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
pub struct Searches {
    pub made: usize,
    /// Those with the answer that an earlier run kept.
    pub reused: usize,
}

impl Searches {
    pub(super) fn add(&mut self, more: Searches) {
        self.made += more.made;
        self.reused += more.reused;
    }

    fn all_made(&self) -> bool {
        self.reused == 0
    }
}

impl CheckItem {
    pub(super) fn with_searches(self, searches: Searches) -> CheckItem {
        CheckItem { searches, ..self }
    }

    /// How long it took, and whether that is because nobody searched.
    fn took(&self) -> String {
        let time = format_duration_ms(self.duration_ms);
        match self.searches {
            Searches { reused: 0, .. } => time,
            Searches { made: 0, .. } => format!("{time}, reused"),
            Searches { made, reused } => {
                format!("{time}, {reused} of {} searches reused", made + reused)
            }
        }
    }
}

/// What a check of a flow file says, with the lines of that file.
#[derive(Debug, Clone, Serialize)]
pub struct FlowView {
    pub file: String,
    /// The mutant that is on; absent for the design.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mutant: Option<Sentence>,
    /// The mutant is a `finding`: a bug that is known and still open.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub finding: bool,
    /// The `never` that the mutant must break.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub breaks: Option<String>,
    /// The scenario that the design has to be able to follow to its end.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub scenario: Option<Sentence>,
    /// The step that a scenario never gets past.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stops_at: Option<Sentence>,
    /// How a `never` happens, for an unexpected result.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub story: Option<Story>,
    /// The field that grows, when the search did not end and one was found.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub growth: Option<Growth>,
    /// The `never` that no mutant breaks: nothing shows that they can catch something.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub untested: Vec<Sentence>,
    /// What is probably a mistake. It changes no verdict.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<Sentence>,
}

/// What else was asked about a check of a flow file.
#[derive(Default)]
pub struct Extra {
    pub growth: Option<Growth>,
    /// The mutant's data without its defect.
    pub control: Option<RunResult>,
    /// The guards of the design that never refuse.
    pub idle_guards: Vec<usize>,
    /// The step, from 0, that a scenario never gets past.
    pub stuck: Option<usize>,
    /// The `expect`s of a scenario, in every order.
    pub expects: Option<RunResult>,
}

#[derive(Debug, Clone, Serialize)]
pub struct Sentence {
    pub text: String,
    pub line: usize,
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
    /// How many checks the manifest or the flow file has, when the selection left some out.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub out_of: Option<usize>,
    pub ok: usize,
    pub unexpected: usize,
    pub budget: usize,
    pub invalid: usize,
    pub not_run: usize,
    /// The checks with an answer that an earlier run kept, and where it is, when there are some.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reused: Option<Reused>,
    pub checks: Vec<CheckItem>,
    /// Directory `check.json` and `check.md` were written to.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub out_dir: Option<PathBuf>,
}

#[derive(Debug, Clone, Serialize)]
pub struct Reused {
    pub checks: usize,
    pub dir: PathBuf,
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

/// The result of a check of a flow file, in the words of the file.
fn flow_view(
    check: &Check,
    result: &RunResult,
    extra: Extra,
    status: &mut ItemStatus,
) -> Option<(FlowView, String)> {
    let Model::Flow(file, c) = &check.model else {
        return None;
    };
    let about = file.about(*c);
    let sentence = |(text, line)| Sentence { text, line };
    let growth = extra.growth;
    // A mutant proves something only if its data alone break nothing.
    let expects = extra.expects.as_ref();
    let found = expects.and_then(|e| match &e.actual {
        Actual::Violates { name, .. } => Some((e, name)),
        _ => None,
    });
    let alone = extra.control.as_ref().or(expects);
    let alone = alone.filter(|_| *status == ItemStatus::Ok);
    let alone = alone.filter(|control| control.actual != Actual::Pass);
    if let Some(control) = alone {
        *status = match &control.actual {
            Actual::Budget(_) => ItemStatus::Budget,
            Actual::Invalid(_) => ItemStatus::Invalid,
            _ => ItemStatus::Unexpected,
        };
    }
    let told = alone.unwrap_or(result);
    if found.is_some() {
        *status = ItemStatus::Unexpected;
    }
    let story = match &told.actual {
        _ if about.scenario.is_some() => {
            found.and_then(|(e, name)| file.expected_story(*c, &e.trace, name))
        }
        Actual::Violates { name, .. } if *status != ItemStatus::Ok => file.story(&told.trace, name),
        _ => None,
    };
    let stops_at = extra.stuck.and_then(|step| file.scene(*c, step));
    let message = match (&result.actual, &about.breaks) {
        _ if found.is_some() => match story.as_ref().and_then(|s| s.expect.as_ref()) {
            Some(e) => format!("{} finds {} in some order of events", e.text, e.found),
            None => "an `expect` finds something else in some order of events".into(),
        },
        (Actual::Violates { .. }, _) if about.scenario.is_some() => {
            match alone.map(|e| &e.actual) {
                None if expects.is_some() => {
                    "the design gets to its end, and every `expect` holds in every order".into()
                }
                None => "the design gets to its end".into(),
                Some(Actual::Error(e) | Actual::Invalid(e)) => {
                    format!("the checker failed on its `expect`s: {e}")
                }
                Some(_) => "it can end, but the search of its `expect`s did not".into(),
            }
        }
        (Actual::Pass, _) if about.scenario.is_some() => match &stops_at {
            Some((text, line)) => format!(
                "the design never gets past line {line} of this scenario: `{text}`. A flow that it \
                 does not call does not begin, except those of `clock` during an `until`"
            ),
            None => "the design never gets to the end of this scenario".into(),
        },
        (Actual::Violates { .. }, Some(b)) if alone.is_some() => match &told.actual {
            Actual::Budget(kind) => format!(
                "breaks '{b}', but the search of its data without its defect did not end \
                 (stopped by the {} limit)",
                kind.label()
            ),
            Actual::Error(e) | Actual::Invalid(e) => {
                format!("breaks '{b}', but the checker failed on its data without its defect: {e}")
            }
            _ => format!(
                "this mutant proves nothing: with its data and without its defect, the design \
                 breaks '{b}' too"
            ),
        },
        (Actual::Pass, None) => match about.rules {
            1 => "the `never` does not happen".to_string(),
            n => format!("none of the {n} `never` happens"),
        },
        (Actual::Pass, Some(b)) if about.finding => format!(
            "this finding no longer breaks '{b}'. If it was fixed, take it out and keep a \
             `regression`"
        ),
        (Actual::Pass, Some(b)) => format!("this mutant no longer breaks '{b}'"),
        (Actual::Violates { .. }, Some(b)) if *status == ItemStatus::Ok && about.finding => {
            format!("known and still open: breaks '{b}'")
        }
        (Actual::Violates { .. }, Some(b)) if *status == ItemStatus::Ok => {
            format!("breaks '{b}', as it must")
        }
        (Actual::Violates { name, .. }, _) => match &story {
            Some(s) => format!(
                "never('{}') happens",
                s.never.as_deref().unwrap_or_default()
            ),
            None => format!("violates {name}"),
        },
        (Actual::Budget(kind), _) => format!(
            "the search did not end (stopped by the {} limit at {} states). {}",
            kind.label(),
            result.distinct,
            match &growth {
                Some(g) => g.say(),
                None => "No field was seen growing, so there may be too many cases: use fewer \
                         rows, or `times` in a flow. If they are all needed, `limits({ states, \
                         memoryMb })` in the file goes further"
                    .into(),
            }
        ),
        (Actual::Error(e) | Actual::Invalid(e), _) => format!("the checker failed: {e}"),
    };
    let design = about.mutant.is_none() && about.scenario.is_none();
    let (warnings, untested) = match design {
        true => (file.warnings(&extra.idle_guards), file.untested_rules()),
        false => Default::default(),
    };
    let view = FlowView {
        warnings: warnings.into_iter().map(sentence).collect(),
        untested: untested.into_iter().map(sentence).collect(),
        file: about.file,
        finding: about.finding,
        mutant: about.mutant.map(sentence),
        breaks: about.breaks,
        scenario: about.scenario.map(sentence),
        stops_at: stops_at.map(sentence),
        story,
        growth,
    };
    Some((view, message))
}

pub fn item_of(
    check: &Check,
    result: RunResult,
    extra: Extra,
    workers: usize,
    elapsed: Duration,
    full_trace: bool,
) -> CheckItem {
    let (mut status, mut message) = judge(&check.expect, &result.actual, result.distinct);
    let mut flow = None;
    let shown = extra.control.clone().or(extra.expects.clone());
    if let Some((view, said)) = flow_view(check, &result, extra, &mut status) {
        (flow, message) = (Some(view), said);
    }
    // The steps that the message is about.
    let (trace, trace_len) = match shown {
        Some(control) if status != ItemStatus::Ok && !control.trace.is_empty() => {
            let len = control.trace.len();
            (control.trace, len)
        }
        _ => {
            let len = result.trace_len();
            (result.trace, len)
        }
    };
    let keep_trace = !trace.is_empty() && (full_trace || status == ItemStatus::Unexpected);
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
        trace: keep_trace.then_some(trace),
        flow,
        searches: Searches::default(),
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
        flow: None,
        searches: Searches::default(),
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
    let reused = checks.iter().filter(|c| c.searches.reused > 0).count();
    let kept = options.reuse.as_ref().filter(|_| reused > 0);
    CheckOutput {
        mode,
        manifest,
        shard: options.selection.shard,
        jobs: options.jobs,
        workers,
        budget_min: options.budget_min,
        duration_ms: elapsed.as_millis() as u64,
        total: checks.len(),
        out_of: None,
        ok: count(ItemStatus::Ok),
        unexpected: count(ItemStatus::Unexpected),
        budget: count(ItemStatus::Budget),
        invalid: count(ItemStatus::Invalid),
        not_run: count(ItemStatus::NotRun),
        reused: kept.map(|kept| Reused {
            checks: reused,
            dir: kept.dir().to_path_buf(),
        }),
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
        item.took()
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

/// What was expected, as a cell of a table.
fn expected(item: &CheckItem) -> String {
    match &item.flow {
        None => format!("`{}`", md_cell(&item.expect.label())),
        Some(FlowView {
            mutant: Some(m),
            breaks: Some(b),
            finding,
            ..
        }) => format!(
            "the {} '{}' breaks '{}'",
            if *finding { "finding" } else { "mutant" },
            md_cell(&m.text),
            md_cell(b)
        ),
        Some(FlowView {
            scenario: Some(s), ..
        }) => format!("the scenario '{}' goes as it says", md_cell(&s.text)),
        Some(_) => "no `never` happens".into(),
    }
}

fn push_text(md: &mut String, text: &str) {
    let text = redact::text(text, &[]).replace("```", "'''");
    let _ = writeln!(md, "```text\n{}\n```\n", text.trim_end());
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
            EXIT_OK => match self.out_of {
                Some(all) => format!("PASS (only {} of {all} checks ran)", self.total),
                None => "PASS (every check as expected)".into(),
            },
            EXIT_FAIL => "FAIL (a result differs from the expectation)".into(),
            EXIT_INCONCLUSIVE => "INCONCLUSIVE (a limit stopped a check)".into(),
            _ => "INVALID (a spec, configuration or manifest cannot be used)".to_string(),
        };
        md.push_str("| Metric | Value |\n| --- | --- |\n");
        let _ = writeln!(md, "| Verdict | **{verdict}** |");
        if let Some(m) = &self.manifest {
            let _ = writeln!(md, "| Manifest | `{}` |", md_cell(m));
        }
        if let Some(s) = self.shard {
            let _ = writeln!(md, "| Shard | {}/{} |", s.k, s.n);
        }
        let _ = match self.out_of {
            Some(all) => writeln!(md, "| Checks | {} of {all} |", self.total),
            None => writeln!(md, "| Checks | {} |", self.total),
        };
        let _ = writeln!(md, "| As expected | {} |", self.ok);
        let _ = writeln!(md, "| Differ from expected | {} |", self.unexpected);
        let _ = writeln!(md, "| Stopped by a limit | {} |", self.budget);
        let _ = writeln!(md, "| Invalid input | {} |", self.invalid);
        let _ = writeln!(md, "| Not run | {} |", self.not_run);
        if let Some(Reused { checks, dir }) = &self.reused {
            let _ = writeln!(
                md,
                "| Reused | {checks} of the checks have answers of an earlier run, kept in `{}`. \
                 `--no-reuse` searches again |",
                md_cell(&dir.to_string_lossy())
            );
        }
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
                // A flow file that cannot be read: the message is its line and what to write.
                if item.status == ItemStatus::Invalid && item.message.contains('\n') {
                    push_text(&mut md, &item.message);
                    continue;
                }
                let _ = writeln!(md, "- Expected: {}", expected(item));
                let _ = writeln!(md, "- Result: {}", md_cell(&item.message));
                let (spec, cfg) = (md_cell(&item.spec), md_cell(&item.cfg));
                let _ = match &item.flow {
                    // Nothing above needs it: it is there for who wants to see it.
                    Some(_) => writeln!(md, "- File: `{spec}` (generated model: `{cfg}`)\n"),
                    None => writeln!(md, "- Spec: `{spec}`, config: `{cfg}`\n"),
                };
                if let Some(flow) = &item.flow {
                    if let Some(story) = &flow.story {
                        push_text(&mut md, &story.render());
                    }
                } else if let Some(trace) = &item.trace {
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
                    "| `{}` | {} | {} | {} |",
                    md_cell(&item.name),
                    expected(item),
                    item.distinct_states,
                    item.took()
                );
            }
            md.push('\n');
        }
        let warnings: Vec<String> = (self.checks.iter())
            .filter_map(|c| c.flow.as_ref())
            .flat_map(|f| f.warnings.iter().map(|s| (&f.file, s)))
            .map(|(file, s)| format!("- {}:{} {}\n", md_cell(file), s.line, md_cell(&s.text)))
            .collect();
        if !warnings.is_empty() {
            md.push_str("## Warnings\n\n");
            md.push_str(&warnings.concat());
            md.push('\n');
        }
        let untested: Vec<String> = (self.checks.iter())
            .filter_map(|c| c.flow.as_ref())
            .flat_map(|f| f.untested.iter().map(|s| (&f.file, s)))
            .map(|(file, s)| format!("- {}:{} '{}'\n", md_cell(file), s.line, md_cell(&s.text)))
            .collect();
        if !untested.is_empty() {
            md.push_str("## No mutant breaks these\n\n");
            md.push_str("Nothing shows that these `never` can catch something:\n\n");
            md.push_str(&untested.concat());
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
    write_atomic(&dir.join("check.json"), format!("{json}\n"))?;
    write_atomic(&dir.join("check.md"), output.render_markdown())
}

pub(crate) fn write_atomic(path: &Path, content: impl AsRef<[u8]>) -> Result<()> {
    if let Ok(meta) = std::fs::symlink_metadata(path)
        && meta.file_type().is_symlink()
    {
        bail!("refusing to write through the symlink '{}'", path.display());
    }
    // Two runs may write the same file, and each has to rename its own.
    static WRITTEN: AtomicUsize = AtomicUsize::new(0);
    let mut tmp_name = path.file_name().unwrap_or_default().to_os_string();
    let n = WRITTEN.fetch_add(1, Ordering::Relaxed);
    tmp_name.push(format!(".{}-{n}.tmp", std::process::id()));
    let tmp = path.with_file_name(tmp_name);
    let mut file = File::create(&tmp)
        .with_context(|| format!("failed to create temp file '{}'", tmp.display()))?;
    file.write_all(content.as_ref())
        .with_context(|| format!("failed to write '{}'", tmp.display()))?;
    file.sync_all()
        .with_context(|| format!("failed to sync '{}'", tmp.display()))?;
    drop(file);
    std::fs::rename(&tmp, path).with_context(|| format!("failed to replace '{}'", path.display()))
}
