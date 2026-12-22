use std::collections::{BTreeMap, BTreeSet};
use std::fs::File;
use std::io::Write;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use everystate::conform::{
    BehaviorStep, ConformOptions, Json as EverystateJson, MAX_BURST, Report as EverystateReport,
    check_trace, to_json,
};
use everystate::eval::StateRef;
use everystate::model::{Action, Model};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Number, Value};

use crate::config::FormalDefaults;
use crate::redact;
use crate::spec::{Actor, FormalMode, FormalSpec};

use super::model::{FormalLoadError, FormalLoadErrorKind, LoadedModel, display_path, load_model};
use super::projection::{ObservedBurstAction, ProjectedObservation};
use super::run_in_everystate_thread;

// -----------------------------------------------------------------------------
// Trace conformance checker (`check_formal_trace` -> `FormalReport` / `formal.json`)
// -----------------------------------------------------------------------------

/// Conformance status emitted by `everystate::conform::check_trace`.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
pub enum FormalStatus {
    #[serde(rename = "conforms")]
    Conforms,
    #[serde(rename = "mismatch")]
    Mismatch,
    #[serde(rename = "invariant")]
    Invariant,
    #[serde(rename = "limit")]
    Limit,
    #[serde(rename = "trace-error")]
    TraceError,
    #[serde(rename = "assumption")]
    Assumption,
    #[serde(rename = "error")]
    Error,
}

impl FormalStatus {
    fn from_everystate(status: &str) -> Self {
        match status {
            "conforms" => Self::Conforms,
            "mismatch" => Self::Mismatch,
            // "property": a `PROPERTY` of the configuration about one step
            // (`[][A]_v`) or the initial state; the report names it.
            "invariant" | "property" => Self::Invariant,
            "limit" => Self::Limit,
            "trace-error" => Self::TraceError,
            "assumption" => Self::Assumption,
            _ => Self::Error,
        }
    }
}

/// Pure impact of a formal check result on the enclosing run/pair/mutant verdict.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum VerdictEffect {
    Pass,
    Fail,
    Inconclusive,
    Advisory,
}

/// Computes the verdict impact for a given `(mode, status)` pair.
pub fn verdict_effect_for(mode: FormalMode, status: FormalStatus) -> VerdictEffect {
    if mode == FormalMode::Advisory {
        return VerdictEffect::Advisory;
    }
    match status {
        FormalStatus::Conforms => VerdictEffect::Pass,
        FormalStatus::Mismatch | FormalStatus::Invariant => VerdictEffect::Fail,
        FormalStatus::Limit
        | FormalStatus::TraceError
        | FormalStatus::Assumption
        | FormalStatus::Error => VerdictEffect::Inconclusive,
    }
}

/// One state in the witness behavior reconstructed by `everystate::conform`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct FormalBehaviorStep {
    /// 1-based position in the behavior witness.
    pub index: usize,
    /// TLA+ action operator name (`None` for the initial state or stuttering).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub action: Option<String>,
    /// Full instantiated action label with parameters (e.g. `"OpenAndDebit(t1)"`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub action_label: Option<String>,
    /// `true` when matched via stuttering (unchanged state, no action taken).
    pub stutter: bool,
    /// `true` for a step the checker inferred: no observation shows it happened.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub inferred: bool,
    /// `true` for a step that the test took in place of something outside the service.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub simulated: bool,
    /// 1-based observation index matched by this state (`None` for hidden steps).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub observation_index: Option<usize>,
    /// 1-based concrete reproduction step index (`None` for initial/hidden steps).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub step_index: Option<usize>,
    /// Concrete reproduction step name (`None` for initial/hidden steps).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub step_name: Option<String>,
    /// Full TLA+ state projected to JSON via `everystate::conform::to_json`.
    pub state: BTreeMap<String, Value>,
}

/// Single variable discrepancy inside [`FormalNearest`].
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct FormalDiff {
    pub var: String,
    pub observed: Value,
    pub expected: Value,
}

/// Closest allowed spec step near a failing observation.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct FormalNearest {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub action: Option<String>,
    pub differs: Vec<FormalDiff>,
}

/// Spec transition enabled at the failure frontier.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct FormalEnabled {
    pub action: String,
    pub produces: BTreeMap<String, Value>,
    pub matches_state: bool,
}

