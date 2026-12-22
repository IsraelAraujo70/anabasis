//! Compiles an explored [`CandidateTrace`] into a validated [`ReproductionSpec`]
//! YAML, including commuting/competing `http_concurrent` steps and strict `formal:` blocks.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, anyhow, bail};
use everystate::conform::REST_KEY;
use serde_json::Value;

use crate::json_match::placeholders;
use crate::spec::{
    BurstAction, FormalMode, FormalSpec, HttpConcurrentExpect, HttpConcurrentStep, HttpExpect,
    HttpStep, ObserveSpec, ReproductionSpec, Role, StatusExpect, StatusOneOf, Step,
    is_projection_descriptor, refusal_statuses,
};
use crate::synthesize::{
    ActionMap, ActionTemplate, TraceTransition, compact_spec_observations, expand_transition_steps,
    format_output_formal_path, interpolate_initial_observe, merge_observations,
    render_and_validate_spec, slugify,
};

use super::driver::{CandidateEvent, CandidateTrace};
use super::forbidden::saved_vars;

/// HTTP client rejection status codes tolerated from losing requests in a
/// competing (non-commuting) concurrent burst.
const COMPETING_BURST_CLIENT_STATUSES: &[u16] = &[400, 404, 409, 412, 422, 429];

/// Starts the name of the step that asks for something the model forbids.
pub(super) const FORBIDDEN_STEP_PREFIX: &str = "forbidden-";

pub(crate) struct CompiledCandidate {
    pub(crate) spec: ReproductionSpec,
    pub(crate) yaml: String,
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

    let fallback_initial_obs = action_map
        .formal
        .as_ref()
        .and_then(|f| f.initial.as_ref())
        .map(|obs| interpolate_initial_observe(obs, &trace.initial_state))
        .transpose()?;
    let fallback_concurrent_obs = fallback_initial_obs.clone().or_else(|| {
        action_map
            .formal
            .as_ref()
            .and_then(|f| f.observe_defaults.as_ref())
            .filter(|d| !d.state.is_empty())
            .map(|_| ObserveSpec::default())
    });

    // What a forbidden call may rely on: the variables saved so far, and whether every step so far
    // was observed, without which the checker does not know the state the call is made in.
    let mut saved: BTreeSet<String> = BTreeSet::new();
    let mut all_observed = true;

    for event in &trace.events {
        match event {
            CandidateEvent::Forbidden { transition, .. } => {
                step_counter += 1;
                let tpl = action_map.actions.get(&transition.action).ok_or_else(|| {
                    anyhow!(
                        "action '{}' missing from action_map.actions",
                        transition.action
                    )
                })?;
                let expanded = expand_transition_steps(step_counter, transition, tpl)?;
                let Some(Step::Http(http)) = expanded.into_iter().next() else {
                    bail!(
                        "forbidden call '{}' did not expand to an HTTP step",
                        transition.action
                    );
                };
                let observe = all_observed
                    .then(|| unchanged_state(action_map, transition, &http, &saved))
                    .transpose()?
                    .flatten();
                steps.push(Step::Http(forbidden_step(http, transition, tpl, observe)));
            }
            CandidateEvent::Sequential { transition, .. } => {
                step_counter += 1;
                let tpl = action_map.actions.get(&transition.action).ok_or_else(|| {
                    anyhow!(
                        "action '{}' missing from action_map.actions",
                        transition.action
                    )
                })?;
                let expanded = expand_transition_steps(step_counter, transition, tpl)?;
                saved_vars(&expanded, &mut saved);
                all_observed &= expanded.iter().any(|s| s.observe().is_some());
                steps.extend(expanded);
            }
            CandidateEvent::ConcurrentBurst {
                transitions,
                commuting,
                ..
            } => {
                let burst_start = step_counter + 1;
                let mut http_steps: Vec<HttpStep> = Vec::with_capacity(transitions.len());
                let mut burst: Vec<BurstAction> = Vec::with_capacity(transitions.len());
                for tr in transitions {
                    step_counter += 1;
                    let tpl = action_map.actions.get(&tr.action).ok_or_else(|| {
                        anyhow!("action '{}' missing from action_map.actions", tr.action)
                    })?;
                    let expanded = expand_transition_steps(step_counter, tr, tpl)?;
                    if expanded.len() == 1
                        && let Step::Http(h) = expanded.into_iter().next().unwrap()
                    {
                        burst.push(tr.burst_action(tpl, &h.expect.status));
                        http_steps.push(h);
                    } else {
                        bail!(
                            "concurrent burst action '{}' did not expand to a single HTTP step",
                            tr.action
                        );
                    }
                }
                let concurrent_step = build_concurrent_step(
                    burst_start,
                    step_counter,
                    burst,
                    &http_steps,
                    *commuting,
                    fallback_concurrent_obs.as_ref(),
                );
                all_observed &= concurrent_step.observe.is_some();
                steps.push(Step::HttpConcurrent(concurrent_step));
            }
        }
    }

    if steps.is_empty() {
        bail!("explored trace produced 0 concrete steps");
    }

