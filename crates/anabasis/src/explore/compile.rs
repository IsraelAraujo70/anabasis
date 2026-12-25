//! Compiles an explored [`CandidateTrace`] into a validated [`ReproductionSpec`]
//! YAML, including commuting/competing `http_concurrent` steps and strict `formal:` blocks.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, anyhow, bail};

use crate::formal::FormalStatus;
use crate::runner::{Outcome, RunResult};
use crate::spec::{
    BurstAction, FormalMode, FormalSpec, HttpConcurrentExpect, HttpConcurrentStep, HttpExpect,
    HttpStep, MAX_FORMAL_HIDDEN, ObserveSpec, ReproductionSpec, Role, StatusExpect, StatusOneOf,
    Step, refusal_statuses,
};
use crate::synthesize::{
    ActionMap, MappedAction, Observer, TraceTransition, expand_transition_steps,
    format_output_formal_path, interpolate_initial_observe, merge_observations,
    render_and_validate_spec, slugify,
};

use super::driver::{CandidateEvent, CandidateTrace};

/// HTTP client rejection status codes tolerated from losing requests in a
/// competing (non-commuting) concurrent burst.
const COMPETING_BURST_CLIENT_STATUSES: &[u16] = &[400, 404, 409, 412, 422, 429];

/// Starts the name of the step that asks for something the model forbids.
pub(super) const FORBIDDEN_STEP_PREFIX: &str = "forbidden-";

pub(crate) struct CompiledCandidate {
    pub(crate) spec: ReproductionSpec,
    pub(crate) yaml: String,
    pub(super) contested: Vec<Contested>,
}

/// A call of the trace that the service may refuse, though the walk went on as if it had not.
pub(super) struct Contested {
    event: usize,
    /// 1-based step of the spec.
    step: usize,
    /// What its answer says.
    entry: BurstAction,
}

impl CompiledCandidate {
    /// The event of a contested call that was refused before `result` failed. What the walk did
    /// after it was for a state the service was not in, so that failure says nothing.
    pub(super) fn refused_before_failure(&self, result: &RunResult) -> Option<usize> {
        if result.outcome == Outcome::Pass {
            return None;
        }
        let failed = result.formal_report.as_ref().and_then(|report| {
            let is_verdict = matches!(
                report.status,
                FormalStatus::Mismatch | FormalStatus::Invariant
            );
            is_verdict.then(|| {
                report
                    .diagnostics
                    .as_ref()
                    .and_then(|d| d.step_index)
                    .unwrap_or(0)
            })
        });
        let refused = |c: &&Contested| {
            let mut seen = result.observations.iter();
            let status = seen
                .find(|o| o.step_index == c.step)
                .and_then(|o| o.statuses.first());
            c.step < self.spec.steps.len()
                && failed.is_none_or(|step| step > c.step)
                && status.is_some_and(|s| c.entry.happened(*s) == Some(false))
        };
        self.contested.iter().find(refused).map(|c| c.event)
    }
}

