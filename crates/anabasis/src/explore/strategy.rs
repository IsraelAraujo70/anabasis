//! Coverage-guided walk strategy, transition weighting, commuting/competing
//! concurrent burst synthesis, and TLA+ enabled-action enumeration.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::path::Path;

use anyhow::{Result, anyhow};
use everystate::checker::Checker;
use everystate::eval::StateRef;
use everystate::model::Model;
use serde_json::Value;

use crate::spec::MAX_CONCURRENT_REQUESTS;
use crate::synthesize::{
    TraceTransition, hash_state, state_passes_constraints, state_to_json_map,
    transition_from_action,
};

use super::driver::{CandidateEvent, CandidateTrace, SplitMix64};
use super::forbidden::{ForbiddenCalls, ForbiddenHits, Position};

pub(super) struct WorkerExplorerState {
    pub(super) rng: SplitMix64,
    pub(super) global_visited_states: HashSet<u64>,
    pub(super) global_action_hits: BTreeMap<String, usize>,
    pub(super) global_label_hits: BTreeMap<String, usize>,
    pub(super) init_hits: Vec<usize>,
    /// Apart from `rng`, so that the forbidden calls do not change which walks a seed gives.
    pub(super) forbidden_rng: SplitMix64,
    pub(super) forbidden_hits: ForbiddenHits,
}

struct EnabledTransition {
    act_idx: usize,
    action_name: String,
    action_label: String,
    succ_state: StateRef,
    succ_hash: u64,
}

