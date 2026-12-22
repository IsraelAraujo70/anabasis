//! Deterministic SplitMix64 PRNG, candidate trace types, persistent `everystate`
//! model driver thread, and plan re-grounding for `anabasis explore`.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::thread::JoinHandle;

use anyhow::{Context, Result, anyhow};
use everystate::checker::{CheckOptions, Checker, LnCheck};
use everystate::eval::StateRef;
use everystate::model::Model;
use serde_json::Value;

use crate::config::FormalDefaults;
use crate::formal;
use crate::spec::FormalSpec;
use crate::synthesize::{
    ActionMap, ActionTemplate, TraceTransition, hash_state, state_passes_constraints,
    state_to_json_map, transition_from_action,
};

use super::forbidden::{ForbiddenCalls, ForbiddenHits, Position};
use super::strategy::{
    WorkerExplorerState, execute_commuting_sequence, find_action_successor, generate_guided_trace,
};

/// Stack size (8 MiB) for the dedicated `everystate` model driver thread.
const EVERYSTATE_THREAD_STACK_BYTES: usize = 8 * 1024 * 1024;

// -----------------------------------------------------------------------------
// Deterministic PRNG (SplitMix64 — pure Rust, zero external crates)
// -----------------------------------------------------------------------------

/// Cross-platform deterministic SplitMix64 PRNG keyed by `--seed`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SplitMix64 {
    state: u64,
}

impl SplitMix64 {
    /// Creates a new generator initialized with `seed`.
    pub fn new(seed: u64) -> Self {
        Self { state: seed }
    }

    /// Generates the next pseudo-random `u64`.
    pub fn next_u64(&mut self) -> u64 {
        self.state = self.state.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.state;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    /// Generates a uniform `f64` in `[0.0, 1.0)` using the top 53 bits.
    pub fn next_f64(&mut self) -> f64 {
        ((self.next_u64() >> 11) as f64) * (1.0 / ((1u64 << 53) as f64))
    }

    /// Generates a uniform index in `0..upper` without modulo bias.
    pub fn gen_range(&mut self, upper: usize) -> usize {
        assert!(upper > 0, "SplitMix64::gen_range requires upper > 0");
        let u = upper as u64;
        let zone = u64::MAX - (u64::MAX % u);
        loop {
            let v = self.next_u64();
            if v < zone {
                return (v % u) as usize;
            }
        }
    }

    /// Samples an index from `weights` proportionally to positive finite weights.
    /// Falls back to uniform selection if all weights are non-positive.
    pub fn pick_weighted(&mut self, weights: &[f64]) -> usize {
        assert!(
            !weights.is_empty(),
            "pick_weighted requires non-empty slice"
        );
        let total: f64 = weights
            .iter()
            .copied()
            .filter(|w| w.is_finite() && *w > 0.0)
            .sum();
        if !total.is_finite() || total <= 0.0 {
            return self.gen_range(weights.len());
        }
        let target = self.next_f64() * total;
        let mut acc = 0.0;
        let mut last_positive = 0usize;
        for (idx, &w) in weights.iter().enumerate() {
            if w.is_finite() && w > 0.0 {
                last_positive = idx;
                acc += w;
                if target < acc {
                    return idx;
                }
            }
        }
        last_positive
    }
}

// -----------------------------------------------------------------------------
// Internal Trace Representations
// -----------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub(crate) enum CandidateEvent {
    Sequential {
        act_idx: usize,
        transition: TraceTransition,
    },
    ConcurrentBurst {
        act_indices: Vec<usize>,
        transitions: Vec<TraceTransition>,
        commuting: bool,
    },
    /// A call the model does not allow in this state. `transition` leads to the same state.
    Forbidden {
        act_idx: usize,
        transition: TraceTransition,
        reason: String,
    },
}

impl CandidateEvent {
    pub(super) fn plan(&self) -> EventPlan {
        match self {
            CandidateEvent::Sequential { act_idx, .. } => {
                EventPlan::Sequential { act_idx: *act_idx }
            }
            CandidateEvent::ConcurrentBurst {
                act_indices,
                commuting,
                ..
            } => EventPlan::ConcurrentBurst {
                act_indices: act_indices.clone(),
                commuting: *commuting,
            },
            CandidateEvent::Forbidden { act_idx, .. } => EventPlan::Forbidden { act_idx: *act_idx },
        }
    }