/// Failure/limit/invariant diagnostics attached to [`FormalReport`].
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct FormalDiagnostics {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failed_observation_index: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failed_observation: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub step_index: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub step_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub invariant_name: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub before: Vec<BTreeMap<String, Value>>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub nearest: Vec<FormalNearest>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub enabled: Vec<FormalEnabled>,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub enabled_more: usize,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub hints: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub notes: Vec<String>,
}

fn is_zero(n: &usize) -> bool {
    *n == 0
}

/// Complete formal verification report serialized to `formal.json`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct FormalReport {
    pub spec_path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cfg_path: Option<String>,
    pub mode: FormalMode,
    pub status: FormalStatus,
    pub verdict_effect: VerdictEffect,
    pub message: String,
    pub observations: usize,
    pub matched: usize,
    pub candidates: usize,
    pub declared_actions: Vec<String>,
    /// Actions of the observed steps in `behavior`.
    pub covered_actions: Vec<String>,
    /// Actions that appear in `behavior` only as inferred steps. They are not coverage.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub inferred_actions: Vec<String>,
    /// Actions that only the test itself did, standing in for something outside the service. They
    /// are not coverage either.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub simulated_actions: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub behavior: Vec<FormalBehaviorStep>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub diagnostics: Option<FormalDiagnostics>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub trace_jsonl: Vec<String>,
}

impl FormalReport {
    /// Pure helper returning this report's impact on the run verdict.
    pub fn verdict_effect(&self) -> VerdictEffect {
        verdict_effect_for(self.mode, self.status)
    }

    /// Builds a [`FormalReport`] representing a model-loading/compilation error.
    pub fn from_load_error(
        spec_path: impl Into<String>,
        mode: FormalMode,
        err: &FormalLoadError,
    ) -> Self {
        let status = FormalStatus::Error;
        Self {
            spec_path: spec_path.into(),
            cfg_path: None,
            mode,
            status,
            verdict_effect: verdict_effect_for(mode, status),
            message: err.to_string(),
            observations: 0,
            matched: 0,
            candidates: 0,
            declared_actions: Vec::new(),
            covered_actions: Vec::new(),
            inferred_actions: Vec::new(),
            simulated_actions: Vec::new(),
            behavior: Vec::new(),
            diagnostics: None,
            trace_jsonl: Vec::new(),
        }
    }

    /// Returns a copy of this report with all external strings and dynamic JSON
    /// values passed through the single-exit [`crate::redact`] pipeline.
    pub fn redacted(&self, secrets: &[String]) -> Self {
        Self {
            spec_path: redact::text(&self.spec_path, secrets),
            cfg_path: self.cfg_path.as_deref().map(|p| redact::text(p, secrets)),
            mode: self.mode,
            status: self.status,
            verdict_effect: self.verdict_effect,
            message: redact::text(&self.message, secrets),
            observations: self.observations,
            matched: self.matched,
            candidates: self.candidates,
            declared_actions: self
                .declared_actions
                .iter()
                .map(|a| redact::text(a, secrets))
                .collect(),
            covered_actions: self
                .covered_actions
                .iter()
                .map(|a| redact::text(a, secrets))
                .collect(),
            inferred_actions: self
                .inferred_actions
                .iter()
                .map(|a| redact::text(a, secrets))
                .collect(),
            simulated_actions: self
                .simulated_actions
                .iter()
                .map(|a| redact::text(a, secrets))
                .collect(),
            behavior: self
                .behavior
                .iter()
                .map(|step| FormalBehaviorStep {
                    index: step.index,
                    action: step.action.as_deref().map(|a| redact::text(a, secrets)),
                    action_label: step
                        .action_label
                        .as_deref()
                        .map(|a| redact::text(a, secrets)),
                    stutter: step.stutter,
                    inferred: step.inferred,
                    simulated: step.simulated,
                    observation_index: step.observation_index,
                    step_index: step.step_index,
                    step_name: step.step_name.as_deref().map(|n| redact::text(n, secrets)),
                    state: redact_state_map(&step.state, secrets),
                })
                .collect(),
            diagnostics: self.diagnostics.as_ref().map(|diag| FormalDiagnostics {
                failed_observation_index: diag.failed_observation_index,
                failed_observation: diag
                    .failed_observation
                    .as_ref()
                    .map(|v| redact::value(v, secrets)),
                step_index: diag.step_index,
                step_name: diag.step_name.as_deref().map(|n| redact::text(n, secrets)),
                invariant_name: diag
                    .invariant_name
                    .as_deref()
                    .map(|n| redact::text(n, secrets)),
                before: diag
                    .before
                    .iter()
                    .map(|m| redact_state_map(m, secrets))
                    .collect(),
                nearest: diag
                    .nearest
                    .iter()
                    .map(|n| FormalNearest {
                        action: n.action.as_deref().map(|a| redact::text(a, secrets)),
                        differs: n
                            .differs
                            .iter()
                            .map(|d| FormalDiff {
                                var: redact::text(&d.var, secrets),
                                observed: redact::value(&d.observed, secrets),
                                expected: redact::value(&d.expected, secrets),
                            })
                            .collect(),
                    })
                    .collect(),
                enabled: diag
                    .enabled
                    .iter()
                    .map(|e| FormalEnabled {
                        action: redact::text(&e.action, secrets),
                        produces: redact_state_map(&e.produces, secrets),
                        matches_state: e.matches_state,
                    })
                    .collect(),
                enabled_more: diag.enabled_more,
                hints: diag
                    .hints
                    .iter()
                    .map(|h| redact::text(h, secrets))
                    .collect(),
                notes: diag
                    .notes
                    .iter()
                    .map(|n| redact::text(n, secrets))
                    .collect(),
            }),
            trace_jsonl: self
                .trace_jsonl
                .iter()
                .map(|line| redact_jsonl_line(line, secrets))
                .collect(),
        }
    }
}

