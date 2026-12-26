use std::collections::{BTreeMap, BTreeSet, HashSet, VecDeque};
use std::path::PathBuf;

use anyhow::{Result, anyhow, bail};
use everystate::checker::{CheckOptions, Checker, LnCheck};
use everystate::eval::StateRef;
use everystate::intern::R;
use everystate::model::Model;
use everystate::value::Hasher;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::config::FormalDefaults;
use crate::redact;
use crate::spec::FormalSpec;

use super::conformance::{
    FormalReport, FormalStatus, collect_declared_actions, format_action_label, redact_state_map,
    state_to_json_map,
};
use super::model::{FormalLoadError, FormalLoadErrorKind, LoadedModel, display_path, load_model};
use super::risk::{ModelRisk, build_model_risk};
use super::{DEFAULT_WITNESS_MAX_DEPTH, DEFAULT_WITNESS_MAX_STATES, run_in_everystate_thread};

// -----------------------------------------------------------------------------
// Suite model coverage & minimal witnesses (`compute_model_coverage`)
// -----------------------------------------------------------------------------

/// Exploration limits for uncovered-action witness synthesis.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
pub struct WitnessBudget {
    /// Maximum distinct states queued during BFS.
    pub max_states: usize,
    /// Maximum transition depth from `Init` during BFS.
    pub max_depth: usize,
    /// Whether to enforce `CONSTRAINT` / `ACTION_CONSTRAINT` from `.cfg`.
    pub respect_constraints: bool,
}

impl Default for WitnessBudget {
    fn default() -> Self {
        Self {
            max_states: DEFAULT_WITNESS_MAX_STATES,
            max_depth: DEFAULT_WITNESS_MAX_DEPTH,
            respect_constraints: true,
        }
    }
}

/// One reproduction's formal report input to [`compute_model_coverage`].
#[derive(Debug, Clone)]
pub struct SuiteFormalRun {
    pub spec_id: String,
    pub report: FormalReport,
}

/// Aggregated coverage stats for one TLA+ action covered by at least one run.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct CoveredAction {
    pub action: String,
    pub executions: usize,
    pub spec_ids: Vec<String>,
}

/// Outcome of the bounded BFS witness search for an uncovered TLA+ action.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum WitnessStatus {
    Found,
    Unreachable,
    UnreachableWithinBudget,
}

/// One step in a minimal `Init -> ... -> UncoveredAction` witness path.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct WitnessStep {
    /// `None` for the initial state (`Init`), `Some(action_name)` for transitions.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub action: Option<String>,
    /// Full instantiated action label with parameters (if any).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub action_label: Option<String>,
    /// Full TLA+ state projected via `everystate::conform::to_json`.
    pub state: BTreeMap<String, Value>,
}

/// Coverage gap entry for a TLA+ action not exercised by any conforming run.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct UncoveredAction {
    pub action: String,
    pub status: WitnessStatus,
    /// `true` when BFS hit `max_states` or `max_depth` before finding this action.
    pub unreachable_within_budget: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub witness: Option<Vec<WitnessStep>>,
    pub states_explored: usize,
}

/// Suite-level TLA+ action coverage report with minimal witnesses for gaps.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ModelCoverageReport {
    pub spec_path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cfg_path: Option<String>,
    pub total_actions: usize,
    /// Actions of an observed step in at least one conforming run.
    pub covered_actions: Vec<CoveredAction>,
    /// Actions that conforming runs only inferred (see `formal.hidden_actions`). They
    /// count as uncovered, and are in `uncovered_actions` too.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub inferred_actions: Vec<CoveredAction>,
    /// Actions that only the test did in conforming runs, in place of something outside the
    /// service. They count as uncovered, and are in `uncovered_actions` too.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub simulated_actions: Vec<CoveredAction>,
    pub uncovered_actions: Vec<UncoveredAction>,
    pub coverage_pct: f64,
    pub budget: WitnessBudget,
    pub states_explored: usize,
}