#[allow(clippy::too_many_arguments)]
pub(super) fn generate_guided_trace(
    model: &Model,
    ck: &Checker<'_>,
    spec_path: &Path,
    cfg_path: Option<&Path>,
    init_states: &[(StateRef, u64)],
    respect_constraints: bool,
    mapped_actions: &BTreeSet<String>,
    http_groupable_actions: &BTreeSet<String>,
    same_action_groups: &[String],
    forbidden: &ForbiddenCalls<'_>,
    max_depth: usize,
    concurrency: f64,
    confirmed_covered: &BTreeSet<String>,
    st: &mut WorkerExplorerState,
) -> Result<CandidateTrace> {
    let nvars = model.vars.len();

    // Pick Init state favoring least-visited initial states.
    let init_weights: Vec<f64> = st
        .init_hits
        .iter()
        .map(|&hits| 1.0 / (1.0 + hits as f64))
        .collect();
    let init_index = st.rng.pick_weighted(&init_weights);
    st.init_hits[init_index] += 1;

    let (mut cur_state, cur_hash) = init_states[init_index].clone();
    let initial_state = state_to_json_map(model, &cur_state);
    let mut cur_json = initial_state.clone();

    let mut visited_state_hashes = vec![cur_hash];
    let mut trace_visited: HashSet<u64> = HashSet::new();
    trace_visited.insert(cur_hash);
    st.global_visited_states.insert(cur_hash);

    let mut walk_actions: BTreeSet<String> = BTreeSet::new();
    let mut events: Vec<CandidateEvent> = Vec::new();

    let mut saved: BTreeSet<String> = BTreeSet::new();

    for depth in 0..=max_depth {
        // A forbidden call changes nothing, so it is not a step of the walk.
        let at = Position {
            state: &cur_state,
            json: &cur_json,
            saved: &saved,
        };
        let cur_hash = *visited_state_hashes.last().expect("starts with Init");
        events.extend(forbidden.pick(
            &at,
            cur_hash,
            &mut st.forbidden_rng,
            &mut st.forbidden_hits,
        )?);
        if depth == max_depth {
            break;
        }
        let enabled = enumerate_mapped_enabled(
            model,
            ck,
            &cur_state,
            nvars,
            respect_constraints,
            mapped_actions,
        )?;
        if enabled.is_empty() {
            break;
        }

        // Compute coverage-guided weight for every enabled transition.
        let weights: Vec<f64> = enabled
            .iter()
            .map(|e| transition_weight(e, confirmed_covered, &walk_actions, &trace_visited, st))
            .collect();

        // Check whether to inject a concurrent burst at this step.
        let want_concurrent = concurrency > 0.0 && st.rng.next_f64() < concurrency;
        if want_concurrent {
            let http_eligible: Vec<usize> = enabled
                .iter()
                .enumerate()
                .filter(|(_, e)| http_groupable_actions.contains(&e.action_name))
                .map(|(idx, _)| idx)
                .collect();

            if !http_eligible.is_empty()
                && let Some(burst_choice) = choose_concurrent_burst(
                    model,
                    ck,
                    &cur_state,
                    &cur_json,
                    nvars,
                    respect_constraints,
                    &enabled,
                    &weights,
                    &http_eligible,
                    same_action_groups,
                    &mut st.rng,
                )?
            {
                match burst_choice {
                    ChosenBurst::Commuting {
                        act_indices,
                        transitions,
                        intermediate_hashes,
                        final_state,
                        final_json,
                        final_hash,
                    } => {
                        for h in intermediate_hashes {
                            visited_state_hashes.push(h);
                            trace_visited.insert(h);
                            st.global_visited_states.insert(h);
                        }
                        visited_state_hashes.push(final_hash);
                        trace_visited.insert(final_hash);
                        st.global_visited_states.insert(final_hash);

                        for tr in &transitions {
                            walk_actions.insert(tr.action.clone());
                            *st.global_action_hits.entry(tr.action.clone()).or_insert(0) += 1;
                            let lbl = tr.action_label.clone().unwrap_or_else(|| tr.action.clone());
                            *st.global_label_hits.entry(lbl).or_insert(0) += 1;
                        }

                        events.push(CandidateEvent::ConcurrentBurst {
                            act_indices,
                            transitions,
                            commuting: true,
                        });
                        cur_state = final_state;
                        cur_json = final_json;
                        continue;
                    }
                    ChosenBurst::Competing {
                        act_indices,
                        transitions,
                        candidate_hashes,
                    } => {
                        for h in candidate_hashes {
                            visited_state_hashes.push(h);
                            st.global_visited_states.insert(h);
                        }
                        for tr in &transitions {
                            walk_actions.insert(tr.action.clone());
                            *st.global_action_hits.entry(tr.action.clone()).or_insert(0) += 1;
                            let lbl = tr.action_label.clone().unwrap_or_else(|| tr.action.clone());
                            *st.global_label_hits.entry(lbl).or_insert(0) += 1;
                        }

                        events.push(CandidateEvent::ConcurrentBurst {
                            act_indices,
                            transitions,
                            commuting: false,
                        });
                        // Winner is nondeterministic on a clean API, so end the walk cleanly here.
                        break;
                    }
                }
            }
        }

        // Sequential coverage-guided step.
        let chosen_idx = st.rng.pick_weighted(&weights);
        let chosen = &enabled[chosen_idx];
        let next_json = state_to_json_map(model, &chosen.succ_state);
        let tr =
            transition_from_action(&model.actions[chosen.act_idx], cur_json, next_json.clone());

        walk_actions.insert(chosen.action_name.clone());
        *st.global_action_hits
            .entry(chosen.action_name.clone())
            .or_insert(0) += 1;
        *st.global_label_hits
            .entry(chosen.action_label.clone())
            .or_insert(0) += 1;
        visited_state_hashes.push(chosen.succ_hash);
        trace_visited.insert(chosen.succ_hash);
        st.global_visited_states.insert(chosen.succ_hash);

        forbidden.record_saved(&tr, &mut saved)?;
        events.push(CandidateEvent::Sequential {
            act_idx: chosen.act_idx,
            transition: tr,
        });

        cur_state = chosen.succ_state.clone();
        cur_json = next_json;
    }

    Ok(CandidateTrace {
        root_name: model.root_name.clone(),
        spec_path: spec_path.to_path_buf(),
        cfg_path: cfg_path.map(Path::to_path_buf),
        init_index,
        initial_state,
        events,
        visited_state_hashes,
    })
}