pub(super) fn redact_state_map(
    map: &BTreeMap<String, Value>,
    secrets: &[String],
) -> BTreeMap<String, Value> {
    let as_obj: Map<String, Value> = map.iter().map(|(k, v)| (k.clone(), v.clone())).collect();
    match redact::value(&Value::Object(as_obj), secrets) {
        Value::Object(redacted) => redacted.into_iter().collect(),
        _ => BTreeMap::new(),
    }
}

fn redact_jsonl_line(line: &str, secrets: &[String]) -> String {
    match serde_json::from_str::<Value>(line) {
        Ok(v) => serde_json::to_string(&redact::value(&v, secrets))
            .unwrap_or_else(|_| redact::text(line, secrets)),
        Err(_) => redact::text(line, secrets),
    }
}

/// Computes the effective [`ConformOptions`] by merging `FormalSpec` overrides
/// on top of `FormalDefaults`. Always enables `behavior: true`.
pub fn effective_conform_options(formal: &FormalSpec, defaults: &FormalDefaults) -> ConformOptions {
    ConformOptions {
        hidden: formal.hidden.unwrap_or(defaults.default_hidden),
        hidden_actions: Some(formal.hidden_actions.clone()),
        stutter: formal.stutter.unwrap_or(defaults.default_stutter),
        limit: formal.limit.unwrap_or(defaults.default_limit),
        behavior: true,
        constraints: formal.constraints.unwrap_or(true),
    }
}

/// Checks `observations` against an already-loaded [`LoadedModel`] on the
/// current thread.
pub fn check_formal_trace_on_model(
    loaded: &LoadedModel,
    formal: &FormalSpec,
    defaults: &FormalDefaults,
    observations: &[ProjectedObservation],
) -> Result<FormalReport> {
    let trace_lines: Vec<String> = observations
        .iter()
        .map(ProjectedObservation::to_jsonl_line)
        .collect::<Result<_>>()?;
    let jsonl = trace_lines.join("\n");
    let opts = effective_conform_options(formal, defaults);
    let mut raw_report = check_trace(&loaded.model, &jsonl, &opts);
    let mut observations = observations.to_vec();
    while raw_report.status == "mismatch"
        && let Some((index, _, _)) = &raw_report.failed
        && let Some((earlier, report)) =
            already_happened(&loaded.model, &observations, *index - 1, &opts)?
    {
        observations = earlier;
        raw_report = report;
    }
    if raw_report.status == "mismatch"
        && let Some((index, _, _)) = &raw_report.failed
        && let Some((message, hint)) =
            explain_answers(&loaded.model, &observations[..*index], &opts)?
    {
        raw_report.message = message;
        raw_report.hints.extend(hint.map(str::to_string));
    }
    Ok(build_formal_report(
        loaded,
        formal.mode,
        &observations,
        trace_lines,
        &raw_report,
    ))
}