impl ModelCoverageReport {
    /// Returns a redacted copy safe to write into `suite.json` / `suite.md`.
    pub fn redacted(&self, secrets: &[String]) -> Self {
        let redact_actions = |actions: &[CoveredAction]| {
            actions
                .iter()
                .map(|c| CoveredAction {
                    action: redact::text(&c.action, secrets),
                    executions: c.executions,
                    spec_ids: c
                        .spec_ids
                        .iter()
                        .map(|id| redact::text(id, secrets))
                        .collect(),
                })
                .collect()
        };
        Self {
            spec_path: redact::text(&self.spec_path, secrets),
            cfg_path: self.cfg_path.as_deref().map(|p| redact::text(p, secrets)),
            total_actions: self.total_actions,
            covered_actions: redact_actions(&self.covered_actions),
            inferred_actions: redact_actions(&self.inferred_actions),
            simulated_actions: redact_actions(&self.simulated_actions),
            uncovered_actions: self
                .uncovered_actions
                .iter()
                .map(|u| UncoveredAction {
                    action: redact::text(&u.action, secrets),
                    status: u.status,
                    unreachable_within_budget: u.unreachable_within_budget,
                    witness: u.witness.as_ref().map(|steps| {
                        steps
                            .iter()
                            .map(|s| WitnessStep {
                                action: s.action.as_deref().map(|a| redact::text(a, secrets)),
                                action_label: s
                                    .action_label
                                    .as_deref()
                                    .map(|a| redact::text(a, secrets)),
                                state: redact_state_map(&s.state, secrets),
                            })
                            .collect()
                    }),
                    states_explored: u.states_explored,
                })
                .collect(),
            coverage_pct: self.coverage_pct,
            budget: self.budget,
            states_explored: self.states_explored,
        }
    }
}

/// Computes TLA+ action coverage and synthesizes minimal witnesses on an
/// already-loaded [`LoadedModel`].
pub fn compute_model_coverage_on_model(
    loaded: &LoadedModel,
    runs: &[SuiteFormalRun],
    budget: WitnessBudget,
) -> Result<ModelCoverageReport> {
    compute_model_coverage_and_risk_on_model(loaded, runs, budget).map(|(report, _)| report)
}

/// [`compute_model_coverage_on_model`], and the risk of each uncovered action told from the model
/// (see [`ModelRisk`]). The coverage is the same.
pub fn compute_model_coverage_and_risk_on_model(
    loaded: &LoadedModel,
    runs: &[SuiteFormalRun],
    budget: WitnessBudget,
) -> Result<(ModelCoverageReport, ModelRisk)> {
    let model = &loaded.model;
    let declared_actions = collect_declared_actions(model);
    let declared_set: BTreeSet<&str> = declared_actions.iter().map(String::as_str).collect();

    let mut observed: BTreeMap<String, (usize, BTreeSet<String>)> = BTreeMap::new();
    let mut inferred = observed.clone();
    let mut simulated = observed.clone();
    for run in runs {
        // Only conforming runs contribute to model coverage (Section 5.3).
        if run.report.status != FormalStatus::Conforms {
            continue;
        }
        for step in &run.report.behavior {
            if let Some(action) = &step.action
                && declared_set.contains(action.as_str())
            {
                let counts = if step.inferred {
                    &mut inferred
                } else if step.simulated {
                    &mut simulated
                } else {
                    &mut observed
                };
                let entry = counts.entry(action.clone()).or_default();
                entry.0 += 1;
                entry.1.insert(run.spec_id.clone());
            }
        }
    }

    let uncovered_names: BTreeSet<String> = declared_actions
        .iter()
        .filter(|a| !observed.contains_key(*a))
        .cloned()
        .collect();
    inferred.retain(|action, _| uncovered_names.contains(action));
    simulated.retain(|action, _| uncovered_names.contains(action));
    let to_covered = |counts: BTreeMap<String, (usize, BTreeSet<String>)>| -> Vec<CoveredAction> {
        counts
            .into_iter()
            .map(|(action, (executions, spec_ids))| CoveredAction {
                action,
                executions,
                spec_ids: spec_ids.into_iter().collect(),
            })
            .collect()
    };
    let covered_actions = to_covered(observed);
    let inferred_actions = to_covered(inferred);
    let simulated_actions = to_covered(simulated);

    let search = if uncovered_names.is_empty() {
        WitnessSearchResult::default()
    } else {
        search_minimal_witnesses(model, &uncovered_names, budget)?
    };

    let uncovered_actions = uncovered_names
        .into_iter()
        .map(|action| match search.witnesses.get(&action) {
            Some(found) => UncoveredAction {
                action,
                status: WitnessStatus::Found,
                unreachable_within_budget: false,
                witness: Some(found.steps.clone()),
                states_explored: found.states_explored,
            },
            None => {
                let status = if search.hit_budget {
                    WitnessStatus::UnreachableWithinBudget
                } else {
                    WitnessStatus::Unreachable
                };
                UncoveredAction {
                    action,
                    status,
                    unreachable_within_budget: search.hit_budget,
                    witness: None,
                    states_explored: search.states_explored,
                }
            }
        })
        .collect();

    let total_actions = declared_actions.len();
    let coverage_pct = if total_actions == 0 {
        100.0
    } else {
        (covered_actions.len() as f64 / total_actions as f64) * 100.0
    };

    let report = ModelCoverageReport {
        spec_path: display_path(&loaded.spec_path),
        cfg_path: loaded.cfg_path.as_deref().map(display_path),
        total_actions,
        covered_actions,
        inferred_actions,
        simulated_actions,
        uncovered_actions,
        coverage_pct,
        budget,
        states_explored: search.states_explored,
    };
    let touched = all_changes(model, budget)?;
    let risk = build_model_risk(model, &report, &touched);
    Ok((report, risk))
}