fn transition_weight(
    e: &EnabledTransition,
    confirmed_covered: &BTreeSet<String>,
    walk_actions: &BTreeSet<String>,
    trace_visited: &HashSet<u64>,
    st: &WorkerExplorerState,
) -> f64 {
    let mut w = if !confirmed_covered.contains(&e.action_name) {
        if !walk_actions.contains(&e.action_name) {
            1000.0
        } else {
            40.0
        }
    } else {
        let hits = st
            .global_action_hits
            .get(&e.action_name)
            .copied()
            .unwrap_or(0);
        10.0 / (1.0 + hits as f64)
    };

    if !st.global_visited_states.contains(&e.succ_hash) {
        w *= 6.0;
    }
    if trace_visited.contains(&e.succ_hash) {
        w *= 0.15;
    }
    if !st.global_label_hits.contains_key(&e.action_label) {
        w *= 2.0;
    }
    w
}

enum ChosenBurst {
    Commuting {
        act_indices: Vec<usize>,
        transitions: Vec<TraceTransition>,
        intermediate_hashes: Vec<u64>,
        final_state: StateRef,
        final_json: BTreeMap<String, Value>,
        final_hash: u64,
    },
    Competing {
        act_indices: Vec<usize>,
        transitions: Vec<TraceTransition>,
        candidate_hashes: Vec<u64>,
    },
}

#[derive(Debug, Clone)]
enum BurstOption {
    Commuting(Vec<usize>),   // indices into `enabled`
    Competing(Vec<usize>),   // indices into `enabled`
    Duplicate(usize, usize), // (index into `enabled`, count 2 or 3)
}

#[allow(clippy::too_many_arguments)]
fn choose_concurrent_burst(
    model: &Model,
    ck: &Checker<'_>,
    cur_state: &StateRef,
    cur_json: &BTreeMap<String, Value>,
    nvars: usize,
    respect_constraints: bool,
    enabled: &[EnabledTransition],
    weights: &[f64],
    http_eligible: &[usize],
    same_action_groups: &[String],
    rng: &mut SplitMix64,
) -> Result<Option<ChosenBurst>> {
    let mut options: Vec<BurstOption> = Vec::new();
    let mut opt_weights: Vec<f64> = Vec::new();

    let is_same_group = |idx: usize| -> bool {
        !same_action_groups.is_empty()
            && same_action_groups
                .iter()
                .any(|g| g == &enabled[idx].action_name)
    };

    // Cap pairwise inspection for models with very high branching factors.
    let pair_cap = http_eligible.len().min(12);
    let capped = &http_eligible[..pair_cap];

    for a_pos in 0..capped.len() {
        for b_pos in (a_pos + 1)..capped.len() {
            let i = capped[a_pos];
            let j = capped[b_pos];
            let group_bonus = if is_same_group(i) && is_same_group(j) {
                3.0
            } else {
                1.0
            };
            let base = (weights[i] + weights[j]) * group_bonus;
            if let Some(_joined) = check_commuting_pair(
                model,
                ck,
                nvars,
                respect_constraints,
                &enabled[i],
                &enabled[j],
            )? {
                options.push(BurstOption::Commuting(vec![i, j]));
                opt_weights.push(base * 2.0);
            } else {
                options.push(BurstOption::Competing(vec![i, j]));
                opt_weights.push(base * 1.5);
            }
        }
    }

    // Duplicate same-transition races (catches double-spend / double-refund / missing locks).
    for &i in capped {
        let group_bonus = if is_same_group(i) { 3.0 } else { 1.0 };
        let count = if rng.next_f64() < 0.15 { 3 } else { 2 };
        options.push(BurstOption::Duplicate(i, count));
        opt_weights.push(weights[i] * 1.5 * group_bonus);
    }

    if options.is_empty() {
        return Ok(None);
    }

    let picked = rng.pick_weighted(&opt_weights);
    match &options[picked] {
        BurstOption::Commuting(pair) => {
            let mut chosen_indices = pair.clone();
            // Occasionally extend to a 3-way commuting burst when a 3rd eligible transition commutes.
            if capped.len() >= 3 && rng.next_f64() < 0.25 {
                for &k in capped {
                    if chosen_indices.contains(&k) {
                        continue;
                    }
                    let mut trial = chosen_indices.clone();
                    trial.push(k);
                    let act_indices: Vec<usize> =
                        trial.iter().map(|&idx| enabled[idx].act_idx).collect();
                    if execute_commuting_sequence(
                        model,
                        ck,
                        cur_state,
                        cur_json,
                        nvars,
                        respect_constraints,
                        &act_indices,
                    )?
                    .is_some()
                    {
                        chosen_indices = trial;
                        break;
                    }
                }
            }
            let act_indices: Vec<usize> = chosen_indices
                .iter()
                .map(|&idx| enabled[idx].act_idx)
                .collect();
            if let Some((transitions, intermediate_hashes, final_state, final_json, final_hash)) =
                execute_commuting_sequence(
                    model,
                    ck,
                    cur_state,
                    cur_json,
                    nvars,
                    respect_constraints,
                    &act_indices,
                )?
            {
                Ok(Some(ChosenBurst::Commuting {
                    act_indices,
                    transitions,
                    intermediate_hashes,
                    final_state,
                    final_json,
                    final_hash,
                }))
            } else {
                Ok(None)
            }
        }
        BurstOption::Competing(pair) => {
            let mut chosen_indices = pair.clone();
            if capped.len() >= 3 && rng.next_f64() < 0.2 {
                for &k in capped {
                    if !chosen_indices.contains(&k) {
                        chosen_indices.push(k);
                        break;
                    }
                }
            }
            let mut act_indices = Vec::with_capacity(chosen_indices.len());
            let mut transitions = Vec::with_capacity(chosen_indices.len());
            let mut candidate_hashes = Vec::with_capacity(chosen_indices.len());
            for idx in chosen_indices {
                let e = &enabled[idx];
                let next_json = state_to_json_map(model, &e.succ_state);
                let tr =
                    transition_from_action(&model.actions[e.act_idx], cur_json.clone(), next_json);
                act_indices.push(e.act_idx);
                transitions.push(tr);
                candidate_hashes.push(e.succ_hash);
            }
            Ok(Some(ChosenBurst::Competing {
                act_indices,
                transitions,
                candidate_hashes,
            }))
        }
        BurstOption::Duplicate(idx, count) => {
            let e = &enabled[*idx];
            let next_json = state_to_json_map(model, &e.succ_state);
            let tr = transition_from_action(&model.actions[e.act_idx], cur_json.clone(), next_json);
            let n = (*count).clamp(2, MAX_CONCURRENT_REQUESTS);
            Ok(Some(ChosenBurst::Competing {
                act_indices: vec![e.act_idx; n],
                transitions: vec![tr; n],
                candidate_hashes: vec![e.succ_hash],
            }))
        }
    }
}