    let mut formal = build_explore_formal_spec(action_map, trace, out_hint, search_roots)?;
    if let Some(init_obs) = fallback_initial_obs {
        formal.initial = Some(init_obs);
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
    compact_spec_observations(&mut spec);

    let yaml = render_and_validate_spec(&spec)?;
    let validated = ReproductionSpec::parse_str(&yaml)
        .context("internal error: compiled explore YAML failed ReproductionSpec::parse_str")?;

    Ok(CompiledCandidate {
        spec: validated,
        yaml,
    })
}

/// The step that asks for `transition`, which the model forbids. It is a proof: a 5xx fails it, and
/// so does a 2xx that the checker cannot tie to an allowed effect.
fn forbidden_step(
    http: HttpStep,
    transition: &TraceTransition,
    tpl: &ActionTemplate,
    observe: Option<ObserveSpec>,
) -> HttpStep {
    let burst = transition.burst_action(tpl, &http.expect.status);
    let mut one_of = refusal_statuses(tpl.refused.as_deref());
    // With an observation, the checker judges a 2xx together with the state after it.
    if observe.is_some() || tpl.effect_optional {
        one_of.splice(0..0, 200..300);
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
        observe: observe.map(|obs| ObserveSpec {
            burst: vec![Some(burst)],
            ..obs
        }),
        ..http
    }
}

/// Observes the state after a refused call. The template's own `observe` describes a success, so
/// only what comes from probes is kept, and what `formal.initial` observes is added to it. `None`
/// when `observe_defaults`, which every observation inherits, needs more than that.
fn unchanged_state(
    action_map: &ActionMap,
    transition: &TraceTransition,
    http: &HttpStep,
    saved: &BTreeSet<String>,
) -> Result<Option<ObserveSpec>> {
    let formal = action_map.formal.as_ref();
    let mut usable: BTreeSet<&str> = BTreeSet::new();
    for (name, probe) in formal.iter().flat_map(|f| &f.probes) {
        if placeholders(&serde_json::to_string(probe)?).is_subset(saved) {
            usable.insert(name);
        }
    }
    if let Some(defaults) = formal.and_then(|f| f.observe_defaults.as_ref())
        && !(defaults.probes.iter().all(|p| usable.contains(p.as_str()))
            && defaults
                .state
                .values()
                .all(|v| from_probes(v, &usable, saved)))
    {
        return Ok(None);
    }

    let initial = formal
        .and_then(|f| f.initial.as_ref())
        .map(|obs| interpolate_initial_observe(obs, &transition.state))
        .transpose()?;
    let mut kept: Vec<ObserveSpec> = Vec::new();
    for mut obs in initial.into_iter().chain(http.observe.clone()) {
        obs.probes.retain(|p| usable.contains(p.as_str()));
        obs.state.retain(|_, v| from_probes(v, &usable, saved));
        kept.push(obs);
    }
    let merged = merge_observations(kept.iter()).unwrap_or_default();
    Ok(Some(ObserveSpec {
        action: None,
        params: None,
        ..merged
    }))
}

/// Whether every value of a state projection is read by one of `probes`, with variables in `saved`.
fn from_probes(expr: &Value, probes: &BTreeSet<&str>, saved: &BTreeSet<String>) -> bool {
    let Value::Object(map) = expr else {
        return false;
    };
    if !placeholders(&expr.to_string()).is_subset(saved) {
        return false;
    }
    if is_projection_descriptor(map) {
        let from = map.get("from").and_then(Value::as_str).unwrap_or_default();
        let probe = from
            .strip_prefix("probe.")
            .and_then(|p| p.split('.').next());
        return probe.is_some_and(|name| probes.contains(name));
    }
    map.iter()
        .all(|(key, value)| key == REST_KEY || from_probes(value, probes, saved))
}

fn build_concurrent_step(
    burst_start: usize,
    burst_end: usize,
    burst: Vec<BurstAction>,
    http_steps: &[HttpStep],
    commuting: bool,
    fallback_initial_obs: Option<&ObserveSpec>,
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
    let mut observe = merge_observations(http_steps.iter().filter_map(|h| h.observe.as_ref()))
        .or_else(|| fallback_initial_obs.cloned());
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
    out_hint: Option<&Path>,
    search_roots: &[PathBuf],
) -> Result<FormalSpec> {
    let tpl = action_map.formal.clone().unwrap_or_default();

    let spec = format_output_formal_path(&trace.spec_path, out_hint, search_roots);
    let cfg = trace
        .cfg_path
        .as_deref()
        .map(|p| format_output_formal_path(p, out_hint, search_roots));

    Ok(FormalSpec {
        spec,
        cfg,
        specification: tpl.specification,
        init: tpl.init,
        next: tpl.next,
        constants: tpl.constants,
        invariants: tpl.invariants,
        hidden: tpl.hidden,
        hidden_actions: tpl.hidden_actions,
        stutter: tpl.stutter,
        limit: tpl.limit,
        constraints: tpl.constraints,
        // Explore always enforces strict formal conformance!
        mode: FormalMode::Strict,
        probes: tpl.probes,
        observe_defaults: tpl.observe_defaults,
        initial: tpl.initial,
    })
}