/// The risk of the uncovered actions of an existing `report` of the model `loaded` (see
/// [`ModelRisk`]): the same search as for the witnesses, run again for those actions.
pub fn risk_of_report(loaded: &LoadedModel, report: &ModelCoverageReport) -> Result<ModelRisk> {
    let touched = all_changes(&loaded.model, report.budget)?;
    Ok(build_model_risk(&loaded.model, report, &touched))
}

/// Loads the TLA+ model in an isolated `everystate::arena::run` thread,
/// aggregates action coverage across `runs`, and finds shortest-path witnesses
/// for every uncovered action within `budget`.
pub fn compute_model_coverage(
    formal: &FormalSpec,
    defaults: &FormalDefaults,
    search_roots: &[PathBuf],
    runs: &[SuiteFormalRun],
    budget: WitnessBudget,
) -> std::result::Result<ModelCoverageReport, FormalLoadError> {
    compute_model_coverage_and_risk(formal, defaults, search_roots, runs, budget)
        .map(|(report, _)| report)
}

/// [`compute_model_coverage`], and the risk of each uncovered action (see [`ModelRisk`]).
pub fn compute_model_coverage_and_risk(
    formal: &FormalSpec,
    defaults: &FormalDefaults,
    search_roots: &[PathBuf],
    runs: &[SuiteFormalRun],
    budget: WitnessBudget,
) -> std::result::Result<(ModelCoverageReport, ModelRisk), FormalLoadError> {
    let formal = formal.clone();
    let defaults = defaults.clone();
    let search_roots = search_roots.to_vec();
    let runs = runs.to_vec();

    run_in_everystate_thread(move || {
        let loaded = load_model(&formal, &defaults, &search_roots)?;
        compute_model_coverage_and_risk_on_model(&loaded, &runs, budget).map_err(|e| {
            FormalLoadError::new(
                FormalLoadErrorKind::InternalError,
                format!("witness search failed: {e:#}"),
            )
            .with_path(&loaded.spec_path)
        })
    })
}

struct FoundWitness {
    steps: Vec<WitnessStep>,
    states_explored: usize,
}

#[derive(Default)]
struct WitnessSearchResult {
    witnesses: BTreeMap<String, FoundWitness>,
    /// For each action found, the variables (indexes in `model.vars`) it changes where it first fires.
    touched: BTreeMap<String, BTreeSet<usize>>,
    states_explored: usize,
    hit_budget: bool,
}