fn check_commuting_pair(
    model: &Model,
    ck: &Checker<'_>,
    nvars: usize,
    respect_constraints: bool,
    a: &EnabledTransition,
    b: &EnabledTransition,
) -> Result<Option<(StateRef, u64)>> {
    if a.act_idx == b.act_idx {
        return Ok(None);
    }
    let Some((ab_state, ab_hash)) = find_action_successor(
        model,
        ck,
        &a.succ_state,
        b.act_idx,
        nvars,
        respect_constraints,
    )?
    else {
        return Ok(None);
    };
    let Some((_, ba_hash)) = find_action_successor(
        model,
        ck,
        &b.succ_state,
        a.act_idx,
        nvars,
        respect_constraints,
    )?
    else {
        return Ok(None);
    };
    if ab_hash == ba_hash {
        Ok(Some((ab_state, ab_hash)))
    } else {
        Ok(None)
    }
}

#[allow(clippy::type_complexity)]
pub(super) fn execute_commuting_sequence(
    model: &Model,
    ck: &Checker<'_>,
    start_state: &StateRef,
    start_json: &BTreeMap<String, Value>,
    nvars: usize,
    respect_constraints: bool,
    act_indices: &[usize],
) -> Result<
    Option<(
        Vec<TraceTransition>,
        Vec<u64>,
        StateRef,
        BTreeMap<String, Value>,
        u64,
    )>,
