//! Trace extraction modes (`counterexample`, `action`, `suite-uncovered`),
//! bounded `everystate` worker orchestration, and TLA+ state/action conversion.

use std::cell::Cell;
use std::collections::{BTreeMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::rc::Rc;

use anyhow::{Result, anyhow, bail};
use everystate::checker::{CheckOptions, Checker, Events, LnCheck};
use everystate::conform::{Json as EverystateJson, to_json};
use everystate::eval::{Evaluator, StateRef};
use everystate::host::{Host, HostRef};
use everystate::intern::R;
use everystate::model::{Action, Model};
use everystate::value::Hasher;
use serde_json::{Map, Number, Value};

use crate::config::FormalDefaults;
use crate::formal::{self, FormalLoadError, FormalLoadErrorKind};
use crate::spec::{BurstAction, FormalSpec, HttpStep, StatusExpect, refusal_statuses};

use super::action_map::{ActionMap, MappedAction};
use super::emit::{
    build_probe_formal_spec, build_search_roots, compile_trace_to_spec, display_path,
    write_single_output,
};
use super::{
    SkippedSynthesis, SynthesizeMode, SynthesizeOptions, SynthesizeReport, SynthesizeStatus,
    SynthesizedSpecSummary,
};

/// Stack size (8 MiB) for dedicated `everystate` arena worker threads.
const EVERYSTATE_THREAD_STACK_BYTES: usize = 8 * 1024 * 1024;

// -----------------------------------------------------------------------------
// Internal trace representation
// -----------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub(crate) struct TraceTransition {
    pub(crate) action: String,
    pub(crate) action_label: Option<String>,
    pub(crate) params: Vec<Value>,
    pub(crate) named_params: BTreeMap<String, Value>,
    pub(crate) prev_state: BTreeMap<String, Value>,
    pub(crate) state: BTreeMap<String, Value>,
}

impl TraceTransition {
    /// This transition as the entry of a burst for `http`, the request that asks for it, which may
    /// already be observed with one.
    pub(crate) fn entry_of(&self, tpl: &MappedAction, http: &HttpStep) -> BurstAction {
        let own = http.observe.as_ref().and_then(|o| o.burst.first()?.clone());
        own.unwrap_or_else(|| self.burst_action(tpl, &http.expect.status))
    }

    /// The parameters as `observe` takes them.
    pub(crate) fn params_json(&self) -> Option<Value> {
        (!self.params.is_empty()).then(|| Value::Array(self.params.clone()))
    }

    /// This transition as one entry of an `observe.burst`, for a request with this `expect.status`.
    ///
    /// The model may have an action for a refusal, whose own answer is a 409 and never a success.
    /// No status says that such an action did not happen.
    pub(crate) fn burst_action(&self, tpl: &MappedAction, expect: &StatusExpect) -> BurstAction {
        let is_own_answer = |status: &u16| expect.accepts(*status);
        let refusals = refusal_statuses(tpl.refused.as_deref());
        let refused =
            if refusals.iter().any(is_own_answer) && !(200..300).any(|s| is_own_answer(&s)) {
                Some(Vec::new())
            } else {
                tpl.refused.clone()
            };
        BurstAction {
            action: self.action.clone(),
            params: self.params_json(),
            effect_optional: tpl.effect_optional,
            refused,
            refused_when_disabled: false,
        }
    }
}

#[derive(Debug, Clone)]
pub(super) enum TraceKind {
    Counterexample {
        violation: String,
        invariant: Option<String>,
    },
    ActionWitness {
        target_action: String,
    },
}

#[derive(Debug, Clone)]
pub(super) struct ExtractedTrace {
    pub(super) kind: TraceKind,
    pub(super) root_name: String,
    pub(super) spec_path: Option<PathBuf>,
    pub(super) cfg_path: Option<PathBuf>,
    pub(super) initial_state: BTreeMap<String, Value>,
    pub(super) transitions: Vec<TraceTransition>,
    pub(super) states_explored: usize,
}

// -----------------------------------------------------------------------------
// Mode 1: Counterexample synthesis via `everystate::checker::Checker`
// -----------------------------------------------------------------------------