/// An internal action does not wait for the read that names it: the service may have done it before
/// an earlier observation, unobserved. When `trace` fails at `at` because of that, returns it with
/// the action in the latest observation where it fits, and the report of the check. The action
/// still has to have happened.
fn already_happened(
    model: &Model,
    trace: &[ProjectedObservation],
    at: usize,
    opts: &ConformOptions,
) -> Result<Option<(Vec<ProjectedObservation>, EverystateReport)>> {
    let Some(action) = &trace[at].action else {
        return Ok(None);
    };
    let internal = opts.hidden_actions.iter().flatten().any(|a| a == action);
    if !internal || opts.hidden == 0 || trace[at].actors != [Actor::Reader] {
        return Ok(None);
    }
    let entry = |action: &str, params: &Option<Value>, happened| {
        Some(ObservedBurstAction {
            action: action.to_string(),
            params: params.clone(),
            happened: Some(happened),
            when_disabled: false,
            answer: None,
            named_at: None,
        })
    };
    let mut done = entry(action, &trace[at].params, true);
    if let Some(done) = &mut done {
        done.named_at = Some(at + 1);
    }
    let mut moved = trace.to_vec();
    moved[at].burst = vec![entry(action, &trace[at].params, false)];
    moved[at].action = None;
    moved[at].params = None;
    for earlier in (0..at).rev() {
        let mut candidate = moved.clone();
        let obs = &mut candidate[earlier];
        if let Some(own) = obs.action.take() {
            obs.burst = vec![entry(&own, &obs.params.take(), true)];
        }
        // (the first observation, when it names nothing, is the initial state)
        if (earlier == 0 && obs.burst.is_empty()) || obs.burst.len() >= MAX_BURST {
            continue;
        }
        obs.actors.resize(obs.burst.len(), Actor::Service);
        obs.burst.push(done.clone());
        obs.actors.push(Actor::Reader);
        let lines: Vec<String> = candidate
            .iter()
            .map(ProjectedObservation::to_jsonl_line)
            .collect::<Result<_>>()?;
        let report = check_trace(model, &lines.join("\n"), opts);
        if report.matched > at {
            return Ok(Some((candidate, report)));
        }
    }
    Ok(None)
}

/// Names the requests whose answer does not agree with what happened, when the last observation of
/// `trace` failed because of them: the smallest set of answers found, dropping them one at a time,
/// without which it conforms. Returns the message, and a hint when there is one to give.
fn explain_answers(
    model: &Model,
    trace: &[ProjectedObservation],
    opts: &ConformOptions,
) -> Result<Option<(String, Option<&'static str>)>> {
    const OPTIONAL: &str = "If a 2xx of this action may come without its effect (an idempotent replay, or a 202 answered before the work is done), declare effect_optional: true on it.";
    let Some((last, before)) = trace.split_last() else {
        return Ok(None);
    };
    if last.burst.iter().flatten().all(|b| b.happened.is_none()) {
        return Ok(None);
    }
    let mut lines: Vec<String> = before
        .iter()
        .map(ProjectedObservation::to_jsonl_line)
        .collect::<Result<_>>()?;
    let mut conforms = |obs: &ProjectedObservation| -> Result<bool> {
        lines.push(obs.to_jsonl_line()?);
        let matched = check_trace(model, &lines.join("\n"), opts).matched;
        lines.pop();
        Ok(matched == trace.len())
    };

    let mut relaxed = last.clone();
    for entry in relaxed.burst.iter_mut().flatten() {
        entry.happened = None;
    }
    if !conforms(&relaxed)? {
        // Whatever the answers, the state is wrong.
        return Ok(match last.burst.as_slice() {
            [Some(only)] => only.answer.map(|(_, status)| {
                let message = format!(
                    "The request for {} answered {status}, and the observed values are neither the ones before it nor the ones the spec allows after it.",
                    only.label()
                );
                (message, None)
            }),
            _ => None,
        });
    }

    // Refused for no reason the model knows.
    let mut unfounded = last.clone();
    for entry in unfounded.burst.iter_mut().flatten() {
        entry.when_disabled = false;
    }
    if unfounded != *last && conforms(&unfounded)? {
        let mut calls = Vec::new();
        for (i, entry) in last.burst.iter().enumerate() {
            let Some(entry) = entry.as_ref().filter(|b| b.when_disabled) else {
                continue;
            };
            let mut alone = unfounded.clone();
            alone.burst[i] = Some(entry.clone());
            if let Some((_, status)) = entry.answer
                && !conforms(&alone)?
            {
                calls.push(format!("{} answered {status}", entry.label()));
            }
        }
        if calls.is_empty() {
            let refused = last.burst.iter().flatten().filter(|b| b.when_disabled);
            let labels: Vec<String> = refused
                .filter(|b| b.happened == Some(false))
                .map(ObservedBurstAction::label)
                .collect();
            let message = format!(
                "Wrong answer: {} were all refused. The spec may have had each one disabled, but not all of them on the way to what was observed.",
                labels.join(", ")
            );
            return Ok(Some((message, None)));
        }
        let message = format!(
            "Wrong answer: {}, but the spec allows it in every state the service can have been in since the observation before: nothing observed explains the refusal.",
            calls.join("; ")
        );
        return Ok(Some((message, None)));
    }

    let mut wrong = Vec::new();
    let mut hint = None;
    for (i, entry) in last.burst.iter().enumerate() {
        let Some(entry) = entry else { continue };
        relaxed.burst[i] = Some(entry.clone());
        if conforms(&relaxed)? {
            continue;
        }
        relaxed.burst[i] = Some(ObservedBurstAction {
            happened: None,
            ..entry.clone()
        });
        let Some((request, status)) = entry.answer else {
            continue;
        };
        let what = if entry.happened == Some(true) {
            hint = Some(OPTIONAL);
            "did not take effect"
        } else {
            "took effect"
        };
        wrong.push(format!(
            "request {request} answered {status}, but its action {} {what}",
            entry.label()
        ));
    }
    Ok((!wrong.is_empty()).then(|| (format!("Wrong answer: {}.", wrong.join("; ")), hint)))
}