pub(crate) fn compile_candidate_trace(
    trace: &CandidateTrace,
    action_map: &ActionMap,
    spec_id: &str,
    title: &str,
    out_hint: Option<&Path>,
    search_roots: &[PathBuf],
) -> Result<CompiledCandidate> {
    let mut steps: Vec<Step> = Vec::new();
    let mut step_counter = 0usize;

    let initial = action_map
        .formal
        .initial
        .as_ref()
        .map(|obs| interpolate_initial_observe(obs, &trace.initial_state))
        .transpose()?;

    let mut observer = Observer::new(action_map);
    let (mut silent_run, mut longest_silent_run) = (0, 0);
    let action_of = |tr: &TraceTransition| {
        action_map
            .actions
            .get(&tr.action)
            .ok_or_else(|| anyhow!("action '{}' is not in the action map", tr.action))
    };

    let mut contested_calls = Vec::new();
    for (position, event) in trace.events.iter().enumerate() {
        match event {
            CandidateEvent::Forbidden {
                transition, proven, ..
            } => {
                if !proven {
                    // The service may have done any number of internal steps by now, and then be
                    // right to accept the call.
                    longest_silent_run = MAX_FORMAL_HIDDEN as usize;
                }
                step_counter += 1;
                let action = action_of(transition)?;
                let expanded = expand_transition_steps(step_counter, transition, action)?;
                let Some(Step::Http(http)) = expanded.into_iter().next() else {
                    bail!(
                        "forbidden call '{}' did not expand to an HTTP step",
                        transition.action
                    );
                };
                let observe = observer.after_refusal(&http, &transition.state)?;
                steps.push(Step::Http(forbidden_step(
                    http, transition, action, observe, *proven,
                )));
            }
            CandidateEvent::Sequential {
                transition,
                contested,
                ..
            } => {
                step_counter += 1;
                if *contested {
                    let action = action_of(transition)?;
                    let expanded = expand_transition_steps(step_counter, transition, action)?;
                    let Some(Step::Http(http)) = expanded.into_iter().next() else {
                        bail!("contested call '{}' is not a request", transition.action);
                    };
                    let observe = observer.after_refusal(&http, &transition.state)?;
                    let entry = BurstAction {
                        refused_when_disabled: true,
                        ..transition.burst_action(action, &http.expect.status)
                    };
                    steps.push(Step::Http(contested_step(http, entry.clone(), observe)));
                    contested_calls.push(Contested {
                        event: position,
                        step: steps.len(),
                        entry,
                    });
                    silent_run = 0;
                    continue;
                }
                let done = observer.steps(step_counter, transition)?;
                silent_run = if done.is_empty() { silent_run + 1 } else { 0 };
                longest_silent_run = longest_silent_run.max(silent_run);
                steps.extend(done);
            }
            CandidateEvent::ConcurrentBurst {
                transitions,
                commuting,
                contested,
                ..
            } => {
                silent_run = 0;
                let burst_start = step_counter + 1;
                let mut http_steps: Vec<HttpStep> = Vec::with_capacity(transitions.len());
                let mut burst: Vec<BurstAction> = Vec::with_capacity(transitions.len());
                for tr in transitions {
                    step_counter += 1;
                    let tpl = action_of(tr)?;
                    let expanded = observer.steps(step_counter, tr)?;
                    if expanded.len() == 1
                        && let Step::Http(h) = expanded.into_iter().next().unwrap()
                    {
                        burst.push(BurstAction {
                            refused_when_disabled: *contested,
                            ..tr.entry_of(tpl, &h)
                        });
                        http_steps.push(h);
                    } else {
                        bail!(
                            "concurrent burst action '{}' did not expand to a single HTTP step",
                            tr.action
                        );
                    }
                }
                steps.push(Step::HttpConcurrent(build_concurrent_step(
                    burst_start,
                    step_counter,
                    burst,
                    &http_steps,
                    *commuting,
                )));
            }
        }
    }

    if steps.is_empty() {
        bail!("explored trace produced 0 concrete steps");
    }

    let mut formal = build_explore_formal_spec(
        action_map,
        trace,
        longest_silent_run,
        out_hint,
        search_roots,
    );
    if initial.is_some() {
        formal.initial = initial;
    }

    let source = action_map
        .source
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| {
            let model_name = trace
                .spec_path
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or(&trace.root_name);
            format!("{model_name} / explore")
        });

    let mut spec = ReproductionSpec {
        id: spec_id.to_string(),
        title: title.to_string(),
        source,
        tags: vec!["explore".to_string()],
        requires: action_map.requires.clone(),
        formal: Some(formal),
        steps,
    };
    observer.finish(&mut spec)?;

    let yaml = render_and_validate_spec(&spec)?;
    let validated = ReproductionSpec::parse_str(&yaml)
        .context("internal error: compiled explore YAML failed ReproductionSpec::parse_str")?;

    Ok(CompiledCandidate {
        spec: validated,
        yaml,
        contested: contested_calls,
    })
}

/// The step that asks for `transition`, which the model forbids. It is a proof: a 5xx fails it, and
/// so does a 2xx that the checker cannot tie to an allowed effect. When it is not `proven` that the
/// model forbids it, the answer it gives where it is allowed is accepted too, for the checker to tie.
fn forbidden_step(
    http: HttpStep,
    transition: &TraceTransition,
    tpl: &MappedAction,
    observe: Option<ObserveSpec>,
    proven: bool,
) -> HttpStep {
    let burst = transition.burst_action(tpl, &http.expect.status);
    let mut one_of = refusal_statuses(tpl.refused.as_deref());
    // With an observation, the checker judges a 2xx together with the state after it.
    if observe.is_some() || tpl.effect_optional {
        one_of.splice(0..0, 200..300);
    }
    if !proven {
        // The model may allow it by now, and then its own answer is right.
        let own = (100..600).filter(|s| http.expect.status.accepts(*s));
        one_of.extend(own.filter(|s| !one_of.contains(s)).collect::<Vec<_>>());
    }
    HttpStep {
        name: format!("{FORBIDDEN_STEP_PREFIX}{}", http.name),
        role: Role::Proof,
        expect: HttpExpect {
            status: StatusExpect::OneOf(StatusOneOf { one_of }),
            headers: Vec::new(),
            raw: None,
            body: Vec::new(),
        },
        save: BTreeMap::new(),
        // The checker has to see a call that only it can judge, also when no value can be read.
        observe: observe
            .or_else(|| (!proven).then(ObserveSpec::default))
            .map(|obs| ObserveSpec {
                burst: vec![Some(burst)],
                ..obs
            }),
        ..http
    }
}