    pub(super) fn action_signature(&self) -> String {
        match self {
            CandidateEvent::Sequential { transition, .. } => transition.action.clone(),
            CandidateEvent::ConcurrentBurst { transitions, .. } => {
                let mut names: Vec<&str> = transitions.iter().map(|t| t.action.as_str()).collect();
                names.sort_unstable();
                format!("concurrent({})", names.join("+"))
            }
            CandidateEvent::Forbidden { transition, .. } => {
                format!("forbidden({})", transition.action)
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(super) enum EventPlan {
    Sequential {
        act_idx: usize,
    },
    ConcurrentBurst {
        act_indices: Vec<usize>,
        commuting: bool,
    },
    Forbidden {
        act_idx: usize,
    },
}

#[derive(Debug, Clone)]
pub(crate) struct CandidateTrace {
    pub(crate) root_name: String,
    pub(crate) spec_path: PathBuf,
    pub(crate) cfg_path: Option<PathBuf>,
    pub(crate) init_index: usize,
    pub(crate) initial_state: BTreeMap<String, Value>,
    pub(crate) events: Vec<CandidateEvent>,
    pub(crate) visited_state_hashes: Vec<u64>,
}

impl CandidateTrace {
    pub(super) fn event_plans(&self) -> Vec<EventPlan> {
        self.events.iter().map(CandidateEvent::plan).collect()
    }

    pub(super) fn executed_action_names(&self) -> Vec<String> {
        let mut names = Vec::new();
        for ev in &self.events {
            match ev {
                CandidateEvent::Sequential { transition, .. } => {
                    names.push(transition.action.clone());
                }
                CandidateEvent::ConcurrentBurst { transitions, .. } => {
                    for tr in transitions {
                        names.push(tr.action.clone());
                    }
                }
                CandidateEvent::Forbidden { .. } => {}
            }
        }
        names
    }

    pub(super) fn forbidden_calls(&self) -> usize {
        let is_forbidden = |ev: &&CandidateEvent| matches!(ev, CandidateEvent::Forbidden { .. });
        self.events.iter().filter(is_forbidden).count()
    }
}

// -----------------------------------------------------------------------------
// Persistent `everystate` Model Worker Thread
// -----------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub(crate) struct ModelInitInfo {
    pub(crate) spec_path: PathBuf,
    pub(crate) declared_actions: Vec<String>,
}

enum ModelCmd {
    GenerateTrace {
        max_depth: usize,
        concurrency: f64,
        confirmed_covered: BTreeSet<String>,
        reply: mpsc::Sender<Result<CandidateTrace>>,
    },
    RegroundTrace {
        init_index: usize,
        plan: Vec<EventPlan>,
        reply: mpsc::Sender<Result<Option<CandidateTrace>>>,
    },
}

pub(crate) struct ModelDriver {
    pub(crate) info: ModelInitInfo,
    cmd_tx: Option<mpsc::Sender<ModelCmd>>,
    handle: Option<JoinHandle<()>>,
}

impl ModelDriver {
    pub(crate) fn spawn(
        formal_spec: FormalSpec,
        defaults: FormalDefaults,
        search_roots: Vec<PathBuf>,
        action_map: &ActionMap,
        seed: u64,
    ) -> Result<Self> {
        let mapped_actions: BTreeSet<String> = action_map.actions.keys().cloned().collect();
        let http_groupable_actions = detect_http_groupable_actions(action_map);
        let same_action_groups = action_map.concurrency.same_action_groups.clone();
        let templates = action_map.actions.clone();

        let (init_tx, init_rx) = mpsc::channel::<Result<ModelInitInfo>>();
        let (cmd_tx, cmd_rx) = mpsc::channel::<ModelCmd>();

        let handle = std::thread::Builder::new()
            .name("anabasis-explore-model".to_string())
            .stack_size(EVERYSTATE_THREAD_STACK_BYTES)
            .spawn(move || {
                everystate::arena::run(move || {
                    run_model_worker(
                        formal_spec,
                        defaults,
                        search_roots,
                        mapped_actions,
                        http_groupable_actions,
                        same_action_groups,
                        templates,
                        seed,
                        init_tx,
                        cmd_rx,
                    );
                });
            })
            .context("failed to spawn everystate exploration worker thread")?;

        let info = init_rx
            .recv()
            .map_err(|_| anyhow!("everystate exploration worker terminated before init"))??;

        Ok(Self {
            info,
            cmd_tx: Some(cmd_tx),
            handle: Some(handle),
        })
    }

    pub(crate) fn generate_trace(
        &self,
        max_depth: usize,
        concurrency: f64,
        confirmed_covered: &BTreeSet<String>,
    ) -> Result<CandidateTrace> {
        let tx = self
            .cmd_tx
            .as_ref()
            .ok_or_else(|| anyhow!("model driver already shut down"))?;
        let (reply_tx, reply_rx) = mpsc::channel();
        tx.send(ModelCmd::GenerateTrace {
            max_depth,
            concurrency,
            confirmed_covered: confirmed_covered.clone(),
            reply: reply_tx,
        })
        .map_err(|_| anyhow!("everystate model worker channel closed"))?;
        reply_rx
            .recv()
            .map_err(|_| anyhow!("everystate model worker dropped reply channel"))?
    }

    pub(super) fn reground_trace(
        &self,
        init_index: usize,
        plan: Vec<EventPlan>,
    ) -> Result<Option<CandidateTrace>> {
        let tx = self
            .cmd_tx
            .as_ref()
            .ok_or_else(|| anyhow!("model driver already shut down"))?;
        let (reply_tx, reply_rx) = mpsc::channel();
        tx.send(ModelCmd::RegroundTrace {
            init_index,
            plan,
            reply: reply_tx,
        })
        .map_err(|_| anyhow!("everystate model worker channel closed"))?;
        reply_rx
            .recv()
            .map_err(|_| anyhow!("everystate model worker dropped reply channel"))?
    }
}

impl Drop for ModelDriver {
    fn drop(&mut self) {
        self.cmd_tx.take();
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn run_model_worker(
    formal_spec: FormalSpec,
    defaults: FormalDefaults,
    search_roots: Vec<PathBuf>,
    mapped_actions: BTreeSet<String>,
    http_groupable_actions: BTreeSet<String>,
    same_action_groups: Vec<String>,
    templates: BTreeMap<String, ActionTemplate>,
    seed: u64,
    init_tx: mpsc::Sender<Result<ModelInitInfo>>,
    cmd_rx: mpsc::Receiver<ModelCmd>,
) {
    let loaded = match formal::load_model(&formal_spec, &defaults, &search_roots) {
        Ok(l) => l,
        Err(e) => {
            let _ = init_tx.send(Err(anyhow!("{e}")));
            return;
        }
    };

    let model = &loaded.model;
    let respect_constraints = formal_spec.constraints.unwrap_or(true);
    let ck = Checker::new(
        model,
        CheckOptions {
            check_deadlock: false,
            record_graph: false,
            lncheck: LnCheck::Off,
            par: None,
            store: None,
            continuation: false,
            coverage: false,
        },
    );

    if let Some(res) = ck.check_assumptions() {
        let _ = init_tx.send(Err(anyhow!(
            "TLA+ assumption failed: {}",
            res.message.unwrap_or_else(|| res.status.to_string())
        )));
        return;
    }

    let declared_actions: Vec<String> = model
        .actions
        .iter()
        .map(|a| a.part_name().to_string())
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();

    let mapped_declared_actions: Vec<String> = declared_actions
        .iter()
        .filter(|a| mapped_actions.contains(*a))
        .cloned()
        .collect();

    if mapped_declared_actions.is_empty() {
        let _ = init_tx.send(Err(anyhow!(
            "action_map.actions has no overlap with TLA+ model '{}' declared actions [{}]",
            model.root_name,
            declared_actions.join(", ")
        )));
        return;
    }

    let raw_inits = match ck.enumerate_init() {
        Ok(states) => states,
        Err(e) => {
            let _ = init_tx.send(Err(anyhow!("{}", ck.describe_err(&e, true))));
            return;
        }
    };

    let nvars = model.vars.len();
    let mut init_states: Vec<(StateRef, u64)> = Vec::new();
    let mut seen_init_hashes: HashSet<u64> = HashSet::new();
    for st in raw_inits {
        if respect_constraints {
            match state_passes_constraints(&ck, model, None, &st) {
                Ok(true) => {}
                Ok(false) => continue,
                Err(e) => {
                    let _ = init_tx.send(Err(anyhow!("{}", ck.describe_err(&e, true))));
                    return;
                }
            }
        }
        let h = match hash_state(&st, nvars) {
            Ok(h) => h,
            Err(e) => {
                let _ = init_tx.send(Err(anyhow!("{}", ck.describe_err(&e, true))));
                return;
            }
        };
        if seen_init_hashes.insert(h) {
            init_states.push((st, h));
        }
    }

    if init_states.is_empty() {
        let _ = init_tx.send(Err(anyhow!(
            "TLA+ model '{}' produced 0 valid Init states",
            model.root_name
        )));
        return;
    }

    let info = ModelInitInfo {
        spec_path: loaded.spec_path.clone(),
        declared_actions,
    };

    if init_tx.send(Ok(info)).is_err() {
        return;
    }

    let forbidden = ForbiddenCalls::new(model, &ck, &loaded.spec_path, templates);
    let mut state = WorkerExplorerState {
        rng: SplitMix64::new(seed),
        global_visited_states: HashSet::new(),
        global_action_hits: BTreeMap::new(),
        global_label_hits: BTreeMap::new(),
        init_hits: vec![0usize; init_states.len()],
        forbidden_rng: SplitMix64::new(!seed),
        forbidden_hits: ForbiddenHits::default(),
    };

    while let Ok(cmd) = cmd_rx.recv() {
        match cmd {
            ModelCmd::GenerateTrace {
                max_depth,
                concurrency,
                confirmed_covered,
                reply,
            } => {
                let res = generate_guided_trace(
                    model,
                    &ck,
                    &loaded.spec_path,
                    loaded.cfg_path.as_deref(),
                    &init_states,
                    respect_constraints,
                    &mapped_actions,
                    &http_groupable_actions,
                    &same_action_groups,
                    &forbidden,
                    max_depth,
                    concurrency,
                    &confirmed_covered,
                    &mut state,
                );
                let _ = reply.send(res);
            }
            ModelCmd::RegroundTrace {
                init_index,
                plan,
                reply,
            } => {
                let res = reground_plan(
                    model,
                    &ck,
                    &loaded.spec_path,
                    loaded.cfg_path.as_deref(),
                    &init_states,
                    respect_constraints,
                    &forbidden,
                    init_index,
                    &plan,
                );
                let _ = reply.send(res);
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn reground_plan(
    model: &Model,
    ck: &Checker<'_>,
    spec_path: &Path,
    cfg_path: Option<&Path>,
    init_states: &[(StateRef, u64)],
    respect_constraints: bool,
    forbidden: &ForbiddenCalls<'_>,
    init_index: usize,
    plan: &[EventPlan],
) -> Result<Option<CandidateTrace>> {
    if plan.is_empty() || init_index >= init_states.len() {
        return Ok(None);
    }
    let nvars = model.vars.len();
    let (mut cur_state, init_hash) = init_states[init_index].clone();
    let initial_state = state_to_json_map(model, &cur_state);
    let mut cur_json = initial_state.clone();
    let mut visited_state_hashes = vec![init_hash];
    let mut events = Vec::with_capacity(plan.len());
    let mut saved = BTreeSet::new();

    for (pos, step_plan) in plan.iter().enumerate() {
        match step_plan {
            EventPlan::Sequential { act_idx } => {
                let Some((next_state, next_hash)) = find_action_successor(
                    model,
                    ck,
                    &cur_state,
                    *act_idx,
                    nvars,
                    respect_constraints,
                )?
                else {
                    return Ok(None);
                };
                let next_json = state_to_json_map(model, &next_state);
                let tr =
                    transition_from_action(&model.actions[*act_idx], cur_json, next_json.clone());
                visited_state_hashes.push(next_hash);
                forbidden.record_saved(&tr, &mut saved)?;
                events.push(CandidateEvent::Sequential {
                    act_idx: *act_idx,
                    transition: tr,
                });
                cur_state = next_state;
                cur_json = next_json;
            }
            EventPlan::Forbidden { act_idx } => {
                let at = Position {
                    state: &cur_state,
                    json: &cur_json,
                    saved: &saved,
                };
                let Some(event) = forbidden.reground(&at, *act_idx)? else {
                    return Ok(None);
                };
                events.push(event);
            }
            EventPlan::ConcurrentBurst { act_indices, .. } => {
                if act_indices.len() < 2 {
                    return Ok(None);
                }
                let unique_set: HashSet<usize> = act_indices.iter().copied().collect();
                let all_distinct = unique_set.len() == act_indices.len();

                if all_distinct
                    && let Some((
                        transitions,
                        intermediate_hashes,
                        final_state,
                        final_json,
                        final_hash,
                    )) = execute_commuting_sequence(
                        model,
                        ck,
                        &cur_state,
                        &cur_json,
                        nvars,
                        respect_constraints,
                        act_indices,
                    )?
                {
                    visited_state_hashes.extend(intermediate_hashes);
                    visited_state_hashes.push(final_hash);
                    events.push(CandidateEvent::ConcurrentBurst {
                        act_indices: act_indices.clone(),
                        transitions,
                        commuting: true,
                    });
                    cur_state = final_state;
                    cur_json = final_json;
                } else {
                    // Non-commuting burst must be the final event because winner is nondeterministic.
                    if pos + 1 != plan.len() {
                        return Ok(None);
                    }
                    let mut transitions = Vec::with_capacity(act_indices.len());
                    for &act_idx in act_indices {
                        let Some((next_state, next_hash)) = find_action_successor(
                            model,
                            ck,
                            &cur_state,
                            act_idx,
                            nvars,
                            respect_constraints,
                        )?
                        else {
                            return Ok(None);
                        };
                        let next_json = state_to_json_map(model, &next_state);
                        transitions.push(transition_from_action(
                            &model.actions[act_idx],
                            cur_json.clone(),
                            next_json,
                        ));
                        visited_state_hashes.push(next_hash);
                    }
                    events.push(CandidateEvent::ConcurrentBurst {
                        act_indices: act_indices.clone(),
                        transitions,
                        commuting: false,
                    });
                }
            }
        }
    }

    Ok(Some(CandidateTrace {
        root_name: model.root_name.clone(),
        spec_path: spec_path.to_path_buf(),
        cfg_path: cfg_path.map(Path::to_path_buf),
        init_index,
        initial_state,
        events,
        visited_state_hashes,
    }))
}

fn detect_http_groupable_actions(action_map: &ActionMap) -> BTreeSet<String> {
    action_map
        .actions
        .iter()
        .filter(|(_, tpl)| template_is_http_concurrent_eligible(tpl))
        .map(|(name, _)| name.clone())
        .collect()
}

fn template_is_http_concurrent_eligible(tpl: &ActionTemplate) -> bool {
    if tpl.steps.len() != 1 {
        return false;
    }
    let Some(map) = tpl.steps[0].as_mapping() else {
        return false;
    };
    let is_http = map
        .get(serde_yaml::Value::String("type".to_string()))
        .and_then(serde_yaml::Value::as_str)
        == Some("http");
    if !is_http {
        return false;
    }
    let has_save = map
        .get(serde_yaml::Value::String("save".to_string()))
        .and_then(serde_yaml::Value::as_mapping)
        .is_some_and(|m| !m.is_empty());
    if has_save {
        return false;
    }
    if let Some(expect) = map
        .get(serde_yaml::Value::String("expect".to_string()))
        .and_then(serde_yaml::Value::as_mapping)
    {
        let has_headers = expect
            .get(serde_yaml::Value::String("headers".to_string()))
            .and_then(serde_yaml::Value::as_mapping)
            .is_some_and(|m| !m.is_empty());
        let has_raw = expect
            .get(serde_yaml::Value::String("raw".to_string()))
            .is_some_and(|v| !v.is_null());
        if has_headers || has_raw {
            return false;
        }
    }
    true
}