/// Loads the TLA+ model and checks `observations` inside a fresh, isolated
/// `everystate::arena::run` worker thread.
pub fn check_formal_trace(
    formal: &FormalSpec,
    defaults: &FormalDefaults,
    search_roots: &[PathBuf],
    observations: &[ProjectedObservation],
) -> std::result::Result<FormalReport, FormalLoadError> {
    let formal = formal.clone();
    let defaults = defaults.clone();
    let search_roots = search_roots.to_vec();
    let observations = observations.to_vec();

    run_in_everystate_thread(move || {
        let loaded = load_model(&formal, &defaults, &search_roots)?;
        check_formal_trace_on_model(&loaded, &formal, &defaults, &observations).map_err(|e| {
            FormalLoadError::new(
                FormalLoadErrorKind::InternalError,
                format!("failed to serialize formal trace: {e:#}"),
            )
            .with_path(&loaded.spec_path)
        })
    })
}

/// Redacts `report` with `secrets` and writes `formal.json` atomically
/// (`<name>.tmp` + `sync_all` + `rename`).
pub fn write_formal_report(path: &Path, report: &FormalReport, secrets: &[String]) -> Result<()> {
    let redacted = report.redacted(secrets);
    let rendered = serde_json::to_string_pretty(&redacted)
        .context("failed to serialize formal report to JSON")?;

    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent).with_context(|| {
            format!(
                "failed to create parent directory for {}",
                display_path(path)
            )
        })?;
    }

    let mut tmp_name = path.file_name().unwrap_or_default().to_os_string();
    tmp_name.push(".tmp");
    let tmp_path = path.with_file_name(tmp_name);
    let mut tmp = File::create(&tmp_path).with_context(|| {
        format!(
            "failed to create temp formal report at {}",
            display_path(&tmp_path)
        )
    })?;
    writeln!(tmp, "{rendered}")?;
    tmp.sync_all()?;
    drop(tmp);
    std::fs::rename(&tmp_path, path).with_context(|| {
        format!(
            "failed to replace formal report {} from {}",
            display_path(path),
            display_path(&tmp_path)
        )
    })?;
    Ok(())
}