/// A call that one of the service's internal actions may have disabled by now, so a refusal may be
/// right too. The checker still ties the answer to what happened, and a refusal to a state in which
/// the call was disabled.
fn contested_step(http: HttpStep, entry: BurstAction, observe: Option<ObserveSpec>) -> HttpStep {
    let mut one_of = match &http.expect.status {
        StatusExpect::Single(status) => vec![*status],
        StatusExpect::OneOf(list) => list.one_of.clone(),
    };
    for status in refusal_statuses(entry.refused.as_deref()) {
        if !one_of.contains(&status) {
            one_of.push(status);
        }
    }
    HttpStep {
        expect: HttpExpect {
            status: StatusExpect::OneOf(StatusOneOf { one_of }),
            headers: Vec::new(),
            raw: None,
            body: Vec::new(),
        },
        save: BTreeMap::new(),
        observe: Some(ObserveSpec {
            burst: vec![Some(entry)],
            ..observe.unwrap_or_default()
        }),
        ..http
    }
}

fn build_concurrent_step(
    burst_start: usize,
    burst_end: usize,
    burst: Vec<BurstAction>,
    http_steps: &[HttpStep],
    commuting: bool,
) -> HttpConcurrentStep {
    let distinct_actions: Vec<String> = burst
        .iter()
        .map(|b| slugify(&b.action))
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    let label = distinct_actions.join("-");
    let name = format!("concurrent-{label}-{burst_start}-to-{burst_end}");

    let role = if http_steps.iter().any(|h| h.role == Role::Proof) {
        Role::Proof
    } else {
        Role::Setup
    };

    let requests = http_steps.iter().map(HttpStep::as_request).collect();

    let mut all_statuses: BTreeSet<u16> = BTreeSet::new();
    let mut all_single = true;
    let mut counts: BTreeMap<u16, usize> = BTreeMap::new();
    for h in http_steps {
        match &h.expect.status {
            StatusExpect::Single(code) => {
                all_statuses.insert(*code);
                *counts.entry(*code).or_insert(0) += 1;
            }
            StatusExpect::OneOf(list) => {
                all_single = false;
                for &code in &list.one_of {
                    all_statuses.insert(code);
                }
            }
        }
    }

    let (status, counts) = if commuting {
        let status = if all_statuses.len() == 1 {
            StatusExpect::Single(*all_statuses.iter().next().expect("non-empty statuses"))
        } else {
            StatusExpect::OneOf(StatusOneOf {
                one_of: all_statuses.into_iter().collect(),
            })
        };
        if !all_single {
            counts.clear();
        }
        (status, counts)
    } else {
        // Competing burst: winners return template status(es), losers return 4xx conflict/rejection
        // or a status their action declares as a refusal.
        all_statuses.extend(burst.iter().flat_map(|b| b.refused.iter().flatten()));
        let contested = burst.iter().filter(|b| b.refused_when_disabled);
        all_statuses.extend(contested.flat_map(|b| refusal_statuses(b.refused.as_deref())));
        for &code in COMPETING_BURST_CLIENT_STATUSES {
            all_statuses.insert(code);
        }
        let status = StatusExpect::OneOf(StatusOneOf {
            one_of: all_statuses.into_iter().collect(),
        });
        (status, BTreeMap::new())
    };

    // Merge post-burst observations and replace action/params with the burst's actions, so
    // `everystate::conform` accepts any order of the ones that were answered with a success, and
    // nothing else.
    let mut observe = merge_observations(http_steps.iter().filter_map(|h| h.observe.as_ref()));
    if let Some(obs) = &mut observe {
        obs.action = None;
        obs.params = None;
        obs.burst = burst.into_iter().map(Some).collect();
    }

    HttpConcurrentStep {
        name,
        role,
        requests,
        expect: HttpConcurrentExpect {
            status,
            counts,
            // Intermediate response snapshots depend on thread scheduling order;
            // settled post-burst state is verified via `observe:` + `formal:`.
            body: Vec::new(),
            responses: Vec::new(),
        },
        interleave: None,
        observe,
    }
}

fn build_explore_formal_spec(
    action_map: &ActionMap,
    trace: &CandidateTrace,
    silent_run: usize,
    out_hint: Option<&Path>,
    search_roots: &[PathBuf],
) -> FormalSpec {
    let spec = format_output_formal_path(&trace.spec_path, out_hint, search_roots);
    let cfg = trace
        .cfg_path
        .as_deref()
        .map(|p| format_output_formal_path(p, out_hint, search_roots));

    FormalSpec {
        // Explore always enforces strict formal conformance!
        mode: FormalMode::Strict,
        ..action_map.formal_spec(spec, cfg, silent_run)
    }
}