enum CounterexampleOutcome {
    Found {
        trace: ExtractedTrace,
    },
    NoViolation {
        spec_path: String,
        cfg_path: Option<String>,
        states_explored: usize,
        budget_exceeded: bool,
    },
}

pub(super) fn synthesize_counterexample(
    opts: &SynthesizeOptions<'_>,
    action_map: &ActionMap,
    concurrency_enabled: bool,
) -> Result<SynthesizeReport> {
    let spec_arg = opts
        .spec
        .ok_or_else(|| anyhow!("--spec <TLA> is required in counterexample mode"))?;
    let probe_formal = build_probe_formal_spec(spec_arg, opts.cfg, action_map)?;
    let search_roots = build_search_roots(opts, spec_arg);

    let outcome = run_counterexample_check(
        &probe_formal,
        action_map,
        opts.formal_defaults,
        &search_roots,
        opts.max_states,
        opts.max_depth,
    )?;

    match outcome {
        CounterexampleOutcome::NoViolation {
            spec_path,
            cfg_path,
            states_explored,
            budget_exceeded,
        } => {
            let message = if budget_exceeded {
                format!(
                    "No counterexample found within budget (states_explored={states_explored}, max_states={}, max_depth={}).",
                    opts.max_states, opts.max_depth
                )
            } else {
                format!(
                    "Model holds: no invariant counterexample found ({states_explored} distinct state(s) explored)."
                )
            };
            Ok(SynthesizeReport {
                status: SynthesizeStatus::NoCounterexample,
                mode: SynthesizeMode::Counterexample,
                spec_path: Some(spec_path),
                cfg_path,
                violation: None,
                invariant: None,
                budget_exceeded,
                states_explored,
                message,
                specs: Vec::new(),
                skipped: Vec::new(),
            })
        }
        CounterexampleOutcome::Found { trace } => {
            let (violation, invariant) = match &trace.kind {
                TraceKind::Counterexample {
                    violation,
                    invariant,
                } => (Some(violation.clone()), invariant.clone()),
                TraceKind::ActionWitness { .. } => (None, None),
            };
            let target = invariant
                .clone()
                .or_else(|| violation.clone())
                .unwrap_or_else(|| "counterexample".to_string());
            let spec_path_str = trace.spec_path.as_deref().map(display_path);
            let cfg_path_str = trace.cfg_path.as_deref().map(display_path);
            let states_explored = trace.states_explored;

            let compiled = compile_trace_to_spec(
                &trace,
                action_map,
                concurrency_enabled,
                opts.out,
                opts.search_roots,
                None,
            )?;
            compiled.spec.check_reads_state()?;

            let out_file = write_single_output(opts.out, &compiled)?;
            let summary = SynthesizedSpecSummary {
                id: compiled.spec.id.clone(),
                title: compiled.spec.title.clone(),
                target: target.clone(),
                yaml: out_file.is_none().then_some(compiled.yaml),
                out_file,
                steps: compiled.spec.steps.len(),
                trace_len: compiled.trace_len,
                concurrent_groups: compiled.concurrent_groups,
                actions: compiled.actions,
                not_driven: compiled.not_driven,
            };

            Ok(SynthesizeReport {
                status: SynthesizeStatus::Synthesized,
                mode: SynthesizeMode::Counterexample,
                spec_path: spec_path_str,
                cfg_path: cfg_path_str,
                violation,
                invariant,
                budget_exceeded: false,
                states_explored,
                message: format!(
                    "Synthesized counterexample reproduction '{}' for {} ({} step(s) from {} transition(s)).",
                    summary.id, target, summary.steps, summary.trace_len
                ),
                specs: vec![summary],
                skipped: Vec::new(),
            })
        }
    }
}

/// Nothing of the search is reported while it runs.
struct Silent;
impl Events for Silent {}

/// Read-only `Host` wrapper that enforces `--max-states` and `--max-depth`
/// during `everystate::checker::Checker::run`.
struct BudgetedHost {
    inner: HostRef,
    ev: &'static Evaluator,
    max_states: usize,
    max_depth: usize,
    /// It said to stop: from then on no evaluation can be trusted.
    stopped: Rc<Cell<bool>>,
}