fn build_formal_report(
    loaded: &LoadedModel,
    mode: FormalMode,
    observations: &[ProjectedObservation],
    trace_jsonl: Vec<String>,
    raw: &EverystateReport,
) -> FormalReport {
    let model = &loaded.model;
    let status = FormalStatus::from_everystate(raw.status);
    let declared_actions = collect_declared_actions(model);

    let mut behavior: Vec<FormalBehaviorStep> = raw
        .behavior
        .as_deref()
        .unwrap_or(&[])
        .iter()
        .enumerate()
        .map(|(idx, step)| convert_behavior_step(idx + 1, step, model, observations))
        .collect();

    credit_actions(&mut behavior, observations);

    let actions_where = |wanted: &dyn Fn(&FormalBehaviorStep) -> bool| -> BTreeSet<String> {
        let steps = behavior.iter().filter(|step| wanted(step));
        steps.filter_map(|step| step.action.clone()).collect()
    };
    let covered = actions_where(&|step| !step.inferred && !step.simulated);
    let apart = |actions: BTreeSet<String>| actions.difference(&covered).cloned().collect();
    let inferred_actions = apart(actions_where(&|step| step.inferred));
    let simulated_actions = apart(actions_where(&|step| step.simulated));
    let covered_actions = covered.into_iter().collect();

    let diagnostics = build_diagnostics(status, raw, observations);

    let message = if raw.message.is_empty() && status == FormalStatus::Conforms {
        format!(
            "Trace conforms to {} ({} observation(s) matched; {} candidate state(s)).",
            model.root_name, raw.matched, raw.candidates
        )
    } else {
        raw.message.clone()
    };

    FormalReport {
        spec_path: display_path(&loaded.spec_path),
        cfg_path: loaded.cfg_path.as_deref().map(display_path),
        mode,
        status,
        verdict_effect: verdict_effect_for(mode, status),
        message,
        observations: raw.observations,
        matched: raw.matched,
        candidates: raw.candidates,
        declared_actions,
        covered_actions,
        inferred_actions,
        simulated_actions,
        behavior,
        diagnostics,
        trace_jsonl,
    }
}

/// Says which observed steps show something the service did. A step the test took itself does not.
/// One named by a read does only if a value read is new and is what the action made it: a `SELECT`
/// that would have given the same answer without the action shows nothing. One the service was
/// asked for does, by its answer, unless it takes unobserved steps, which undo it or which it undoes,
/// to explain that nothing it changes looks different.
fn credit_actions(behavior: &mut [FormalBehaviorStep], observations: &[ProjectedObservation]) {
    // Where the behavior is at each observation.
    let mut at = vec![0; observations.len() + 1];
    for (i, step) in behavior.iter().enumerate() {
        if let Some(observation) = step.observation_index {
            at[observation] = i;
        }
    }
    for i in 1..behavior.len() {
        let step = &behavior[i];
        let (Some(label), Some(first), false) =
            (&step.action_label, step.observation_index, step.inferred)
        else {
            continue;
        };
        let state = |i: usize| &behavior[i].state;
        let last = state(at[first - 1]);
        let (actor, named_at) = observations[first - 1].credit(label);
        let inferred = match actor {
            Actor::Test => {
                behavior[i].simulated = true;
                continue;
            }
            Actor::Reader => !(first..=named_at.unwrap_or(first))
                .any(|m| observations[m - 1].shows(last, state(i - 1), state(i), state(at[m]))),
            Actor::Service => {
                let mut others = behavior[at[first - 1] + 1..=at[first].max(i)].iter();
                others.any(|s| s.action.is_some() && s.observation_index.is_none())
                    && observations[first - 1].hides(last, state(i - 1), state(i), state(at[first]))
            }
        };
        behavior[i].inferred = inferred;
    }
}

fn convert_behavior_step(
    index: usize,
    step: &BehaviorStep,
    model: &Model,
    observations: &[ProjectedObservation],
) -> FormalBehaviorStep {
    let (action, action_label) = match step.action {
        Some(ai) => {
            let act = &model.actions[ai];
            (
                Some(act.part_name().to_string()),
                Some(format_action_label(act)),
            )
        }
        None => (None, None),
    };
    let (observation_index, step_index, step_name) = match step.line {
        Some(line_1based) => {
            let linked = line_1based.checked_sub(1).and_then(|i| observations.get(i));
            (
                Some(line_1based),
                linked.and_then(|o| o.step_index),
                linked.and_then(|o| o.step_name.clone()),
            )
        }
        None => (None, None, None),
    };

    // A step that leads to the first observation happened before anything was observed, unless
    // that observation names what happened.
    let before_first = observation_index == Some(1)
        && observations
            .first()
            .is_some_and(|o| o.action.is_none() && o.burst.is_empty());

    FormalBehaviorStep {
        index,
        inferred: action.is_some() && (observation_index.is_none() || before_first),
        simulated: false,
        action,
        action_label,
        stutter: step.stutter,
        observation_index,
        step_index,
        step_name,
        state: state_to_json_map(model, &step.state),
    }
}

