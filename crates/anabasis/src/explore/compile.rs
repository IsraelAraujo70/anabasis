//! Compiles an explored [`CandidateTrace`] into a validated [`ReproductionSpec`]
//! YAML, including commuting/competing `http_concurrent` steps and strict `formal:` blocks.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, anyhow, bail};

use crate::spec::{
    FormalMode, FormalSpec, HttpConcurrentExpect, HttpConcurrentStep, HttpStep, MAX_FORMAL_HIDDEN,
    ObserveSpec, ReproductionSpec, Role, StatusExpect, StatusOneOf, Step,
};
use crate::synthesize::{
    ActionMap, TraceTransition, compact_spec_observations, expand_transition_steps,
    format_output_formal_path, interpolate_initial_observe, merge_observations,
    render_and_validate_spec, slugify,
};

use super::driver::{CandidateEvent, CandidateTrace};

/// HTTP client rejection status codes tolerated from losing requests in a
/// competing (non-commuting) concurrent burst.
const COMPETING_BURST_CLIENT_STATUSES: &[u16] = &[400, 404, 409, 412, 422, 429];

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
    let mut max_burst_len = 1usize;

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

    for event in &trace.events {
        match event {
            CandidateEvent::Sequential { transition, .. } => {
                step_counter += 1;
                let tpl = action_map.actions.get(&transition.action).ok_or_else(|| {
                    anyhow!(
                        "action '{}' missing from action_map.actions",
                        transition.action
                    )
                })?;
                let expanded = expand_transition_steps(step_counter, transition, tpl)?;
                steps.extend(expanded);
            }
            CandidateEvent::ConcurrentBurst {
                transitions,
                commuting,
                ..
            } => {
                let burst_start = step_counter + 1;
                let mut http_steps: Vec<HttpStep> = Vec::with_capacity(transitions.len());
                for tr in transitions {
                    step_counter += 1;
                    let tpl = action_map.actions.get(&tr.action).ok_or_else(|| {
                        anyhow!("action '{}' missing from action_map.actions", tr.action)
                    })?;
                    let expanded = expand_transition_steps(step_counter, tr, tpl)?;
                    if expanded.len() == 1
                        && let Step::Http(h) = expanded.into_iter().next().unwrap()
                    {
                        http_steps.push(h);
                    } else {
                        bail!(
                            "concurrent burst action '{}' did not expand to a single HTTP step",
                            tr.action
                        );
                    }
                }
                max_burst_len = max_burst_len.max(http_steps.len());
                let concurrent_step = build_concurrent_step(
                    burst_start,
                    step_counter,
                    transitions,
                    &http_steps,
                    *commuting,
                    fallback_concurrent_obs.as_ref(),
                );
                steps.push(Step::HttpConcurrent(concurrent_step));
            }
        }
    }

    if steps.is_empty() {
        bail!("explored trace produced 0 concrete steps");
    }

    let mut formal =
        build_explore_formal_spec(action_map, trace, out_hint, search_roots, max_burst_len)?;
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

fn build_concurrent_step(
    burst_start: usize,
    burst_end: usize,
    transitions: &[TraceTransition],
    http_steps: &[HttpStep],
    commuting: bool,
    fallback_initial_obs: Option<&ObserveSpec>,
) -> HttpConcurrentStep {
    let distinct_actions: Vec<String> = transitions
        .iter()
        .map(|t| slugify(&t.action))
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
        // Competing burst: winners return template status(es), losers return 4xx conflict/rejection.
        for &code in COMPETING_BURST_CLIENT_STATUSES {
            all_statuses.insert(code);
        }
        let status = StatusExpect::OneOf(StatusOneOf {
            one_of: all_statuses.into_iter().collect(),
        });
        (status, BTreeMap::new())
    };

    // Merge post-burst observations and clear action/params so `everystate::conform`
    // accepts any valid linearization order or legitimate race winner.
    let mut observe = merge_observations(http_steps.iter().filter_map(|h| h.observe.as_ref()))
        .or_else(|| fallback_initial_obs.cloned());
    if let Some(obs) = &mut observe {
        obs.action = None;
        obs.params = None;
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
        observe,
    }
}

fn build_explore_formal_spec(
    action_map: &ActionMap,
    trace: &CandidateTrace,
    out_hint: Option<&Path>,
    search_roots: &[PathBuf],
    max_burst_len: usize,
) -> Result<FormalSpec> {
    let tpl = action_map.formal.clone().unwrap_or_default();

    let spec = format_output_formal_path(&trace.spec_path, out_hint, search_roots);
    let cfg = trace
        .cfg_path
        .as_deref()
        .map(|p| format_output_formal_path(p, out_hint, search_roots));

    // Ensure `formal.hidden` can linearize every concurrent burst (size k needs >= k - 1 hidden steps).
    let needed_hidden = max_burst_len.saturating_sub(1) as u32;
    let hidden = if needed_hidden > 0 {
        let base = tpl.hidden.unwrap_or(0);
        Some(base.max(needed_hidden).min(MAX_FORMAL_HIDDEN))
    } else {
        tpl.hidden
    };

    Ok(FormalSpec {
        spec,
        cfg,
        specification: tpl.specification,
        init: tpl.init,
        next: tpl.next,
        constants: tpl.constants,
        invariants: tpl.invariants,
        hidden,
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