impl Host for BudgetedHost {
    fn read_file(&self, path: &str) -> std::result::Result<Vec<u8>, String> {
        self.inner.read_file(path)
    }

    fn write_file(&self, path: &str, data: &[u8]) -> std::result::Result<(), String> {
        self.inner.write_file(path, data)
    }

    fn append_file(&self, path: &str, data: &[u8]) -> std::result::Result<(), String> {
        self.inner.append_file(path, data)
    }

    fn exists(&self, path: &str) -> bool {
        self.inner.exists(path)
    }

    fn env(&self) -> Vec<(String, String)> {
        self.inner.env()
    }

    fn exec(
        &self,
        command: &[String],
        env: Option<&[(String, String)]>,
    ) -> std::result::Result<(i32, String, String), String> {
        self.inner.exec(command, env)
    }

    fn print(&self, s: &str) {
        self.inner.print(s);
    }

    fn now_ms(&self) -> f64 {
        self.inner.now_ms()
    }

    fn cwd(&self) -> String {
        self.inner.cwd()
    }

    fn cancelled(&self) -> bool {
        let distinct = self.ev.stats.distinct.get();
        let diameter = self.ev.stats.diameter.get();
        let over_states = distinct > 0 && (distinct as usize) >= self.max_states;
        // `diameter` is 1-based (1 = Init, 2 = depth 1, ...).
        let over_depth = diameter > 0 && (diameter as usize) > self.max_depth.saturating_add(1);
        let stop = self.stopped.get() || over_states || over_depth || self.inner.cancelled();
        self.stopped.set(stop);
        stop
    }

    fn has_cancel(&self) -> bool {
        true
    }
}