fn build_diagnostics(
    status: FormalStatus,
    raw: &EverystateReport,
    observations: &[ProjectedObservation],
) -> Option<FormalDiagnostics> {
    let has_extra = raw.failed.is_some()
        || raw.name.is_some()
        || !raw.before.is_empty()
        || !raw.nearest.is_empty()
        || !raw.enabled.is_empty()
        || !raw.hints.is_empty()
        || !raw.notes.is_empty();

    if status == FormalStatus::Conforms && !has_extra {
        return None;
    }

    let (failed_observation_index, failed_observation, failed_line) = match &raw.failed {
        Some((obs_idx, line, obs_json)) => (
            Some(*obs_idx),
            Some(everystate_json_to_serde(obs_json)),
            Some(*line),
        ),
        None => {
            let line = raw.line;
            let obs_val = line
                .and_then(|l| l.checked_sub(1))
                .and_then(|i| observations.get(i))
                .map(ProjectedObservation::to_trace_value);
            (line, obs_val, line)
        }
    };

    let linked = failed_line
        .and_then(|l| l.checked_sub(1))
        .and_then(|i| observations.get(i));

    let before = raw.before.iter().map(|pairs| pairs_to_map(pairs)).collect();

    let nearest = raw
        .nearest
        .iter()
        .map(|n| FormalNearest {
            action: n.action.clone(),
            differs: n
                .differs
                .iter()
                .map(|d| FormalDiff {
                    var: d.var.clone(),
                    observed: everystate_json_to_serde(&d.observed),
                    expected: everystate_json_to_serde(&d.expected),
                })
                .collect(),
        })
        .collect();

    let enabled = raw
        .enabled
        .iter()
        .map(|e| FormalEnabled {
            action: e.action.clone(),
            produces: pairs_to_map(&e.produces),
            matches_state: e.matches_state,
        })
        .collect();

    Some(FormalDiagnostics {
        failed_observation_index,
        failed_observation,
        step_index: linked.and_then(|o| o.step_index),
        step_name: linked.and_then(|o| o.step_name.clone()),
        invariant_name: raw.name.clone(),
        before,
        nearest,
        enabled,
        enabled_more: raw.enabled_more,
        hints: raw.hints.clone(),
        notes: raw.notes.clone(),
    })
}

fn pairs_to_map(pairs: &[(String, EverystateJson)]) -> BTreeMap<String, Value> {
    pairs
        .iter()
        .map(|(k, v)| (k.clone(), everystate_json_to_serde(v)))
        .collect()
}

pub(super) fn state_to_json_map(model: &Model, state: &StateRef) -> BTreeMap<String, Value> {
    model
        .vars
        .iter()
        .enumerate()
        .map(|(i, var)| {
            let val = state.get(i);
            (
                var.name.to_string(),
                everystate_json_to_serde(&to_json(&val)),
            )
        })
        .collect()
}

fn everystate_json_to_serde(j: &EverystateJson) -> Value {
    match j {
        EverystateJson::Null => Value::Null,
        EverystateJson::Bool(b) => Value::Bool(*b),
        EverystateJson::Int(i) => Value::Number((*i).into()),
        EverystateJson::Num(f) => Number::from_f64(*f)
            .map(Value::Number)
            .unwrap_or(Value::Null),
        EverystateJson::Str(s) => Value::String(s.clone()),
        EverystateJson::Arr(items) => {
            Value::Array(items.iter().map(everystate_json_to_serde).collect())
        }
        EverystateJson::Obj(entries) => {
            let mut map = Map::with_capacity(entries.len());
            for (k, v) in entries {
                map.insert(k.clone(), everystate_json_to_serde(v));
            }
            Value::Object(map)
        }
    }
}

pub(crate) fn collect_declared_actions(model: &Model) -> Vec<String> {
    model
        .actions
        .iter()
        .map(|a| a.part_name().to_string())
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect()
}

pub(super) fn format_action_label(action: &Action) -> String {
    format!("{}{}", action.part_name(), action.part_params())
}
