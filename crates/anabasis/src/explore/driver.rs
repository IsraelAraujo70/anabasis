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
use crate::formal::{
    self, EVERYSTATE_THREAD_STACK_BYTES, hash_state, state_passes_constraints, state_to_json_map,
};
use crate::spec::FormalSpec;
use crate::synthesize::{ActionMap, MappedAction, TraceTransition, transition_from_action};

use super::forbidden::{ForbiddenCalls, ForbiddenHits, Position, SkippedCall};
use super::strategy::{
    WorkerExplorerState, execute_commuting_sequence, find_action_successor, generate_guided_trace,
};

/// Keeps the draw of `--swarm` apart from the walk's own: the same seed gives another sequence.
const SWARM_SEED_SALT: u64 = 0x5eed_5a47_c0de_f00d;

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
        /// The service may have disabled the call by itself, so a refusal is right too. The walk
        /// goes on as if it had been accepted.
        contested: bool,
    },
    ConcurrentBurst {
        act_indices: Vec<usize>,
        transitions: Vec<TraceTransition>,
        commuting: bool,
        /// The requests do not get in each other's way, but the service may have disabled one by
        /// itself.
        contested: bool,
    },
    /// A call the model does not allow in this state. `transition` leads to the same state.
    Forbidden {
        act_idx: usize,
        transition: TraceTransition,
        reason: String,
        /// The model allows it in no state the service may be in. If that could not be told, the
        /// checker has to judge the answer, and this is the last event.
        proven: bool,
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
    /// Each step the walk took alone: the state it left, the call, the state it reached. A burst
    /// is not in it.
    pub(crate) edges: Vec<(u64, String, u64)>,
    /// Forbidden calls that the walk passed over.
    pub(crate) skipped: Vec<SkippedCall>,
    /// Actions that the model forbids somewhere in the walk, and that are no forbidden call.
    pub(crate) not_candidates: Vec<SkippedCall>,
}

impl CandidateTrace {
    pub(super) fn event_plans(&self) -> Vec<EventPlan> {
        self.events.iter().map(CandidateEvent::plan).collect()
    }

    /// The last event is a call that the model may allow, as far as could be told.
    pub(super) fn ends_unproven(&self) -> bool {
        let last = self.events.last();
        matches!(last, Some(CandidateEvent::Forbidden { proven: false, .. }))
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
        /// With `swarm`, the actions the walk may not turn off.
        keep_on: BTreeSet<String>,
        reply: mpsc::Sender<Result<CandidateTrace>>,
    },
    RegroundTrace {
        init_index: usize,
        plan: Vec<EventPlan>,
        thorough: bool,
        reply: mpsc::Sender<Result<Option<CandidateTrace>>>,
    },
}

pub(crate) struct ModelDriver {
    pub(crate) info: ModelInitInfo,
    cmd_tx: Option<mpsc::Sender<ModelCmd>>,
    handle: Option<JoinHandle<()>>,
}

impl ModelDriver {
    #[cfg(test)]
    pub(crate) fn spawn(
        formal_spec: FormalSpec,
        defaults: FormalDefaults,
        search_roots: Vec<PathBuf>,
        action_map: &ActionMap,
        seed: u64,
    ) -> Result<Self> {
        Self::spawn_swarm(formal_spec, defaults, search_roots, action_map, seed, false)
    }