fn run_counterexample_check(
    formal_spec: &FormalSpec,
    action_map: &ActionMap,
    defaults: &FormalDefaults,
    search_roots: &[PathBuf],
    max_states: usize,
    max_depth: usize,
) -> Result<CounterexampleOutcome> {
    let formal_spec = formal_spec.clone();
    let action_map = action_map.clone();
    let defaults = defaults.clone();
    let search_roots = search_roots.to_vec();

    run_in_everystate_thread(move || {
        let loaded = formal::load_model(&formal_spec, &defaults, &search_roots)
            .map_err(|e| anyhow!("{e}"))?;
        let model = &loaded.model;
        action_map.check_names(&formal::declared_actions(model))?;

        let prev_host = model.ev.host.borrow().clone();
        let stopped = Rc::new(Cell::new(false));
        let budgeted: HostRef = Rc::new(BudgetedHost {
            inner: prev_host,
            ev: model.ev,
            max_states,
            max_depth,
            stopped: stopped.clone(),
        });
        *model.ev.host.borrow_mut() = budgeted;
        // The model was loaded with a host that never stops a run, so nothing would ask this one.
        everystate::eval::set_cancel_enabled(true);

        let mut ck = Checker::new(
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
        let res = ck.run(&mut Silent);
        let states_explored = usize::try_from(res.distinct).unwrap_or(usize::MAX);

        match res.status {
            _ if stopped.get() => Ok(CounterexampleOutcome::NoViolation {
                spec_path: display_path(&loaded.spec_path),
                cfg_path: loaded.cfg_path.as_deref().map(display_path),
                states_explored,
                budget_exceeded: true,
            }),
            "ok" => Ok(CounterexampleOutcome::NoViolation {
                spec_path: display_path(&loaded.spec_path),
                cfg_path: loaded.cfg_path.as_deref().map(display_path),
                states_explored,
                budget_exceeded: false,
            }),
            "invariant" | "invariant-init" | "implied-init" | "action-property" | "liveness" => {
                let raw_trace = res.trace.ok_or_else(|| {
                    anyhow!(
                        "everystate reported '{}' violation without a counterexample trace",
                        res.status
                    )
                })?;
                if raw_trace.is_empty() {
                    bail!(
                        "everystate reported '{}' violation with an empty trace",
                        res.status
                    );
                }

                let initial_state = state_to_json_map(model, &raw_trace[0].state);
                let mut transitions = Vec::with_capacity(raw_trace.len().saturating_sub(1));
                let mut prev_state = initial_state.clone();

                for step in raw_trace.iter().skip(1) {
                    let act_idx = step.action.ok_or_else(|| {
                        anyhow!("counterexample step after Init has no associated TLA+ action")
                    })?;
                    let act = &model.actions[act_idx];
                    let next_state = state_to_json_map(model, &step.state);
                    transitions.push(transition_from_action(act, prev_state, next_state.clone()));
                    prev_state = next_state;
                }

                Ok(CounterexampleOutcome::Found {
                    trace: ExtractedTrace {
                        kind: TraceKind::Counterexample {
                            violation: res.status.to_string(),
                            invariant: res.name,
                        },
                        root_name: model.root_name.clone(),
                        spec_path: Some(loaded.spec_path.clone()),
                        cfg_path: loaded.cfg_path.clone(),
                        initial_state,
                        transitions,
                        states_explored,
                    },
                })
            }
            other => {
                let detail = res
                    .message
                    .unwrap_or_else(|| format!("model checking failed with status '{other}'"));
                bail!("TLA+ model checker error ({other}): {detail}")
            }
        }
    })
}

// -----------------------------------------------------------------------------
// Mode 2: Bounded BFS witness synthesis for a target TLA+ action
// -----------------------------------------------------------------------------

pub(super) enum ActionSearchOutcome {
    Found {
        trace: ExtractedTrace,
    },
    Unreachable {
        spec_path: String,
        cfg_path: Option<String>,
        states_explored: usize,
        hit_budget: bool,
    },
}

pub(super) fn synthesize_action(
    opts: &SynthesizeOptions<'_>,
    action_map: &ActionMap,
    concurrency_enabled: bool,
) -> Result<SynthesizeReport> {
    let spec_arg = opts
        .spec
        .ok_or_else(|| anyhow!("--spec <TLA> is required in action mode"))?;
    let target_action = opts
        .target_action
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| anyhow!("--target-action <ACTION> is required in action mode"))?;

    if action_map.is_silent(target_action)
        && let Some(reason) = action_map.cannot_exercise(target_action)
    {
        bail!("cannot write a spec for '{target_action}': it is {reason}");
    }

    let probe_formal = build_probe_formal_spec(spec_arg, opts.cfg, action_map)?;
    let search_roots = build_search_roots(opts, spec_arg);

    let outcome = search_action_witness(
        &probe_formal,
        action_map,
        opts.formal_defaults,
        &search_roots,
        target_action,
        opts.max_states,
        opts.max_depth,
    )?;

    match outcome {
        ActionSearchOutcome::Unreachable {
            spec_path,
            cfg_path,
            states_explored,
            hit_budget,
        } => {
            let status = if hit_budget {
                SynthesizeStatus::UnreachableWithinBudget
            } else {
                SynthesizeStatus::Unreachable
            };
            let message = if hit_budget {
                format!(
                    "Action '{target_action}' was not reached within budget ({states_explored} state(s) explored, max_states={}, max_depth={}).",
                    opts.max_states, opts.max_depth
                )
            } else {
                format!(
                    "Action '{target_action}' is unreachable from Init ({states_explored} state(s) explored)."
                )
            };
            Ok(SynthesizeReport {
                status,
                mode: SynthesizeMode::Action,
                spec_path: Some(spec_path),
                cfg_path,
                violation: None,
                invariant: None,
                budget_exceeded: hit_budget,
                states_explored,
                message: message.clone(),
                specs: Vec::new(),
                skipped: vec![SkippedSynthesis {
                    action: target_action.to_string(),
                    reason: message,
                }],
            })
        }
        ActionSearchOutcome::Found { trace } => {
            let spec_path_str = trace.spec_path.as_deref().map(display_path);
            let cfg_path_str = trace.cfg_path.as_deref().map(display_path);
            let states_explored = trace.states_explored;

            let compiled = compile_trace_to_spec(
                &trace,
                action_map,
                concurrency_enabled,
                opts.out,
                opts.search_roots,
                None,
            )?;
            compiled.spec.check_reads_state()?;

            let out_file = write_single_output(opts.out, &compiled)?;
            let summary = SynthesizedSpecSummary {
                id: compiled.spec.id.clone(),
                title: compiled.spec.title.clone(),
                target: target_action.to_string(),
                yaml: out_file.is_none().then_some(compiled.yaml),
                out_file,
                steps: compiled.spec.steps.len(),
                trace_len: compiled.trace_len,
                concurrent_groups: compiled.concurrent_groups,
                actions: compiled.actions,
                not_driven: compiled.not_driven,
            };

            Ok(SynthesizeReport {
                status: SynthesizeStatus::Synthesized,
                mode: SynthesizeMode::Action,
                spec_path: spec_path_str,
                cfg_path: cfg_path_str,
                violation: None,
                invariant: None,
                budget_exceeded: false,
                states_explored,
                message: format!(
                    "Synthesized witness reproduction '{}' for action '{}' ({} step(s) from {} transition(s)).",
                    summary.id, target_action, summary.steps, summary.trace_len
                ),
                specs: vec![summary],
                skipped: Vec::new(),
            })
        }
    }
}