pub(crate) struct BfsNode {
    pub(crate) state: StateRef,
    pub(crate) parent: Option<usize>,
    pub(crate) action_idx: Option<usize>,
    pub(crate) depth: usize,
}

/// Where a search first fired an action: in the step from the node `from` to `state`.
pub(crate) struct Hit {
    pub(crate) from: usize,
    pub(crate) action_idx: usize,
    pub(crate) state: StateRef,
    pub(crate) states_explored: usize,
}

pub(crate) struct ActionSearch {
    pub(crate) nodes: Vec<BfsNode>,
    pub(crate) hits: BTreeMap<String, Hit>,
    pub(crate) hit_budget: bool,
}

/// A checker that only gives the steps of `model`.
pub(crate) fn steps_checker(model: &Model) -> Checker<'_> {
    Checker::new(
        model,
        CheckOptions {
            check_deadlock: false,
            record_graph: false,
            lncheck: LnCheck::Final,
            par: None,
            store: None,
            continuation: false,
            coverage: false,
            watch: None,
        },
    )
}

fn search_minimal_witnesses(
    model: &Model,
    targets: &BTreeSet<String>,
    budget: WitnessBudget,
) -> Result<WitnessSearchResult> {
    let ck = steps_checker(model);
    let search = search_actions(&ck, model, targets, budget)?;
    let touched = changed_variables(&ck, model, &search, budget)?;
    let witness = |(action, hit): (&String, &Hit)| {
        let steps = reconstruct_witness(model, &search.nodes, hit);
        let states_explored = hit.states_explored;
        (
            action.clone(),
            FoundWitness {
                steps,
                states_explored,
            },
        )
    };
    Ok(WitnessSearchResult {
        witnesses: search.hits.iter().map(witness).collect(),
        touched,
        states_explored: search.nodes.len(),
        hit_budget: search.hit_budget,
    })
}

/// Breadth first from `Init`, until each action of `targets` has fired once or `budget` ends.
pub(crate) fn search_actions(
    ck: &Checker<'_>,
    model: &Model,
    targets: &BTreeSet<String>,
    budget: WitnessBudget,
) -> Result<ActionSearch> {
    if let Some(res) = ck.check_assumptions() {
        bail!(
            "TLA+ assumption failed during witness search: {}",
            res.message.unwrap_or_else(|| res.status.to_string())
        );
    }

    let nvars = model.vars.len();
    let mut nodes: Vec<BfsNode> = Vec::new();
    let mut queue: VecDeque<usize> = VecDeque::new();
    let mut visited: HashSet<u64> = HashSet::new();
    let mut remaining = targets.clone();
    let mut hits: BTreeMap<String, Hit> = BTreeMap::new();
    let mut hit_budget = false;

    let init_states = ck
        .enumerate_init()
        .map_err(|e| anyhow!("{}", ck.describe_err(&e, true)))?;

    for state in init_states {
        if budget.respect_constraints
            && !state_passes_constraints(ck, model, None, &state)
                .map_err(|e| anyhow!("{}", ck.describe_err(&e, true)))?
        {
            continue;
        }
        let h = hash_state(&state, nvars).map_err(|e| anyhow!("{}", ck.describe_err(&e, true)))?;
        if !visited.insert(h) {
            continue;
        }
        if nodes.len() >= budget.max_states {
            hit_budget = true;
            break;
        }
        let idx = nodes.len();
        nodes.push(BfsNode {
            state,
            parent: None,
            action_idx: None,
            depth: 0,
        });
        queue.push_back(idx);
    }

    let mut succs: Vec<StateRef> = Vec::new();
    let mut acts: Vec<u32> = Vec::new();

    while let Some(cur_idx) = queue.pop_front() {
        if remaining.is_empty() {
            break;
        }
        let cur_depth = nodes[cur_idx].depth;
        if cur_depth >= budget.max_depth {
            hit_budget = true;
            continue;
        }

        let cur_state = nodes[cur_idx].state.clone();
        succs.clear();
        acts.clear();
        ck.successors(&cur_state, &mut succs, &mut acts)
            .map_err(|e| anyhow!("{}", ck.describe_err(&e, true)))?;

        for (succ_state, &act_raw) in succs.iter().zip(acts.iter()) {
            if budget.respect_constraints
                && !state_passes_constraints(ck, model, Some(&cur_state), succ_state)
                    .map_err(|e| anyhow!("{}", ck.describe_err(&e, true)))?
            {
                continue;
            }

            let act_idx = act_raw as usize;
            let act_name = model.actions[act_idx].part_name();

            // Check target match BEFORE visited-set dedup so transitions into
            // already-visited states (e.g. idempotent/self-loop actions) still
            // produce a witness.
            if remaining.remove(act_name) {
                hits.insert(
                    act_name.to_string(),
                    Hit {
                        from: cur_idx,
                        action_idx: act_idx,
                        state: succ_state.clone(),
                        states_explored: nodes.len(),
                    },
                );
                if remaining.is_empty() {
                    break;
                }
            }

            let h = hash_state(succ_state, nvars)
                .map_err(|e| anyhow!("{}", ck.describe_err(&e, true)))?;
            if visited.insert(h) {
                if nodes.len() >= budget.max_states {
                    hit_budget = true;
                    continue;
                }
                let next_idx = nodes.len();
                nodes.push(BfsNode {
                    state: succ_state.clone(),
                    parent: Some(cur_idx),
                    action_idx: Some(act_idx),
                    depth: cur_depth + 1,
                });
                queue.push_back(next_idx);
            }
        }
    }

    Ok(ActionSearch {
        nodes,
        hits,
        hit_budget,
    })
}