    /// As [`ModelDriver::spawn`]; with `swarm`, each walk turns on only a random part of the
    /// actions.
    pub(crate) fn spawn_swarm(
        formal_spec: FormalSpec,
        defaults: FormalDefaults,
        search_roots: Vec<PathBuf>,
        action_map: &ActionMap,
        seed: u64,
        swarm: bool,
    ) -> Result<Self> {
        let action_map = action_map.clone();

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
                        action_map,
                        seed,
                        swarm,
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

    #[cfg(test)]
    pub(crate) fn generate_trace(
        &self,
        max_depth: usize,
        concurrency: f64,
        confirmed_covered: &BTreeSet<String>,
    ) -> Result<CandidateTrace> {
        self.generate_trace_keeping(max_depth, concurrency, confirmed_covered, &BTreeSet::new())
    }

    /// As [`ModelDriver::generate_trace`]; `keep_on` are actions a swarm walk may not turn off.
    pub(crate) fn generate_trace_keeping(
        &self,
        max_depth: usize,
        concurrency: f64,
        confirmed_covered: &BTreeSet<String>,
        keep_on: &BTreeSet<String>,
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
            keep_on: keep_on.clone(),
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
        self.reground(init_index, plan, false)
    }

    /// The same, looking at many more states to tell whether the model forbids the last call.
    pub(super) fn reground_thoroughly(
        &self,
        init_index: usize,
        plan: Vec<EventPlan>,
    ) -> Result<Option<CandidateTrace>> {
        self.reground(init_index, plan, true)
    }

    fn reground(
        &self,
        init_index: usize,
        plan: Vec<EventPlan>,
        thorough: bool,
    ) -> Result<Option<CandidateTrace>> {
        let tx = self
            .cmd_tx
            .as_ref()
            .ok_or_else(|| anyhow!("model driver already shut down"))?;
        let (reply_tx, reply_rx) = mpsc::channel();
        tx.send(ModelCmd::RegroundTrace {
            init_index,
            plan,
            thorough,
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
    action_map: ActionMap,
    seed: u64,
    swarm: bool,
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
            watch: None,
        },
    );

    if let Some(res) = ck.check_assumptions() {
        let _ = init_tx.send(Err(anyhow!(
            "TLA+ assumption failed: {}",
            res.message.unwrap_or_else(|| res.status.to_string())
        )));
        return;
    }

    let declared_actions = formal::declared_actions(model);
    if let Err(e) = action_map.check_names(&declared_actions) {
        let _ = init_tx.send(Err(e));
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

    let forbidden = ForbiddenCalls::new(model, &ck, &loaded.spec_path, action_map.clone());
    let mut state = WorkerExplorerState {
        rng: SplitMix64::new(seed),
        global_visited_states: HashSet::new(),
        global_action_hits: BTreeMap::new(),
        global_label_hits: BTreeMap::new(),
        init_hits: vec![0usize; init_states.len()],
        forbidden_rng: SplitMix64::new(!seed),
        forbidden_hits: ForbiddenHits::default(),
        swarm: swarm.then(|| SplitMix64::new(seed ^ SWARM_SEED_SALT)),
    };

    while let Ok(cmd) = cmd_rx.recv() {
        match cmd {
            ModelCmd::GenerateTrace {
                max_depth,
                concurrency,
                confirmed_covered,
                keep_on,
                reply,
            } => {
                let res = generate_guided_trace(
                    model,
                    &ck,
                    &loaded.spec_path,
                    loaded.cfg_path.as_deref(),
                    &init_states,
                    respect_constraints,
                    &action_map,
                    &forbidden,
                    max_depth,
                    concurrency,
                    &confirmed_covered,
                    &keep_on,
                    &mut state,
                );
                let _ = reply.send(res);
            }
            ModelCmd::RegroundTrace {
                init_index,
                plan,
                thorough,
                reply,
            } => {
                let work = || {
                    reground_plan(
                        model,
                        &ck,
                        &loaded.spec_path,
                        loaded.cfg_path.as_deref(),
                        &init_states,
                        respect_constraints,
                        &action_map,
                        &forbidden,
                        init_index,
                        &plan,
                    )
                };
                let res = if thorough {
                    forbidden.thoroughly(work)
                } else {
                    work()
                };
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
    action_map: &ActionMap,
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

    // After an internal action that no step shows, the service may not have moved yet.
    let mut after_silent = false;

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
                let contested = forbidden.is_contested(&cur_state, *act_idx)?;
                if contested
                    && (!forbidden.is_one_request(*act_idx)
                        || (forbidden.saves(*act_idx) && pos + 1 != plan.len()))
                {
                    return Ok(None);
                }
                let next_json = state_to_json_map(model, &next_state);
                let tr =
                    transition_from_action(&model.actions[*act_idx], cur_json, next_json.clone());
                after_silent = action_map.is_silent(&tr.action);
                if !after_silent {
                    visited_state_hashes.push(next_hash);
                }
                forbidden.record_saved(&tr, &mut saved)?;
                events.push(CandidateEvent::Sequential {
                    act_idx: *act_idx,
                    transition: tr,
                    contested,
                });
                cur_state = next_state;
                cur_json = next_json;
            }
            EventPlan::Forbidden { act_idx } => {
                if after_silent {
                    return Ok(None);
                }
                let at = Position {
                    state: &cur_state,
                    json: &cur_json,
                    saved: &saved,
                };
                let Some(event) = forbidden.reground(&at, *act_idx, pos + 1 == plan.len())? else {
                    return Ok(None);
                };
                events.push(event);
            }
            EventPlan::ConcurrentBurst { act_indices, .. } => {
                if act_indices.len() < 2 {
                    return Ok(None);
                }
                after_silent = false;
                let unique_set: HashSet<usize> = act_indices.iter().copied().collect();
                let joint = if unique_set.len() == act_indices.len() {
                    execute_commuting_sequence(
                        model,
                        ck,
                        &cur_state,
                        &cur_json,
                        nvars,
                        respect_constraints,
                        act_indices,
                    )?
                } else {
                    None
                };
                let mut contested = false;
                for act_idx in act_indices {
                    contested |= joint.is_some() && forbidden.is_contested(&cur_state, *act_idx)?;
                }

                if !contested
                    && let Some((
                        transitions,
                        intermediate_hashes,
                        final_state,
                        final_json,
                        final_hash,
                    )) = joint
                {
                    visited_state_hashes.extend(intermediate_hashes);
                    visited_state_hashes.push(final_hash);
                    events.push(CandidateEvent::ConcurrentBurst {
                        act_indices: act_indices.clone(),
                        transitions,
                        commuting: true,
                        contested: false,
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
                        contested,
                    });
                }
            }
        }
    }

    drop_silent_tail(&mut events, action_map);
    Ok(Some(CandidateTrace {
        root_name: model.root_name.clone(),
        spec_path: spec_path.to_path_buf(),
        cfg_path: cfg_path.map(Path::to_path_buf),
        init_index,
        initial_state,
        events,
        visited_state_hashes,
        edges: Vec::new(),
        skipped: Vec::new(),
        not_candidates: Vec::new(),
    }))
}

/// Removes the internal actions that nothing follows: no step would show them.
pub(super) fn drop_silent_tail(events: &mut Vec<CandidateEvent>, action_map: &ActionMap) -> usize {
    let mut dropped = 0;
    while let Some(CandidateEvent::Sequential { transition, .. }) = events.last()
        && action_map.is_silent(&transition.action)
    {
        events.pop();
        dropped += 1;
    }
    dropped
}

/// Whether the action is one request that may be sent together with others.
pub(super) fn fits_a_burst(action: &MappedAction) -> bool {
    let Some(step) = action.single_request() else {
        return false;
    };
    let filled = |value: Option<&serde_yaml::Value>| {
        value.is_some_and(|v| match v {
            serde_yaml::Value::Null => false,
            serde_yaml::Value::Mapping(map) => !map.is_empty(),
            serde_yaml::Value::Sequence(list) => !list.is_empty(),
            _ => true,
        })
    };
    let expect = |key: &str| step.get("expect").and_then(|e| e.get(key));
    !filled(step.get("save")) && !filled(expect("headers")) && !filled(expect("raw"))
}