struct BfsNode {
    state: StateRef,
    parent: Option<usize>,
    action_idx: Option<usize>,
    depth: usize,
}

pub(super) fn search_action_witness(
    formal_spec: &FormalSpec,
    action_map: &ActionMap,
    defaults: &FormalDefaults,
    search_roots: &[PathBuf],
    target_action: &str,
    max_states: usize,
    max_depth: usize,
) -> Result<ActionSearchOutcome> {
    let formal_spec = formal_spec.clone();
    let action_map = action_map.clone();
    let defaults = defaults.clone();
    let search_roots = search_roots.to_vec();
    let target_action = target_action.to_string();

    run_in_everystate_thread(move || {
        let loaded = formal::load_model(&formal_spec, &defaults, &search_roots)
            .map_err(|e| anyhow!("{e}"))?;
        let model = &loaded.model;
        let declared = formal::declared_actions(model);
        action_map.check_names(&declared)?;
        if !declared.iter().any(|name| name == &target_action) {
            bail!(
                "target action '{target_action}' is not declared in {} (declared actions: [{}])",
                model.root_name,
                declared.join(", ")
            );
        }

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
            bail!(
                "TLA+ assumption failed during witness search: {}",
                res.message.unwrap_or_else(|| res.status.to_string())
            );
        }

        let nvars = model.vars.len();
        let mut nodes: Vec<BfsNode> = Vec::new();
        let mut queue: VecDeque<usize> = VecDeque::new();
        let mut visited: HashSet<u64> = HashSet::new();
        let mut hit_budget = false;

        let init_states = ck
            .enumerate_init()
            .map_err(|e| anyhow!("{}", ck.describe_err(&e, true)))?;

        for state in init_states {
            if respect_constraints
                && !state_passes_constraints(&ck, model, None, &state)
                    .map_err(|e| anyhow!("{}", ck.describe_err(&e, true)))?
            {
                continue;
            }
            let h =
                hash_state(&state, nvars).map_err(|e| anyhow!("{}", ck.describe_err(&e, true)))?;
            if !visited.insert(h) {
                continue;
            }
            if nodes.len() >= max_states {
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
            let cur_depth = nodes[cur_idx].depth;
            if cur_depth >= max_depth {
                hit_budget = true;
                continue;
            }

            let cur_state = nodes[cur_idx].state.clone();
            succs.clear();
            acts.clear();
            ck.successors(&cur_state, &mut succs, &mut acts)
                .map_err(|e| anyhow!("{}", ck.describe_err(&e, true)))?;

            for (succ_state, &act_raw) in succs.iter().zip(acts.iter()) {
                if respect_constraints
                    && !state_passes_constraints(&ck, model, Some(&cur_state), succ_state)
                        .map_err(|e| anyhow!("{}", ck.describe_err(&e, true)))?
                {
                    continue;
                }

                let act_idx = act_raw as usize;
                let act = &model.actions[act_idx];
                if act.part_name() == target_action {
                    let trace = reconstruct_bfs_trace(
                        model,
                        &loaded.spec_path,
                        loaded.cfg_path.as_deref(),
                        &nodes,
                        cur_idx,
                        act_idx,
                        succ_state,
                        &target_action,
                    );
                    return Ok(ActionSearchOutcome::Found { trace });
                }

                let h = hash_state(succ_state, nvars)
                    .map_err(|e| anyhow!("{}", ck.describe_err(&e, true)))?;
                if visited.insert(h) {
                    if nodes.len() >= max_states {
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

        Ok(ActionSearchOutcome::Unreachable {
            spec_path: display_path(&loaded.spec_path),
            cfg_path: loaded.cfg_path.as_deref().map(display_path),
            states_explored: nodes.len(),
            hit_budget,
        })
    })
}

#[allow(clippy::too_many_arguments)]
fn reconstruct_bfs_trace(
    model: &Model,
    spec_path: &Path,
    cfg_path: Option<&Path>,
    nodes: &[BfsNode],
    parent_idx: usize,
    final_act_idx: usize,
    final_state: &StateRef,
    target_action: &str,
) -> ExtractedTrace {
    let mut chain: Vec<(Option<usize>, BTreeMap<String, Value>)> = Vec::new();
    let mut cursor = Some(parent_idx);
    while let Some(idx) = cursor {
        let node = &nodes[idx];
        chain.push((node.action_idx, state_to_json_map(model, &node.state)));
        cursor = node.parent;
    }
    chain.reverse();
    chain.push((Some(final_act_idx), state_to_json_map(model, final_state)));

    let initial_state = chain.first().map(|(_, st)| st.clone()).unwrap_or_default();
    let mut transitions = Vec::with_capacity(chain.len().saturating_sub(1));
    let mut prev_state = initial_state.clone();
    for (act_opt, next_state) in chain.into_iter().skip(1) {
        if let Some(ai) = act_opt {
            let act = &model.actions[ai];
            transitions.push(transition_from_action(act, prev_state, next_state.clone()));
            prev_state = next_state;
        }
    }

    ExtractedTrace {
        kind: TraceKind::ActionWitness {
            target_action: target_action.to_string(),
        },
        root_name: model.root_name.clone(),
        spec_path: Some(spec_path.to_path_buf()),
        cfg_path: cfg_path.map(Path::to_path_buf),
        initial_state,
        transitions,
        states_explored: nodes.len(),
    }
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

pub(crate) fn hash_state(state: &StateRef, nvars: usize) -> R<u64> {
    let mut h = Hasher::new();
    for i in 0..nvars {
        h.value(&state.get(i))?;
    }
    Ok(h.finish())
}

// -----------------------------------------------------------------------------
// Everystate conversion & worker thread
// -----------------------------------------------------------------------------

pub(crate) fn transition_from_action(
    act: &Action,
    prev_state: BTreeMap<String, Value>,
    state: BTreeMap<String, Value>,
) -> TraceTransition {
    let mut params = Vec::with_capacity(act.part_vals().len());
    let mut named_params = BTreeMap::new();
    for (param_name, val) in act.part_vals() {
        let json_val = everystate_json_to_serde(&to_json(val));
        params.push(json_val.clone());
        named_params.insert(param_name.clone(), json_val);
    }
    TraceTransition {
        action: act.part_name().to_string(),
        action_label: Some(format!("{}{}", act.part_name(), act.part_params())),
        params,
        named_params,
        prev_state,
        state,
    }
}

pub(crate) fn state_to_json_map(model: &Model, state: &StateRef) -> BTreeMap<String, Value> {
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

pub(crate) fn run_in_everystate_thread<T, F>(f: F) -> Result<T>
where
    T: Send + 'static,
    F: FnOnce() -> Result<T> + Send + 'static,
{
    let handle = std::thread::Builder::new()
        .name("anabasis-synthesize".to_string())
        .stack_size(EVERYSTATE_THREAD_STACK_BYTES)
        .spawn(move || everystate::arena::run(f))
        .map_err(|e| FormalLoadError {
            kind: FormalLoadErrorKind::InternalError,
            message: format!("failed to spawn everystate worker thread: {e}"),
            path: None,
            module: None,
            line: None,
        })?;

    match handle.join() {
        Ok(result) => result,
        Err(payload) => {
            let detail = payload
                .downcast_ref::<&str>()
                .copied()
                .or_else(|| payload.downcast_ref::<String>().map(String::as_str))
                .unwrap_or("unknown panic");
            bail!("everystate synthesis worker panicked: {detail}");
        }
    }
}