> {
    if act_indices.len() < 2 {
        return Ok(None);
    }
    // Forward execution.
    let mut cur = start_state.clone();
    let mut cur_json = start_json.clone();
    let mut transitions = Vec::with_capacity(act_indices.len());
    let mut intermediate_hashes = Vec::new();
    let mut last_hash = 0u64;

    for (pos, &act_idx) in act_indices.iter().enumerate() {
        let Some((next_state, next_hash)) =
            find_action_successor(model, ck, &cur, act_idx, nvars, respect_constraints)?
        else {
            return Ok(None);
        };
        let next_json = state_to_json_map(model, &next_state);
        transitions.push(transition_from_action(
            &model.actions[act_idx],
            cur_json,
            next_json.clone(),
        ));
        if pos + 1 < act_indices.len() {
            intermediate_hashes.push(next_hash);
        } else {
            last_hash = next_hash;
        }
        cur = next_state;
        cur_json = next_json;
    }

    // Reverse execution must also succeed and land on the exact same state hash.
    let mut rev_cur = start_state.clone();
    let mut rev_last_hash = 0u64;
    for &act_idx in act_indices.iter().rev() {
        let Some((next_state, next_hash)) =
            find_action_successor(model, ck, &rev_cur, act_idx, nvars, respect_constraints)?
        else {
            return Ok(None);
        };
        rev_cur = next_state;
        rev_last_hash = next_hash;
    }

    if rev_last_hash != last_hash {
        return Ok(None);
    }

    Ok(Some((
        transitions,
        intermediate_hashes,
        cur,
        cur_json,
        last_hash,
    )))
}

fn enumerate_mapped_enabled(
    model: &Model,
    ck: &Checker<'_>,
    cur_state: &StateRef,
    nvars: usize,
    respect_constraints: bool,
    mapped_actions: &BTreeSet<String>,
) -> Result<Vec<EnabledTransition>> {
    let mut succs = Vec::new();
    let mut acts = Vec::new();
    ck.successors(cur_state, &mut succs, &mut acts)
        .map_err(|e| anyhow!("{}", ck.describe_err(&e, true)))?;

    let mut out = Vec::new();
    for (succ_state, &act_raw) in succs.into_iter().zip(acts.iter()) {
        let act_idx = act_raw as usize;
        let act = &model.actions[act_idx];
        if !mapped_actions.contains(act.part_name()) {
            continue;
        }
        if respect_constraints
            && !state_passes_constraints(ck, model, Some(cur_state), &succ_state)
                .map_err(|e| anyhow!("{}", ck.describe_err(&e, true)))?
        {
            continue;
        }
        let succ_hash =
            hash_state(&succ_state, nvars).map_err(|e| anyhow!("{}", ck.describe_err(&e, true)))?;
        let action_label = if act.params.is_empty() {
            act.part_name().to_string()
        } else {
            format!("{}{}", act.part_name(), act.part_params())
        };
        out.push(EnabledTransition {
            act_idx,
            action_name: act.part_name().to_string(),
            action_label,
            succ_state,
            succ_hash,
        });
    }
    out.sort_by_key(|e| (e.act_idx, e.succ_hash));
    Ok(out)
}

pub(super) fn find_action_successor(
    model: &Model,
    ck: &Checker<'_>,
    cur_state: &StateRef,
    target_act_idx: usize,
    nvars: usize,
    respect_constraints: bool,
) -> Result<Option<(StateRef, u64)>> {
    let mut succs = Vec::new();
    let mut acts = Vec::new();
    ck.successors(cur_state, &mut succs, &mut acts)
        .map_err(|e| anyhow!("{}", ck.describe_err(&e, true)))?;

    for (succ_state, &act_raw) in succs.into_iter().zip(acts.iter()) {
        if act_raw as usize != target_act_idx {
            continue;
        }
        if respect_constraints
            && !state_passes_constraints(ck, model, Some(cur_state), &succ_state)
                .map_err(|e| anyhow!("{}", ck.describe_err(&e, true)))?
        {
            continue;
        }
        let succ_hash =
            hash_state(&succ_state, nvars).map_err(|e| anyhow!("{}", ck.describe_err(&e, true)))?;
        return Ok(Some((succ_state, succ_hash)));
    }
    Ok(None)
}