/// States the search for what actions change expands, whatever is covered.
const RISK_STATES: usize = 5_000;

/// For every action of the model, covered or not, the variables it changes: where the witness search
/// first finds it, and in the steps of a breadth-first walk of the first `RISK_STATES` states. The
/// walk is for an action with branches that change nothing where it first fires. Neither depends on
/// what is covered, so the same model always gives the same changes.
fn all_changes(model: &Model, budget: WitnessBudget) -> Result<BTreeMap<String, BTreeSet<usize>>> {
    let all: BTreeSet<String> = collect_declared_actions(model).into_iter().collect();
    let mut touched = search_minimal_witnesses(model, &all, budget)?.touched;
    for (action, vars) in walked_changes(model, budget)? {
        touched.entry(action).or_default().extend(vars);
    }
    Ok(touched)
}

fn walked_changes(
    model: &Model,
    budget: WitnessBudget,
) -> Result<BTreeMap<String, BTreeSet<usize>>> {
    let ck = steps_checker(model);
    let fail = |e: Box<everystate::intern::Fail>| anyhow!("{}", ck.describe_err(&e, true));
    let nvars = model.vars.len();
    let mut states: Vec<(StateRef, usize)> = Vec::new();
    let mut visited: HashSet<u64> = HashSet::new();
    for state in ck.enumerate_init().map_err(fail)? {
        if budget.respect_constraints
            && !state_passes_constraints(&ck, model, None, &state).map_err(fail)?
        {
            continue;
        }
        if visited.insert(hash_state(&state, nvars).map_err(fail)?) {
            states.push((state, 0));
        }
    }
    let mut touched: BTreeMap<String, BTreeSet<usize>> = BTreeMap::new();
    let (mut succs, mut acts) = (Vec::new(), Vec::new());
    let mut next = 0;
    while next < states.len() && next < RISK_STATES.min(budget.max_states) {
        let (cur, depth) = states[next].clone();
        next += 1;
        succs.clear();
        acts.clear();
        ck.successors(&cur, &mut succs, &mut acts).map_err(fail)?;
        for (succ, &act) in succs.iter().zip(acts.iter()) {
            if budget.respect_constraints
                && !state_passes_constraints(&ck, model, Some(&cur), succ).map_err(fail)?
            {
                continue;
            }
            let seen = touched
                .entry(model.actions[act as usize].part_name().to_string())
                .or_default();
            for i in (0..nvars).filter(|i| !seen.contains(i)).collect::<Vec<_>>() {
                if var_hash(&cur, i).map_err(fail)? != var_hash(succ, i).map_err(fail)? {
                    seen.insert(i);
                }
            }
            if depth < budget.max_depth
                && states.len() < budget.max_states
                && visited.insert(hash_state(succ, nvars).map_err(fail)?)
            {
                states.push((succ.clone(), depth + 1));
            }
        }
    }
    Ok(touched)
}

/// For each action that `search` found, the variables it changes in the steps it takes from the
/// node it first fired from. Looked at there, not over the whole search, which
/// stops when every action is found, so what an action changes does not depend on what else is
/// uncovered.
fn changed_variables(
    ck: &Checker<'_>,
    model: &Model,
    search: &ActionSearch,
    budget: WitnessBudget,
) -> Result<BTreeMap<String, BTreeSet<usize>>> {
    let nvars = model.vars.len();
    let by_node: BTreeSet<usize> = search.hits.values().map(|hit| hit.from).collect();
    let mut touched: BTreeMap<String, BTreeSet<usize>> = BTreeMap::new();
    let (mut succs, mut acts) = (Vec::new(), Vec::new());
    for idx in by_node {
        let cur = &search.nodes[idx].state;
        succs.clear();
        acts.clear();
        ck.successors(cur, &mut succs, &mut acts)
            .map_err(|e| anyhow!("{}", ck.describe_err(&e, true)))?;
        for (next, &act) in succs.iter().zip(acts.iter()) {
            let name = model.actions[act as usize].part_name();
            if search.hits.get(name).map(|hit| hit.from) != Some(idx) {
                continue;
            }
            if budget.respect_constraints
                && !state_passes_constraints(ck, model, Some(cur), next)
                    .map_err(|e| anyhow!("{}", ck.describe_err(&e, true)))?
            {
                continue;
            }
            let seen = touched.entry(name.to_string()).or_default();
            for i in 0..nvars {
                if var_hash(cur, i).map_err(|e| anyhow!("{}", ck.describe_err(&e, true)))?
                    != var_hash(next, i).map_err(|e| anyhow!("{}", ck.describe_err(&e, true)))?
                {
                    seen.insert(i);
                }
            }
        }
    }
    Ok(touched)
}

pub(crate) fn state_passes_constraints(
    ck: &Checker<'_>,
    model: &Model,
    prev: Option<&StateRef>,
    next: &StateRef,
) -> R<bool> {
    for c in &model.constraints {
        if !ck.eval_pred(c, next, None)? {
            return Ok(false);
        }
    }
    if let Some(s) = prev {
        for ac in &model.action_constraints {
            if !ck.eval_pred(ac, s, Some(next))? {
                return Ok(false);
            }
        }
    }
    Ok(true)
}

fn var_hash(state: &StateRef, i: usize) -> R<u64> {
    let mut h = Hasher::new();
    h.value(&state.get(i))?;
    Ok(h.finish())
}

pub(crate) fn hash_state(state: &StateRef, nvars: usize) -> R<u64> {
    let mut h = Hasher::new();
    for i in 0..nvars {
        h.value(&state.get(i))?;
    }
    Ok(h.finish())
}

fn reconstruct_witness(model: &Model, nodes: &[BfsNode], hit: &Hit) -> Vec<WitnessStep> {
    let mut chain = Vec::new();
    let mut cursor = Some(hit.from);
    while let Some(idx) = cursor {
        let node = &nodes[idx];
        let (action, action_label) = match node.action_idx {
            Some(ai) => (
                Some(model.actions[ai].part_name().to_string()),
                Some(format_action_label(&model.actions[ai])),
            ),
            None => (None, None),
        };
        chain.push(WitnessStep {
            action,
            action_label,
            state: state_to_json_map(model, &node.state),
        });
        cursor = node.parent;
    }
    chain.reverse();

    let act = &model.actions[hit.action_idx];
    chain.push(WitnessStep {
        action: Some(act.part_name().to_string()),
        action_label: Some(format_action_label(act)),
        state: state_to_json_map(model, &hit.state),
    });
    chain
}
