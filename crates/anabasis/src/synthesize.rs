//! Synthesizes runnable Anabasis reproduction YAML specs from TLA+
//! counterexamples, minimal action witnesses, and `suite.json` coverage gaps.
//!
//! Three synthesis modes are supported (`anabasis synthesize`):
//! 1. **`counterexample`**: runs `everystate::checker::Checker` inside a dedicated
//!    `everystate::arena::run` thread to find an invariant/property violation and
//!    compiles the counterexample trace into a reproduction YAML ready to test
//!    against the real API.
//! 2. **`action`**: runs bounded BFS over the TLA+ model to find the shortest
//!    `Init -> ... -> <target_action>` witness and compiles it to YAML.
//! 3. **`suite-uncovered`**: reads `formal_coverage` from `suite.json`, uses
//!    pre-computed uncovered-action witnesses (or runs bounded BFS when absent),
//!    and emits one validated YAML file per uncovered action.
//!
//! Every emitted YAML document is re-parsed and validated through
//! [`ReproductionSpec::parse_str`] before being written to disk.

use std::collections::{BTreeMap, BTreeSet, HashSet, VecDeque};
use std::path::{Component, Path, PathBuf};
use std::rc::Rc;

use anyhow::{Context, Result, anyhow, bail};
use clap::ValueEnum;
use everystate::checker::{CheckOptions, Checker, LnCheck, NoEvents};
use everystate::conform::{Json as EverystateJson, to_json};
use everystate::eval::{Evaluator, StateRef};
use everystate::host::{Host, HostRef};
use everystate::intern::R;
use everystate::model::{Action, Model};
use everystate::value::Hasher;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Number, Value};

use crate::config::FormalDefaults;
use crate::formal::{
    self, DEFAULT_WITNESS_MAX_DEPTH, DEFAULT_WITNESS_MAX_STATES, FormalLoadError,
    FormalLoadErrorKind, WitnessStep,
};
use crate::json_match;
use crate::spec::{
    FormalMode, FormalProbe, FormalSpec, HttpConcurrentExpect, HttpConcurrentStep, HttpStep,
    MAX_CONCURRENT_REQUESTS, MAX_FORMAL_HIDDEN, ObserveDefaults, ObserveSpec, ReproductionSpec,
    Requires, Role, StatusExpect, StatusOneOf, Step, deep_merge_state_value,
};

/// Stack size (8 MiB) for dedicated `everystate` arena worker threads.
const EVERYSTATE_THREAD_STACK_BYTES: usize = 8 * 1024 * 1024;

/// Default state-space cap for synthesis searches.
pub const DEFAULT_SYNTH_MAX_STATES: usize = DEFAULT_WITNESS_MAX_STATES;

/// Default depth cap for synthesis searches.
pub const DEFAULT_SYNTH_MAX_DEPTH: usize = DEFAULT_WITNESS_MAX_DEPTH;

/// Maximum nested placeholder resolution passes (e.g. `{{state.status.{{param.0}}}}`).
const MAX_PLACEHOLDER_PASSES: usize = 8;

/// Synthesis mode selected via `anabasis synthesize --mode`.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, ValueEnum)]
#[serde(rename_all = "kebab-case")]
pub enum SynthesizeMode {
    /// Model-check `.tla`/`.cfg` for an invariant violation counterexample.
    Counterexample,
    /// Find a shortest-path witness to `--target-action`.
    Action,
    /// Synthesize one YAML per uncovered action from `--suite <suite.json>`.
    SuiteUncovered,
}

/// Top-level schema for `action_map.yaml` (`deny_unknown_fields`).
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ActionMap {
    /// Prefix used when generating reproduction `id` values (default `"synth"`).
    #[serde(default = "default_id_prefix")]
    pub id_prefix: String,
    /// Optional `source:` metadata override copied into generated specs.
    #[serde(default)]
    pub source: Option<String>,
    /// Optional `requires:` block copied into generated specs.
    #[serde(default)]
    pub requires: Requires,
    /// Optional base `formal:` block copied into generated specs.
    #[serde(default)]
    pub formal: Option<FormalTemplate>,
    /// Optional concurrent-grouping rules (`http_concurrent`).
    #[serde(default)]
    pub concurrency: ConcurrencyConfig,
    /// Mapping from TLA+ action name to YAML step template list.
    pub actions: BTreeMap<String, ActionTemplate>,
}

fn default_id_prefix() -> String {
    "synth".to_string()
}

impl ActionMap {
    /// Reads and validates an `action_map.yaml` file from disk.
    pub fn load(path: &Path) -> Result<Self> {
        let text = std::fs::read_to_string(path)
            .with_context(|| format!("failed to read action map {}", path.display()))?;
        Self::parse_str(&text).with_context(|| format!("invalid action map in {}", path.display()))
    }

    /// Parses and validates an `action_map.yaml` string.
    pub fn parse_str(yaml: &str) -> Result<Self> {
        let map: Self = serde_yaml::from_str(yaml).context("failed to parse action map YAML")?;
        map.validate()?;
        Ok(map)
    }

    fn validate(&self) -> Result<()> {
        if self.id_prefix.trim().is_empty() {
            bail!("action map id_prefix cannot be empty");
        }
        if self.actions.is_empty() {
            bail!("action map must declare at least one entry under 'actions'");
        }
        for (action, tpl) in &self.actions {
            if action.trim().is_empty() {
                bail!("action map contains an empty action name");
            }
            for (idx, step_val) in tpl.steps.iter().enumerate() {
                if !step_val.is_mapping() {
                    bail!(
                        "action map actions.{action}.steps[{idx}] must be a YAML mapping representing a step"
                    );
                }
            }
        }
        if let Some(formal) = &self.formal
            && let Some(defaults) = &formal.observe_defaults
        {
            for probe in &defaults.probes {
                if !formal.probes.contains_key(probe) {
                    bail!(
                        "action map formal.observe_defaults.probes references unknown probe '{probe}'"
                    );
                }
            }
        }
        Ok(())
    }
}

/// Optional base `formal:` configuration in `action_map.yaml`.
///
/// Mirrors [`FormalSpec`] while allowing `spec` to be omitted when supplied via
/// `--spec` on the CLI.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FormalTemplate {
    #[serde(default)]
    pub spec: Option<String>,
    #[serde(default)]
    pub cfg: Option<String>,
    #[serde(default)]
    pub specification: Option<String>,
    #[serde(default)]
    pub init: Option<String>,
    #[serde(default)]
    pub next: Option<String>,
    #[serde(default)]
    pub constants: BTreeMap<String, Value>,
    #[serde(default)]
    pub invariants: Vec<String>,
    #[serde(default)]
    pub hidden: Option<u32>,
    #[serde(default)]
    pub stutter: Option<bool>,
    #[serde(default)]
    pub limit: Option<usize>,
    #[serde(default)]
    pub constraints: Option<bool>,
    #[serde(default)]
    pub mode: FormalMode,
    #[serde(default)]
    pub probes: BTreeMap<String, FormalProbe>,
    #[serde(default)]
    pub observe_defaults: Option<ObserveDefaults>,
    #[serde(default)]
    pub initial: Option<ObserveSpec>,
}

/// Rules for grouping consecutive HTTP trace steps into `http_concurrent`.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ConcurrencyConfig {
    /// Enables concurrent grouping without requiring `--concurrent` on the CLI.
    #[serde(default)]
    pub enabled: bool,
    /// TLA+ actions eligible to merge into `http_concurrent` when occurring
    /// consecutively in a trace. When empty and concurrency is enabled, any
    /// consecutive run of the same HTTP-mapped action is eligible.
    #[serde(default)]
    pub same_action_groups: Vec<String>,
}

/// Step template list for one TLA+ action.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ActionTemplate {
    pub steps: Vec<serde_yaml::Value>,
}

/// Runtime options passed to [`synthesize`].
#[derive(Debug, Clone)]
pub struct SynthesizeOptions<'a> {
    pub spec: Option<&'a Path>,
    pub cfg: Option<&'a Path>,
    pub map: &'a Path,
    pub out: Option<&'a Path>,
    pub mode: SynthesizeMode,
    pub target_action: Option<&'a str>,
    pub suite: Option<&'a Path>,
    pub max_states: usize,
    pub max_depth: usize,
    pub concurrent: bool,
    pub formal_defaults: &'a FormalDefaults,
    pub search_roots: &'a [PathBuf],
}

/// Outcome status reported in [`SynthesizeReport`].
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum SynthesizeStatus {
    Synthesized,
    NoCounterexample,
    Unreachable,
    UnreachableWithinBudget,
    NoUncoveredActions,
}

/// Metadata about one synthesized reproduction spec.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SynthesizedSpecSummary {
    pub id: String,
    pub title: String,
    pub target: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub out_file: Option<PathBuf>,
    pub steps: usize,
    pub trace_len: usize,
    pub concurrent_groups: usize,
    pub actions: Vec<String>,
    /// Populated when `--out` is omitted so callers still receive the validated YAML.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub yaml: Option<String>,
}

/// Non-fatal skipped entry (e.g. an unreachable uncovered action in `suite-uncovered`).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SkippedSynthesis {
    pub action: String,
    pub reason: String,
}

/// Structured JSON report emitted by `anabasis synthesize`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SynthesizeReport {
    pub status: SynthesizeStatus,
    pub mode: SynthesizeMode,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub spec_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cfg_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub violation: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub invariant: Option<String>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub budget_exceeded: bool,
    pub states_explored: usize,
    pub message: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub specs: Vec<SynthesizedSpecSummary>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub skipped: Vec<SkippedSynthesis>,
}

fn is_false(b: &bool) -> bool {
    !*b
}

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

#[derive(Debug, Clone)]
enum TraceKind {
    Counterexample {
        violation: String,
        invariant: Option<String>,
    },
    ActionWitness {
        target_action: String,
    },
}

#[derive(Debug, Clone)]
struct ExtractedTrace {
    kind: TraceKind,
    root_name: String,
    spec_path: Option<PathBuf>,
    cfg_path: Option<PathBuf>,
    initial_state: BTreeMap<String, Value>,
    transitions: Vec<TraceTransition>,
    states_explored: usize,
}

#[derive(Debug, Clone)]
struct CompiledSpec {
    spec: ReproductionSpec,
    yaml: String,
    trace_len: usize,
    concurrent_groups: usize,
    actions: Vec<String>,
}

// -----------------------------------------------------------------------------
// Lenient `suite.json` deserialization for `suite-uncovered` mode
// -----------------------------------------------------------------------------

#[derive(Debug, Clone, Deserialize)]
struct SuiteJsonInput {
    #[serde(default)]
    formal_coverage: Vec<SuiteCoverageEntry>,
}

#[derive(Debug, Clone, Deserialize)]
struct SuiteCoverageEntry {
    #[serde(default)]
    spec: Option<String>,
    #[serde(default)]
    spec_path: Option<String>,
    #[serde(default)]
    cfg_path: Option<String>,
    #[serde(default)]
    uncovered_actions: Vec<SuiteUncoveredEntry>,
}

#[derive(Debug, Clone, Deserialize)]
struct SuiteUncoveredEntry {
    action: String,
    #[serde(default)]
    witness: Option<Vec<WitnessStep>>,
}

// -----------------------------------------------------------------------------
// Public entrypoint
// -----------------------------------------------------------------------------

/// Executes `anabasis synthesize` according to `opts`.
pub fn synthesize(opts: &SynthesizeOptions<'_>) -> Result<SynthesizeReport> {
    if opts.max_states == 0 {
        bail!("--max-states must be at least 1");
    }
    if opts.max_depth == 0 {
        bail!("--max-depth must be at least 1");
    }

    let action_map = ActionMap::load(opts.map)?;
    let concurrency_enabled = action_map.concurrency.enabled || opts.concurrent;

    match opts.mode {
        SynthesizeMode::Counterexample => {
            synthesize_counterexample(opts, &action_map, concurrency_enabled)
        }
        SynthesizeMode::Action => synthesize_action(opts, &action_map, concurrency_enabled),
        SynthesizeMode::SuiteUncovered => {
            synthesize_suite_uncovered(opts, &action_map, concurrency_enabled)
        }
    }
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

fn synthesize_counterexample(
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

/// Read-only `Host` wrapper that enforces `--max-states` and `--max-depth`
/// during `everystate::checker::Checker::run`.
struct BudgetedHost {
    inner: HostRef,
    ev: &'static Evaluator,
    max_states: usize,
    max_depth: usize,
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
        over_states || over_depth || self.inner.cancelled()
    }

    fn has_cancel(&self) -> bool {
        true
    }
}

fn run_counterexample_check(
    formal_spec: &FormalSpec,
    defaults: &FormalDefaults,
    search_roots: &[PathBuf],
    max_states: usize,
    max_depth: usize,
) -> Result<CounterexampleOutcome> {
    let formal_spec = formal_spec.clone();
    let defaults = defaults.clone();
    let search_roots = search_roots.to_vec();

    run_in_everystate_thread(move || {
        let loaded = formal::load_model(&formal_spec, &defaults, &search_roots)
            .map_err(|e| anyhow!("{e}"))?;
        let model = &loaded.model;

        let prev_host = model.ev.host.borrow().clone();
        let budgeted: HostRef = Rc::new(BudgetedHost {
            inner: prev_host,
            ev: model.ev,
            max_states,
            max_depth,
        });
        *model.ev.host.borrow_mut() = budgeted;

        let mut ck = Checker::new(
            model,
            CheckOptions {
                check_deadlock: false,
                record_graph: false,
                lncheck: LnCheck::Off,
                par: None,
                store: None,
            },
        );
        let res = ck.run(&mut NoEvents);
        let states_explored = usize::try_from(res.distinct).unwrap_or(usize::MAX);

        match res.status {
            "ok" => Ok(CounterexampleOutcome::NoViolation {
                spec_path: display_path(&loaded.spec_path),
                cfg_path: loaded.cfg_path.as_deref().map(display_path),
                states_explored,
                budget_exceeded: false,
            }),
            "cancelled" => Ok(CounterexampleOutcome::NoViolation {
                spec_path: display_path(&loaded.spec_path),
                cfg_path: loaded.cfg_path.as_deref().map(display_path),
                states_explored,
                budget_exceeded: true,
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

enum ActionSearchOutcome {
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

fn synthesize_action(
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

    let probe_formal = build_probe_formal_spec(spec_arg, opts.cfg, action_map)?;
    let search_roots = build_search_roots(opts, spec_arg);

    let outcome = search_action_witness(
        &probe_formal,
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

fn search_action_witness(
    formal_spec: &FormalSpec,
    defaults: &FormalDefaults,
    search_roots: &[PathBuf],
    target_action: &str,
    max_states: usize,
    max_depth: usize,
) -> Result<ActionSearchOutcome> {
    let formal_spec = formal_spec.clone();
    let defaults = defaults.clone();
    let search_roots = search_roots.to_vec();
    let target_action = target_action.to_string();

    run_in_everystate_thread(move || {
        let loaded = formal::load_model(&formal_spec, &defaults, &search_roots)
            .map_err(|e| anyhow!("{e}"))?;
        let model = &loaded.model;

        let declared: Vec<String> = model
            .actions
            .iter()
            .map(|a| a.name.clone())
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();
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
                if act.name == target_action {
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
// Mode 3: `suite-uncovered` synthesis from `suite.json`
// -----------------------------------------------------------------------------

fn synthesize_suite_uncovered(
    opts: &SynthesizeOptions<'_>,
    action_map: &ActionMap,
    concurrency_enabled: bool,
) -> Result<SynthesizeReport> {
    let suite_path = opts
        .suite
        .ok_or_else(|| anyhow!("--suite <SUITE.json> is required in suite-uncovered mode"))?;

    if let Some(out) = opts.out
        && out.exists()
        && !out.is_dir()
    {
        bail!(
            "--out '{}' must be a directory in suite-uncovered mode",
            out.display()
        );
    }

    let raw_suite = std::fs::read_to_string(suite_path)
        .with_context(|| format!("failed to read suite report {}", suite_path.display()))?;
    let suite_data: SuiteJsonInput = serde_json::from_str(&raw_suite)
        .with_context(|| format!("failed to parse suite JSON in {}", suite_path.display()))?;

    let matching_entries: Vec<&SuiteCoverageEntry> = suite_data
        .formal_coverage
        .iter()
        .filter(|entry| entry_matches_spec_filter(entry, opts.spec))
        .collect();

    if matching_entries.is_empty() {
        return Ok(SynthesizeReport {
            status: SynthesizeStatus::NoUncoveredActions,
            mode: SynthesizeMode::SuiteUncovered,
            spec_path: opts.spec.map(display_path),
            cfg_path: opts.cfg.map(display_path),
            violation: None,
            invariant: None,
            budget_exceeded: false,
            states_explored: 0,
            message: "No matching formal_coverage entries found in suite.json.".to_string(),
            specs: Vec::new(),
            skipped: Vec::new(),
        });
    }

    let mut emitted_ids: BTreeSet<String> = BTreeSet::new();
    let mut specs: Vec<SynthesizedSpecSummary> = Vec::new();
    let mut skipped: Vec<SkippedSynthesis> = Vec::new();
    let mut total_states_explored = 0usize;
    let mut any_budget_exceeded = false;
    let mut report_spec_path: Option<String> = opts.spec.map(display_path);
    let mut report_cfg_path: Option<String> = opts.cfg.map(display_path);

    if let Some(out_dir) = opts.out {
        std::fs::create_dir_all(out_dir)
            .with_context(|| format!("failed to create output directory {}", out_dir.display()))?;
    }

    for entry in matching_entries {
        let resolved_entry_spec =
            resolve_entry_spec_path(entry, opts.spec, action_map, suite_path, opts.search_roots);
        let resolved_entry_cfg = opts
            .cfg
            .map(Path::to_path_buf)
            .or_else(|| entry.cfg_path.as_deref().map(PathBuf::from));

        if report_spec_path.is_none() {
            report_spec_path = resolved_entry_spec.as_deref().map(display_path);
        }
        if report_cfg_path.is_none() {
            report_cfg_path = resolved_entry_cfg.as_deref().map(display_path);
        }

        let root_name = resolved_entry_spec
            .as_deref()
            .and_then(|p| p.file_stem())
            .and_then(|s| s.to_str())
            .or_else(|| {
                entry
                    .spec
                    .as_deref()
                    .and_then(|s| Path::new(s).file_stem())
                    .and_then(|s| s.to_str())
            })
            .unwrap_or("Model")
            .to_string();

        for uncovered in &entry.uncovered_actions {
            let trace_opt = if let Some(witness_steps) = &uncovered.witness
                && witness_steps.len() >= 2
            {
                Some(trace_from_witness_steps(
                    &uncovered.action,
                    &root_name,
                    resolved_entry_spec.clone(),
                    resolved_entry_cfg.clone(),
                    witness_steps,
                )?)
            } else if let Some(spec_path) = &resolved_entry_spec {
                let probe_formal =
                    build_probe_formal_spec(spec_path, resolved_entry_cfg.as_deref(), action_map)?;
                let search_roots = build_search_roots(opts, spec_path);
                match search_action_witness(
                    &probe_formal,
                    opts.formal_defaults,
                    &search_roots,
                    &uncovered.action,
                    opts.max_states,
                    opts.max_depth,
                )? {
                    ActionSearchOutcome::Found { trace } => {
                        total_states_explored =
                            total_states_explored.saturating_add(trace.states_explored);
                        Some(trace)
                    }
                    ActionSearchOutcome::Unreachable {
                        states_explored,
                        hit_budget,
                        ..
                    } => {
                        total_states_explored =
                            total_states_explored.saturating_add(states_explored);
                        if hit_budget {
                            any_budget_exceeded = true;
                        }
                        skipped.push(SkippedSynthesis {
                            action: uncovered.action.clone(),
                            reason: if hit_budget {
                                "unreachable within search budget".to_string()
                            } else {
                                "unreachable from Init".to_string()
                            },
                        });
                        None
                    }
                }
            } else {
                skipped.push(SkippedSynthesis {
                    action: uncovered.action.clone(),
                    reason: "no pre-computed witness in suite.json and no --spec path available for fallback search".to_string(),
                });
                None
            };

            let Some(trace) = trace_opt else {
                continue;
            };

            if let Some(unmapped) = trace
                .transitions
                .iter()
                .find(|tr| !action_map.actions.contains_key(&tr.action))
            {
                skipped.push(SkippedSynthesis {
                    action: uncovered.action.clone(),
                    reason: format!("unmapped action '{}' in witness", unmapped.action),
                });
                continue;
            }

            let compiled = compile_trace_to_spec(
                &trace,
                action_map,
                concurrency_enabled,
                opts.out,
                opts.search_roots,
                Some(&mut emitted_ids),
            )?;

            let out_file = if let Some(out_dir) = opts.out {
                let target_file = out_dir.join(format!("{}.yaml", compiled.spec.id));
                write_yaml_file(&target_file, &compiled.yaml)?;
                Some(target_file)
            } else {
                None
            };

            specs.push(SynthesizedSpecSummary {
                id: compiled.spec.id.clone(),
                title: compiled.spec.title.clone(),
                target: uncovered.action.clone(),
                yaml: out_file.is_none().then_some(compiled.yaml),
                out_file,
                steps: compiled.spec.steps.len(),
                trace_len: compiled.trace_len,
                concurrent_groups: compiled.concurrent_groups,
                actions: compiled.actions,
            });
        }
    }

    let status = if specs.is_empty() {
        SynthesizeStatus::NoUncoveredActions
    } else {
        SynthesizeStatus::Synthesized
    };
    let message = if specs.is_empty() {
        format!(
            "No uncovered-action specs synthesized ({} skipped).",
            skipped.len()
        )
    } else {
        format!(
            "Synthesized {} uncovered-action reproduction spec(s) ({} skipped).",
            specs.len(),
            skipped.len()
        )
    };

    Ok(SynthesizeReport {
        status,
        mode: SynthesizeMode::SuiteUncovered,
        spec_path: report_spec_path,
        cfg_path: report_cfg_path,
        violation: None,
        invariant: None,
        budget_exceeded: any_budget_exceeded,
        states_explored: total_states_explored,
        message,
        specs,
        skipped,
    })
}

fn entry_matches_spec_filter(entry: &SuiteCoverageEntry, spec_filter: Option<&Path>) -> bool {
    let Some(filter) = spec_filter else {
        return true;
    };
    let filter_name = filter.file_name().and_then(|s| s.to_str());
    let filter_disp = display_path(filter);

    for candidate in [entry.spec.as_deref(), entry.spec_path.as_deref()]
        .into_iter()
        .flatten()
    {
        if candidate == filter_disp {
            return true;
        }
        if let Some(fname) = filter_name
            && Path::new(candidate).file_name().and_then(|s| s.to_str()) == Some(fname)
        {
            return true;
        }
    }
    false
}

fn resolve_entry_spec_path(
    entry: &SuiteCoverageEntry,
    cli_spec: Option<&Path>,
    action_map: &ActionMap,
    suite_path: &Path,
    search_roots: &[PathBuf],
) -> Option<PathBuf> {
    if let Some(spec) = cli_spec {
        return Some(spec.to_path_buf());
    }
    let suite_dir = suite_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));

    for raw in [
        entry.spec_path.as_deref(),
        entry.spec.as_deref(),
        action_map.formal.as_ref().and_then(|f| f.spec.as_deref()),
    ]
    .into_iter()
    .flatten()
    {
        let p = Path::new(raw);
        if p.is_file() {
            return Some(p.to_path_buf());
        }
        let rel = suite_dir.join(p);
        if rel.is_file() {
            return Some(rel);
        }
        for root in search_roots {
            let candidate = root.join(p);
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    entry
        .spec_path
        .as_deref()
        .or(entry.spec.as_deref())
        .map(PathBuf::from)
}

fn trace_from_witness_steps(
    target_action: &str,
    root_name: &str,
    spec_path: Option<PathBuf>,
    cfg_path: Option<PathBuf>,
    steps: &[WitnessStep],
) -> Result<ExtractedTrace> {
    if steps.len() < 2 {
        bail!("witness for action '{target_action}' must contain Init and at least one transition");
    }

    let initial_state = steps[0].state.clone();
    let mut transitions = Vec::with_capacity(steps.len() - 1);
    let mut prev_state = initial_state.clone();

    for (idx, step) in steps.iter().skip(1).enumerate() {
        let action = step.action.clone().ok_or_else(|| {
            anyhow!(
                "witness for action '{target_action}': step {} is missing an action name",
                idx + 1
            )
        })?;
        let params = step
            .action_label
            .as_deref()
            .map(parse_action_label_params)
            .unwrap_or_default();
        transitions.push(TraceTransition {
            action,
            action_label: step.action_label.clone(),
            params,
            named_params: BTreeMap::new(),
            prev_state,
            state: step.state.clone(),
        });
        prev_state = step.state.clone();
    }

    Ok(ExtractedTrace {
        kind: TraceKind::ActionWitness {
            target_action: target_action.to_string(),
        },
        root_name: root_name.to_string(),
        spec_path,
        cfg_path,
        initial_state,
        transitions,
        states_explored: 0,
    })
}

// -----------------------------------------------------------------------------
// Trace -> ReproductionSpec YAML compiler
// -----------------------------------------------------------------------------

struct ExpandedTransition {
    step_index: usize,
    action: String,
    steps: Vec<Step>,
}

fn compile_trace_to_spec(
    trace: &ExtractedTrace,
    action_map: &ActionMap,
    concurrency_enabled: bool,
    out_hint: Option<&Path>,
    search_roots: &[PathBuf],
    used_ids: Option<&mut BTreeSet<String>>,
) -> Result<CompiledSpec> {
    let mut expanded: Vec<ExpandedTransition> = Vec::new();
    let mut trace_actions: Vec<String> = Vec::new();

    if trace.transitions.is_empty() {
        if let Some(init_tpl) = action_map.actions.get("Init") {
            let synthetic = TraceTransition {
                action: "Init".to_string(),
                action_label: Some("Init".to_string()),
                params: Vec::new(),
                named_params: BTreeMap::new(),
                prev_state: trace.initial_state.clone(),
                state: trace.initial_state.clone(),
            };
            let steps = expand_transition_steps(1, &synthetic, init_tpl)?;
            trace_actions.push("Init".to_string());
            expanded.push(ExpandedTransition {
                step_index: 1,
                action: "Init".to_string(),
                steps,
            });
        } else {
            bail!(
                "counterexample occurred in Init with 0 transitions and action_map has no 'Init' action template"
            );
        }
    } else {
        for (i, tr) in trace.transitions.iter().enumerate() {
            let step_index = i + 1;
            let tpl = action_map.actions.get(&tr.action).ok_or_else(|| {
                let mapped: Vec<&str> = action_map.actions.keys().map(String::as_str).collect();
                anyhow!(
                    "TLA+ trace step {step_index} executes action '{}', which has no entry in action_map.actions (mapped actions: [{}])",
                    tr.action,
                    mapped.join(", ")
                )
            })?;
            let steps = expand_transition_steps(step_index, tr, tpl)?;
            trace_actions.push(tr.action.clone());
            expanded.push(ExpandedTransition {
                step_index,
                action: tr.action.clone(),
                steps,
            });
        }
    }

    let (steps, concurrent_groups, max_group_len) =
        apply_concurrency_grouping(expanded, &action_map.concurrency, concurrency_enabled);

    if steps.is_empty() {
        bail!("synthesized trace produced 0 steps after mapping actions");
    }

    let base_id = build_spec_id(&action_map.id_prefix, &trace.kind);
    let id = deduplicate_id(base_id, used_ids);
    let title = build_spec_title(&trace.root_name, &trace.kind);
    let source = build_spec_source(action_map, trace);
    let mut formal =
        build_output_formal_spec(action_map, trace, out_hint, search_roots, max_group_len)?;

    // Allow `formal.initial` to reference `{{state.<var>}}` from the TLA+ Init state.
    if let Some(init_obs) = &formal.initial {
        formal.initial = Some(interpolate_initial_observe(init_obs, &trace.initial_state)?);
    }

    let mut spec = ReproductionSpec {
        id,
        title,
        source,
        tags: Vec::new(),
        requires: action_map.requires.clone(),
        formal: Some(formal),
        steps,
    };
    compact_spec_observations(&mut spec);

    let yaml = render_and_validate_spec(&spec)?;
    let validated = ReproductionSpec::parse_str(&yaml)
        .context("internal error: synthesized YAML failed spec::parse_str validation")?;

    Ok(CompiledSpec {
        spec: validated,
        yaml,
        trace_len: trace.transitions.len(),
        concurrent_groups,
        actions: trace_actions,
    })
}

pub(crate) fn expand_transition_steps(
    step_index: usize,
    tr: &TraceTransition,
    tpl: &ActionTemplate,
) -> Result<Vec<Step>> {
    let mut steps = Vec::with_capacity(tpl.steps.len());
    for (sub_idx, raw_step) in tpl.steps.iter().enumerate() {
        let mut rendered = render_yaml_value(raw_step, step_index, tr, None)
            .with_context(|| {
                format!(
                    "failed to render step template for action '{}' (trace step {step_index}, template index {sub_idx})",
                    tr.action
                )
            })?;

        if let serde_yaml::Value::Mapping(map) = &mut rendered {
            let name_key = serde_yaml::Value::String("name".to_string());
            let missing_name = map
                .get(&name_key)
                .and_then(serde_yaml::Value::as_str)
                .is_none_or(|s| s.trim().is_empty());
            if missing_name {
                let auto_name = if tpl.steps.len() == 1 {
                    format!("step-{step_index}-{}", slugify(&tr.action))
                } else {
                    format!("step-{step_index}-{}-{}", sub_idx + 1, slugify(&tr.action))
                };
                map.insert(name_key, serde_yaml::Value::String(auto_name));
            }
        }

        let step: Step = serde_yaml::from_value(rendered).with_context(|| {
            format!(
                "rendered step for action '{}' (trace step {step_index}, template index {sub_idx}) is not a valid Anabasis step",
                tr.action
            )
        })?;
        steps.push(step);
    }
    Ok(steps)
}

fn apply_concurrency_grouping(
    expanded: Vec<ExpandedTransition>,
    cfg: &ConcurrencyConfig,
    enabled: bool,
) -> (Vec<Step>, usize, usize) {
    if !enabled {
        let steps = expanded.into_iter().flat_map(|e| e.steps).collect();
        return (steps, 0, 1);
    }

    let mut out_steps: Vec<Step> = Vec::new();
    let mut concurrent_groups = 0usize;
    let mut max_group_len = 1usize;

    let mut idx = 0usize;
    while idx < expanded.len() {
        if is_concurrent_groupable(&expanded[idx], cfg) {
            let group_action = &expanded[idx].action;
            let mut end = idx + 1;
            while end < expanded.len()
                && expanded[end].action == *group_action
                && is_concurrent_groupable(&expanded[end], cfg)
            {
                end += 1;
            }

            let run_len = end - idx;
            if run_len >= 2 {
                let mut pos = idx;
                while pos < end {
                    let remaining = end - pos;
                    if remaining >= 2 {
                        let chunk_len = remaining.min(MAX_CONCURRENT_REQUESTS);
                        let chunk = &expanded[pos..pos + chunk_len];
                        let merged = merge_http_steps_into_concurrent(group_action, chunk);
                        out_steps.push(Step::HttpConcurrent(merged));
                        concurrent_groups += 1;
                        max_group_len = max_group_len.max(chunk_len);
                        pos += chunk_len;
                    } else {
                        out_steps.extend(expanded[pos].steps.iter().cloned());
                        pos += 1;
                    }
                }
                idx = end;
                continue;
            }
        }

        out_steps.extend(expanded[idx].steps.iter().cloned());
        idx += 1;
    }

    (out_steps, concurrent_groups, max_group_len)
}

fn is_concurrent_groupable(item: &ExpandedTransition, cfg: &ConcurrencyConfig) -> bool {
    let action_allowed = cfg.same_action_groups.is_empty()
        || cfg.same_action_groups.iter().any(|a| a == &item.action);
    if !action_allowed || item.steps.len() != 1 {
        return false;
    }
    matches!(
        &item.steps[0],
        Step::Http(h)
            if h.save.is_empty() && h.expect.headers.is_empty() && h.expect.raw.is_none()
    )
}

fn merge_http_steps_into_concurrent(
    action: &str,
    chunk: &[ExpandedTransition],
) -> HttpConcurrentStep {
    let http_steps: Vec<&HttpStep> = chunk
        .iter()
        .map(|item| match &item.steps[0] {
            Step::Http(h) => h,
            _ => unreachable!("is_concurrent_groupable guarantees a single HttpStep"),
        })
        .collect();

    let first_idx = chunk.first().map(|c| c.step_index).unwrap_or(1);
    let last_idx = chunk.last().map(|c| c.step_index).unwrap_or(first_idx);
    let name = format!("concurrent-{}-{first_idx}-to-{last_idx}", slugify(action));

    let role = if http_steps.iter().any(|h| h.role == Role::Proof) {
        Role::Proof
    } else {
        Role::Setup
    };

    let requests = http_steps.iter().map(|h| h.as_request()).collect();

    let mut all_statuses: BTreeSet<u16> = BTreeSet::new();
    let mut all_single = true;
    let mut counts: BTreeMap<u16, usize> = BTreeMap::new();
    for h in &http_steps {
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

    let body = match http_steps.first() {
        Some(first)
            if !first.expect.body.is_empty()
                && http_steps
                    .iter()
                    .all(|h| h.expect.body == first.expect.body) =>
        {
            first.expect.body.clone()
        }
        _ => Vec::new(),
    };

    let observe = merge_observations(http_steps.iter().filter_map(|h| h.observe.as_ref()));

    HttpConcurrentStep {
        name,
        role,
        requests,
        expect: HttpConcurrentExpect {
            status,
            counts,
            body,
            responses: Vec::new(),
        },
        observe,
    }
}

pub(crate) fn merge_observations<'a>(
    obs_iter: impl Iterator<Item = &'a ObserveSpec>,
) -> Option<ObserveSpec> {
    let list: Vec<&ObserveSpec> = obs_iter.collect();
    if list.is_empty() {
        return None;
    }

    let mut probes: Vec<String> = Vec::new();
    let mut state: BTreeMap<String, Value> = BTreeMap::new();

    for obs in &list {
        for p in &obs.probes {
            if !probes.iter().any(|existing| existing == p) {
                probes.push(p.clone());
            }
        }
        for (k, v) in &obs.state {
            match state.get_mut(k) {
                Some(existing) => deep_merge_state_value(existing, v),
                None => {
                    state.insert(k.clone(), v.clone());
                }
            }
        }
    }

    let first_action = list[0].action.as_ref();
    let action = if list.iter().all(|o| o.action.as_ref() == first_action) {
        first_action.cloned()
    } else {
        None
    };

    let first_params = list[0].params.as_ref();
    let params = if action.is_some() && list.iter().all(|o| o.params.as_ref() == first_params) {
        first_params.cloned()
    } else {
        None
    };

    Some(ObserveSpec {
        action,
        params,
        probes,
        state,
    })
}

/// Strips redundant `probes` and `state` entries from `formal.initial` and every
/// step's `observe:` whenever `formal.observe_defaults` is declared, keeping
/// synthesized and explored YAML specs DRY without changing resolved semantics.
pub(crate) fn compact_spec_observations(spec: &mut ReproductionSpec) {
    let Some(defaults) = spec
        .formal
        .as_ref()
        .and_then(|f| f.observe_defaults.clone())
    else {
        return;
    };

    if let Some(formal) = &mut spec.formal
        && let Some(init_obs) = &mut formal.initial
    {
        *init_obs = init_obs.compact_against_defaults(&defaults);
    }

    for step in &mut spec.steps {
        compact_step_observations(step, &defaults);
    }
}

fn compact_step_observations(step: &mut Step, defaults: &ObserveDefaults) {
    if let Some(obs) = step.observe_mut() {
        *obs = obs.compact_against_defaults(defaults);
    }
    if let Step::WaitUntil(w) = step {
        compact_step_observations(&mut w.step, defaults);
    }
}

// -----------------------------------------------------------------------------
// Placeholder interpolation over `serde_yaml::Value`
// -----------------------------------------------------------------------------

/// Step field names whose Rust schema type is strictly `String` (never `serde_json::Value`),
/// so single-placeholder interpolation coerces numbers/booleans to string instead of YAML scalars.
const STRING_ONLY_KEYS: &[&str] = &[
    "name",
    "service",
    "provider",
    "path",
    "persona",
    "body_text",
    "query",
    "statement",
    "key",
    "keys",
    "queue",
    "delete_pattern",
    "contains",
    "not_contains",
    "needle",
    "field",
    "filename",
    "content_type",
    "content",
    "content_base64",
    "file",
    "from",
    "action",
    "username",
    "password",
    "secret",
    "message",
    "starts_with",
    "integrity",
    "regex",
    "save",
    "type",
    "method",
    "role",
];

fn render_yaml_value(
    val: &serde_yaml::Value,
    step_index: usize,
    tr: &TraceTransition,
    parent_key: Option<&str>,
) -> Result<serde_yaml::Value> {
    match val {
        serde_yaml::Value::String(s) => {
            let prefer_typed = parent_key.is_none_or(|k| !STRING_ONLY_KEYS.contains(&k));
            render_yaml_string(s, step_index, tr, prefer_typed)
        }
        serde_yaml::Value::Sequence(items) => {
            let mut out = Vec::with_capacity(items.len());
            for item in items {
                out.push(render_yaml_value(item, step_index, tr, parent_key)?);
            }
            Ok(serde_yaml::Value::Sequence(out))
        }
        serde_yaml::Value::Mapping(map) => {
            let mut out = serde_yaml::Mapping::with_capacity(map.len());
            for (k, v) in map {
                let new_key = match k {
                    serde_yaml::Value::String(ks) => render_yaml_string(ks, step_index, tr, false)?,
                    other => other.clone(),
                };
                let key_str = new_key.as_str();
                // Inside `headers:` every entry value is a String.
                let child_parent = if parent_key == Some("headers") {
                    Some("name")
                } else {
                    key_str
                };
                let new_val = render_yaml_value(v, step_index, tr, child_parent)?;
                out.insert(new_key, new_val);
            }
            Ok(serde_yaml::Value::Mapping(out))
        }
        other => Ok(other.clone()),
    }
}

fn render_yaml_string(
    input: &str,
    step_index: usize,
    tr: &TraceTransition,
    prefer_typed: bool,
) -> Result<serde_yaml::Value> {
    let mut current = input.to_string();

    for _ in 0..MAX_PLACEHOLDER_PASSES {
        if prefer_typed
            && let Some(inner) = single_outer_placeholder(&current)
            && !inner.contains("{{")
        {
            if let Some(resolved) = resolve_synth_expr(inner, step_index, tr)? {
                return json_to_yaml(&resolved);
            }
            // Unknown placeholder (runtime `{{var}}`): preserve verbatim.
            return Ok(serde_yaml::Value::String(current));
        }

        let (next, changed) = replace_innermost_placeholders(&current, step_index, tr)?;
        if !changed {
            return Ok(serde_yaml::Value::String(next));
        }
        current = next;
    }

    Ok(serde_yaml::Value::String(current))
}

fn single_outer_placeholder(s: &str) -> Option<&str> {
    let inner = s.strip_prefix("{{")?.strip_suffix("}}")?;
    // Ensure there is no closing `}}` before the end (i.e. not `"{{a}}-{{b}}"`).
    let mut depth = 0usize;
    let bytes = inner.as_bytes();
    let mut i = 0;
    while i + 1 < bytes.len() {
        if bytes[i] == b'{' && bytes[i + 1] == b'{' {
            depth += 1;
            i += 2;
        } else if bytes[i] == b'}' && bytes[i + 1] == b'}' {
            if depth == 0 {
                return None;
            }
            depth -= 1;
            i += 2;
        } else {
            i += 1;
        }
    }
    if depth == 0 { Some(inner.trim()) } else { None }
}

fn replace_innermost_placeholders(
    input: &str,
    step_index: usize,
    tr: &TraceTransition,
) -> Result<(String, bool)> {
    let mut out = String::with_capacity(input.len());
    let mut changed = false;
    let mut rest = input;

    while let Some(open_pos) = rest.find("{{") {
        let after_open = &rest[open_pos + 2..];
        let Some(close_rel) = after_open.find("}}") else {
            // Unclosed `{{` — preserve verbatim so downstream validators report it if invalid.
            out.push_str(rest);
            return Ok((out, changed));
        };

        // If another `{{` appears before `}}`, advance to that inner placeholder first.
        if let Some(nested_open) = after_open[..close_rel].rfind("{{") {
            let advance = open_pos + 2 + nested_open;
            out.push_str(&rest[..advance]);
            rest = &rest[advance..];
            continue;
        }

        out.push_str(&rest[..open_pos]);
        let expr = after_open[..close_rel].trim();
        match resolve_synth_expr(expr, step_index, tr)? {
            Some(val) => {
                out.push_str(&json_scalar_to_string(&val));
                changed = true;
            }
            None => {
                // Unknown runtime variable placeholder `{{var}}` — leave untouched.
                out.push_str(&rest[open_pos..open_pos + 2 + close_rel + 2]);
            }
        }
        rest = &after_open[close_rel + 2..];
    }

    out.push_str(rest);
    Ok((out, changed))
}

/// Resolves a synthesis placeholder expression.
///
/// Returns `Ok(Some(val))` for known synthesis namespaces (`action`, `action_label`,
/// `step_index`, `param.*`, `state.*`, `prev_state.*`), `Err(...)` when a reserved
/// synthesis reference is missing/out-of-bounds, and `Ok(None)` for runtime
/// `{{var}}` placeholders so they pass through to `anabasis run`.
fn resolve_synth_expr(
    expr: &str,
    step_index: usize,
    tr: &TraceTransition,
) -> Result<Option<Value>> {
    match expr {
        "action" => return Ok(Some(Value::String(tr.action.clone()))),
        "action_label" => {
            return Ok(Some(Value::String(
                tr.action_label.clone().unwrap_or_else(|| tr.action.clone()),
            )));
        }
        "step_index" => {
            return Ok(Some(Value::Number(Number::from(step_index as u64))));
        }
        _ => {}
    }

    if let Some(key) = expr.strip_prefix("param.") {
        if key.is_empty() {
            bail!("empty placeholder 'param.' in action '{}'", tr.action);
        }
        if let Ok(idx) = key.parse::<usize>() {
            let val = tr.params.get(idx).ok_or_else(|| {
                anyhow!(
                    "placeholder '{{{{param.{idx}}}}}' out of range for action '{}' (has {} parameter(s))",
                    tr.action,
                    tr.params.len()
                )
            })?;
            return Ok(Some(val.clone()));
        }
        let val = tr.named_params.get(key).ok_or_else(|| {
            anyhow!(
                "placeholder '{{{{param.{key}}}}}' not found for action '{}' (known params: [{}])",
                tr.action,
                tr.named_params
                    .keys()
                    .cloned()
                    .collect::<Vec<_>>()
                    .join(", ")
            )
        })?;
        return Ok(Some(val.clone()));
    }

    if let Some(path) = expr.strip_prefix("state.") {
        if path.is_empty() {
            bail!("empty placeholder 'state.' in action '{}'", tr.action);
        }
        let root = Value::Object(
            tr.state
                .iter()
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect(),
        );
        let val = json_match::lookup(&root, path).ok_or_else(|| {
            anyhow!(
                "placeholder '{{{{state.{path}}}}}' not found in TLA+ state after action '{}' (available variables: [{}])",
                tr.action,
                tr.state.keys().cloned().collect::<Vec<_>>().join(", ")
            )
        })?;
        return Ok(Some(val.clone()));
    }

    if let Some(path) = expr.strip_prefix("prev_state.") {
        if path.is_empty() {
            bail!("empty placeholder 'prev_state.' in action '{}'", tr.action);
        }
        let root = Value::Object(
            tr.prev_state
                .iter()
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect(),
        );
        let val = json_match::lookup(&root, path).ok_or_else(|| {
            anyhow!(
                "placeholder '{{{{prev_state.{path}}}}}' not found in TLA+ state before action '{}'",
                tr.action
            )
        })?;
        return Ok(Some(val.clone()));
    }

    Ok(None)
}

pub(crate) fn interpolate_initial_observe(
    obs: &ObserveSpec,
    initial_state: &BTreeMap<String, Value>,
) -> Result<ObserveSpec> {
    let synthetic = TraceTransition {
        action: "Init".to_string(),
        action_label: Some("Init".to_string()),
        params: Vec::new(),
        named_params: BTreeMap::new(),
        prev_state: initial_state.clone(),
        state: initial_state.clone(),
    };
    let as_yaml = serde_yaml::to_value(obs).context("failed to serialize formal.initial")?;
    let rendered = render_yaml_value(&as_yaml, 0, &synthetic, None)?;
    serde_yaml::from_value(rendered).context("failed to deserialize rendered formal.initial")
}

fn json_scalar_to_string(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Number(n) => n.to_string(),
        Value::Bool(b) => b.to_string(),
        Value::Null => "null".to_string(),
        other => serde_json::to_string(other).unwrap_or_default(),
    }
}

fn json_to_yaml(v: &Value) -> Result<serde_yaml::Value> {
    serde_yaml::to_value(v).context("failed to convert JSON value to YAML value")
}

// -----------------------------------------------------------------------------
// Clean YAML rendering + guaranteed validation
// -----------------------------------------------------------------------------

/// Serializes `spec` to clean, idiomatic YAML (pruning `null` optional fields
/// and empty default structural collections while preserving user payloads)
/// and validates the result with [`ReproductionSpec::parse_str`].
pub(crate) fn render_and_validate_spec(spec: &ReproductionSpec) -> Result<String> {
    let mut root = serde_yaml::to_value(spec).context("failed to serialize ReproductionSpec")?;
    prune_spec_defaults(&mut root);
    let yaml = serde_yaml::to_string(&root).context("failed to render ReproductionSpec YAML")?;
    ReproductionSpec::parse_str(&yaml)
        .context("synthesized YAML failed ReproductionSpec::parse_str validation")?;
    Ok(yaml)
}

fn prune_spec_defaults(root: &mut serde_yaml::Value) {
    let Some(map) = root.as_mapping_mut() else {
        return;
    };

    if map
        .get(yaml_key("tags"))
        .and_then(serde_yaml::Value::as_sequence)
        .is_some_and(Vec::is_empty)
    {
        map.remove(yaml_key("tags"));
    }

    if let Some(req) = map.get_mut(yaml_key("requires")) {
        prune_mapping_nulls_and_empties(
            req,
            &["services", "flags", "env", "providers", "redis", "fixtures"],
            &["forge_origin_ip"],
        );
        if req.as_mapping().is_some_and(serde_yaml::Mapping::is_empty) {
            map.remove(yaml_key("requires"));
        }
    }

    if let Some(formal) = map.get_mut(yaml_key("formal")) {
        prune_mapping_nulls_and_empties(formal, &["constants", "invariants", "probes"], &[]);
        if let Some(fmap) = formal.as_mapping_mut() {
            if fmap
                .get(yaml_key("mode"))
                .and_then(serde_yaml::Value::as_str)
                == Some("strict")
            {
                fmap.remove(yaml_key("mode"));
            }
            if let Some(probes) = fmap
                .get_mut(yaml_key("probes"))
                .and_then(serde_yaml::Value::as_mapping_mut)
            {
                for (_, probe) in probes.iter_mut() {
                    prune_mapping_nulls_and_empties(probe, &["headers"], &[]);
                }
            }
            if let Some(defaults) = fmap.get_mut(yaml_key("observe_defaults")) {
                prune_mapping_nulls_and_empties(defaults, &["probes", "state"], &[]);
            }
            if let Some(init) = fmap.get_mut(yaml_key("initial")) {
                prune_observe(init);
            }
        }
    }

    if let Some(steps) = map
        .get_mut(yaml_key("steps"))
        .and_then(serde_yaml::Value::as_sequence_mut)
    {
        for step in steps {
            prune_step(step);
        }
    }
}

fn prune_step(step: &mut serde_yaml::Value) {
    prune_mapping_nulls_and_empties(step, &["headers", "save", "filter", "expect"], &[]);
    let Some(smap) = step.as_mapping_mut() else {
        return;
    };
    if smap
        .get(yaml_key("role"))
        .and_then(serde_yaml::Value::as_str)
        == Some("proof")
    {
        smap.remove(yaml_key("role"));
    }
    if let Some(expect) = smap.get_mut(yaml_key("expect")) {
        prune_mapping_nulls_and_empties(expect, &["headers", "body", "counts", "responses"], &[]);
        if let Some(resps) = expect
            .as_mapping_mut()
            .and_then(|m| m.get_mut(yaml_key("responses")))
            .and_then(serde_yaml::Value::as_sequence_mut)
        {
            for r in resps {
                prune_mapping_nulls_and_empties(r, &["save"], &[]);
            }
        }
    }
    if let Some(reqs) = smap
        .get_mut(yaml_key("requests"))
        .and_then(serde_yaml::Value::as_sequence_mut)
    {
        for req in reqs {
            prune_mapping_nulls_and_empties(req, &["headers"], &[]);
        }
    }
    if let Some(obs) = smap.get_mut(yaml_key("observe")) {
        prune_observe(obs);
    }
    if let Some(inner) = smap.get_mut(yaml_key("step")) {
        prune_step(inner);
    }
}

fn prune_observe(obs: &mut serde_yaml::Value) {
    prune_mapping_nulls_and_empties(obs, &["probes", "state"], &[]);
}

fn prune_mapping_nulls_and_empties(
    val: &mut serde_yaml::Value,
    empty_keys: &[&str],
    false_bool_keys: &[&str],
) {
    let Some(map) = val.as_mapping_mut() else {
        return;
    };
    let to_remove: Vec<serde_yaml::Value> = map
        .iter()
        .filter_map(|(k, v)| {
            if v.is_null() {
                return Some(k.clone());
            }
            let ks = k.as_str()?;
            if empty_keys.contains(&ks) {
                let is_empty = match v {
                    serde_yaml::Value::Mapping(m) => m.is_empty(),
                    serde_yaml::Value::Sequence(s) => s.is_empty(),
                    _ => false,
                };
                if is_empty {
                    return Some(k.clone());
                }
            }
            if false_bool_keys.contains(&ks) && v.as_bool() == Some(false) {
                return Some(k.clone());
            }
            None
        })
        .collect();
    for k in to_remove {
        map.remove(&k);
    }
}

fn yaml_key(s: &str) -> serde_yaml::Value {
    serde_yaml::Value::String(s.to_string())
}

// -----------------------------------------------------------------------------
// FormalSpec / metadata helpers
// -----------------------------------------------------------------------------

pub(crate) fn build_probe_formal_spec(
    spec_path: &Path,
    cfg_path: Option<&Path>,
    action_map: &ActionMap,
) -> Result<FormalSpec> {
    let tpl = action_map.formal.clone().unwrap_or_default();
    let cfg = cfg_path.map(display_path).or(tpl.cfg);
    Ok(FormalSpec {
        spec: display_path(spec_path),
        cfg,
        specification: tpl.specification,
        init: tpl.init,
        next: tpl.next,
        constants: tpl.constants,
        invariants: tpl.invariants,
        hidden: tpl.hidden,
        stutter: tpl.stutter,
        limit: tpl.limit,
        constraints: tpl.constraints,
        mode: tpl.mode,
        probes: tpl.probes,
        observe_defaults: tpl.observe_defaults,
        initial: tpl.initial,
    })
}

fn build_output_formal_spec(
    action_map: &ActionMap,
    trace: &ExtractedTrace,
    out_hint: Option<&Path>,
    search_roots: &[PathBuf],
    max_group_len: usize,
) -> Result<FormalSpec> {
    let tpl = action_map.formal.clone().unwrap_or_default();

    let spec = match tpl.spec {
        Some(explicit) if !explicit.trim().is_empty() => normalize_formal_ref(&explicit),
        _ => {
            let path = trace.spec_path.as_deref().ok_or_else(|| {
                anyhow!(
                    "cannot populate formal.spec: neither --spec nor action_map.formal.spec was provided"
                )
            })?;
            format_output_formal_path(path, out_hint, search_roots)
        }
    };

    let cfg = match tpl.cfg {
        Some(explicit) if !explicit.trim().is_empty() => Some(normalize_formal_ref(&explicit)),
        _ => trace
            .cfg_path
            .as_deref()
            .map(|p| format_output_formal_path(p, out_hint, search_roots)),
    };

    // Concurrent groups collapse `max_group_len` transitions into 1 observation,
    // which requires at least `max_group_len - 1` hidden steps in `everystate::conform`.
    let needed_hidden = max_group_len.saturating_sub(1) as u32;
    let hidden = match tpl.hidden {
        Some(h) if needed_hidden > h => Some(needed_hidden.min(MAX_FORMAL_HIDDEN)),
        Some(h) => Some(h),
        None if needed_hidden > 4 => Some(needed_hidden.min(MAX_FORMAL_HIDDEN)),
        None => None,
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
        mode: tpl.mode,
        probes: tpl.probes,
        observe_defaults: tpl.observe_defaults,
        initial: tpl.initial,
    })
}

fn normalize_formal_ref(raw: &str) -> String {
    if cfg!(windows) {
        raw.replace('\\', "/")
    } else {
        raw.to_string()
    }
}

/// Formats a `.tla`/`.cfg` path for the generated spec's `formal:` block without
/// `..` segments. Prefers a relative path under a known search root or output
/// directory, falling back to a canonical absolute path so `anabasis run` from
/// any directory always locates the model.
pub(crate) fn format_output_formal_path(
    path: &Path,
    out_hint: Option<&Path>,
    search_roots: &[PathBuf],
) -> String {
    let canonical = canonicalize_clean(path);

    let out_dir = out_hint.map(|p| {
        if p.is_dir() || p.extension().is_none() {
            p.to_path_buf()
        } else {
            p.parent()
                .filter(|d| !d.as_os_str().is_empty())
                .unwrap_or_else(|| Path::new("."))
                .to_path_buf()
        }
    });

    for root in search_roots.iter().chain(out_dir.iter()) {
        let root_canon = canonicalize_clean(root);
        if let Ok(rel) = canonical.strip_prefix(&root_canon)
            && !rel.as_os_str().is_empty()
        {
            return display_path(rel);
        }
    }

    display_path(&canonical)
}

fn canonicalize_clean(path: &Path) -> PathBuf {
    let resolved = std::fs::canonicalize(path).unwrap_or_else(|_| normalize_path(path));
    strip_windows_verbatim_prefix(resolved)
}

fn strip_windows_verbatim_prefix(path: PathBuf) -> PathBuf {
    #[cfg(windows)]
    {
        let s = path.to_string_lossy();
        if let Some(stripped) = s.strip_prefix(r"\\?\") {
            return PathBuf::from(stripped);
        }
    }
    path
}

fn build_search_roots(opts: &SynthesizeOptions<'_>, spec_path: &Path) -> Vec<PathBuf> {
    let mut roots = Vec::new();
    let mut push_unique = |p: PathBuf| {
        if !p.as_os_str().is_empty() && !roots.iter().any(|existing| existing == &p) {
            roots.push(p);
        }
    };
    for root in opts.search_roots {
        push_unique(root.clone());
    }
    if let Some(parent) = spec_path.parent().filter(|p| !p.as_os_str().is_empty()) {
        push_unique(parent.to_path_buf());
    }
    if let Some(map_dir) = opts.map.parent().filter(|p| !p.as_os_str().is_empty()) {
        push_unique(map_dir.to_path_buf());
    }
    if let Ok(cwd) = std::env::current_dir() {
        push_unique(cwd);
    }
    roots
}

fn build_spec_id(prefix: &str, kind: &TraceKind) -> String {
    let clean_prefix = slugify(prefix);
    let suffix = match kind {
        TraceKind::Counterexample {
            violation,
            invariant,
        } => {
            let label = invariant.as_deref().unwrap_or(violation.as_str());
            format!("ce-{}", slugify(label))
        }
        TraceKind::ActionWitness { target_action } => slugify(target_action),
    };
    format!("{clean_prefix}-{suffix}")
}

fn deduplicate_id(base: String, used_ids: Option<&mut BTreeSet<String>>) -> String {
    let Some(used) = used_ids else {
        return base;
    };
    if used.insert(base.clone()) {
        return base;
    }
    let mut n = 2usize;
    loop {
        let candidate = format!("{base}-{n}");
        if used.insert(candidate.clone()) {
            return candidate;
        }
        n += 1;
    }
}

fn build_spec_title(root_name: &str, kind: &TraceKind) -> String {
    match kind {
        TraceKind::Counterexample {
            violation,
            invariant,
        } => match invariant {
            Some(inv) => format!("Synthesized counterexample for {inv} ({root_name})"),
            None => format!("Synthesized {violation} counterexample ({root_name})"),
        },
        TraceKind::ActionWitness { target_action } => {
            format!("Synthesized witness for action {target_action} ({root_name})")
        }
    }
}

fn build_spec_source(action_map: &ActionMap, trace: &ExtractedTrace) -> String {
    if let Some(src) = action_map
        .source
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return src.to_string();
    }
    let model_name = trace
        .spec_path
        .as_deref()
        .and_then(|p| p.file_name())
        .and_then(|s| s.to_str())
        .map(str::to_string)
        .unwrap_or_else(|| format!("{}.tla", trace.root_name));
    match &trace.kind {
        TraceKind::Counterexample {
            violation,
            invariant,
        } => format!(
            "{model_name} / counterexample:{}",
            invariant.as_deref().unwrap_or(violation.as_str())
        ),
        TraceKind::ActionWitness { target_action } => {
            format!("{model_name} / action:{target_action}")
        }
    }
}

fn write_single_output(out: Option<&Path>, compiled: &CompiledSpec) -> Result<Option<PathBuf>> {
    let Some(out_path) = out else {
        return Ok(None);
    };
    let target = if out_path.is_dir() {
        out_path.join(format!("{}.yaml", compiled.spec.id))
    } else {
        out_path.to_path_buf()
    };
    write_yaml_file(&target, &compiled.yaml)?;
    Ok(Some(target))
}

fn write_yaml_file(path: &Path, yaml: &str) -> Result<()> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("failed to create parent directory for {}", path.display()))?;
    }
    std::fs::write(path, yaml)
        .with_context(|| format!("failed to write synthesized spec {}", path.display()))?;
    Ok(())
}

// -----------------------------------------------------------------------------
// Everystate conversion & action_label parameter parsing
// -----------------------------------------------------------------------------

pub(crate) fn transition_from_action(
    act: &Action,
    prev_state: BTreeMap<String, Value>,
    state: BTreeMap<String, Value>,
) -> TraceTransition {
    let mut params = Vec::with_capacity(act.param_vals.len());
    let mut named_params = BTreeMap::new();
    for (param_name, val) in &act.param_vals {
        let json_val = everystate_json_to_serde(&to_json(val));
        params.push(json_val.clone());
        named_params.insert(param_name.clone(), json_val);
    }
    let action_label = if act.params.is_empty() {
        Some(act.name.clone())
    } else {
        Some(format!("{}{}", act.name, act.params))
    };
    TraceTransition {
        action: act.name.clone(),
        action_label,
        params,
        named_params,
        prev_state,
        state,
    }
}

/// Parses instantiated parameter values from an `everystate` action label such
/// as `"OpenAndDebit(t1)"` or `"Transfer(\"a,b\", 10, TRUE)"`.
pub(crate) fn parse_action_label_params(label: &str) -> Vec<Value> {
    let trimmed = label.trim();
    let Some(open) = trimmed.find('(') else {
        return Vec::new();
    };
    if !trimmed.ends_with(')') || open + 1 >= trimmed.len() - 1 {
        return Vec::new();
    }
    let inner = &trimmed[open + 1..trimmed.len() - 1];
    split_top_level_commas(inner)
        .into_iter()
        .map(|part| parse_tla_param_token(part.trim()))
        .collect()
}

fn split_top_level_commas(input: &str) -> Vec<&str> {
    let mut parts = Vec::new();
    let mut start = 0usize;
    let mut paren_depth = 0usize;
    let mut bracket_depth = 0usize;
    let mut brace_depth = 0usize;
    let mut angle_depth = 0usize;
    let mut in_string = false;
    let mut escaped = false;

    let bytes = input.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        let b = bytes[i];
        if in_string {
            if escaped {
                escaped = false;
            } else if b == b'\\' {
                escaped = true;
            } else if b == b'"' {
                in_string = false;
            }
            i += 1;
            continue;
        }
        if b == b'"' {
            in_string = true;
            i += 1;
            continue;
        }
        if b == b'<' && i + 1 < bytes.len() && bytes[i + 1] == b'<' {
            angle_depth += 1;
            i += 2;
            continue;
        }
        if b == b'>' && i + 1 < bytes.len() && bytes[i + 1] == b'>' && angle_depth > 0 {
            angle_depth -= 1;
            i += 2;
            continue;
        }
        match b {
            b'(' => paren_depth += 1,
            b')' => paren_depth = paren_depth.saturating_sub(1),
            b'[' => bracket_depth += 1,
            b']' => bracket_depth = bracket_depth.saturating_sub(1),
            b'{' => brace_depth += 1,
            b'}' => brace_depth = brace_depth.saturating_sub(1),
            b',' if paren_depth == 0
                && bracket_depth == 0
                && brace_depth == 0
                && angle_depth == 0 =>
            {
                parts.push(&input[start..i]);
                start = i + 1;
            }
            _ => {}
        }
        i += 1;
    }

    if start <= input.len() {
        let tail = &input[start..];
        if !tail.trim().is_empty() {
            parts.push(tail);
        }
    }
    parts
}

fn parse_tla_param_token(token: &str) -> Value {
    if token == "TRUE" {
        return Value::Bool(true);
    }
    if token == "FALSE" {
        return Value::Bool(false);
    }
    if let Ok(n) = token.parse::<i64>() {
        return Value::Number(Number::from(n));
    }
    if token.starts_with('"')
        && token.ends_with('"')
        && token.len() >= 2
        && let Ok(unquoted) = serde_json::from_str::<String>(token)
    {
        return Value::String(unquoted);
    }
    Value::String(token.to_string())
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

pub(crate) fn slugify(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut last_dash = true;
    for ch in raw.chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_lowercase());
            last_dash = false;
        } else if !last_dash {
            out.push('-');
            last_dash = true;
        }
    }
    while out.ends_with('-') {
        out.pop();
    }
    if out.is_empty() {
        "spec".to_string()
    } else {
        out
    }
}

fn normalize_path(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                if !out.pop() {
                    out.push(comp.as_os_str());
                }
            }
            other => out.push(other.as_os_str()),
        }
    }
    if out.as_os_str().is_empty() {
        path.to_path_buf()
    } else {
        out
    }
}

pub(crate) fn display_path(path: &Path) -> String {
    let rendered = path.to_string_lossy();
    if cfg!(windows) {
        rendered.replace('\\', "/")
    } else {
        rendered.into_owned()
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

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn repo_root() -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .expect("crates/")
            .parent()
            .expect("repo root")
            .to_path_buf()
    }

    fn wallet_action_map_yaml() -> &'static str {
        r#"
id_prefix: wallet-synth
source: examples/python-wallet/WalletLedger.tla
requires:
  services: [wallet]
formal:
  spec: WalletLedger.tla
  cfg: WalletLedger.cfg
  probes:
    wallet_state:
      type: http
      service: wallet
      method: GET
      path: /state
  initial:
    probes: [wallet_state]
    state:
      available:
        from: probe.wallet_state.available
        as: int
actions:
  OpenAndDebit:
    steps:
      - type: http
        name: "open-{{param.0}}-{{step_index}}"
        service: wallet
        method: POST
        path: /tx/open
        body:
          tx: "{{param.0}}"
        expect:
          status: 200
          body:
            - path: available
              equals: "{{state.available}}"
            - path: "status.{{param.0}}"
              equals: "{{state.status.{{param.0}}}}"
        observe:
          action: "{{action}}"
          params: ["{{param.0}}"]
          probes: [wallet_state]
          state:
            available:
              from: probe.wallet_state.available
              as: int
            status:
              "{{param.0}}":
                from: "probe.wallet_state.status.{{param.0}}"
              "...": 0
  Approve:
    steps:
      - type: http
        name: "approve-{{param.0}}-{{step_index}}"
        service: wallet
        method: POST
        path: /tx/approve
        body:
          tx: "{{param.0}}"
        expect:
          status: 200
          body:
            - path: available
              equals: "{{state.available}}"
        observe:
          action: "{{action}}"
          params: ["{{param.0}}"]
          probes: [wallet_state]
          state:
            available:
              from: probe.wallet_state.available
              as: int
            status:
              "{{param.0}}":
                from: "probe.wallet_state.status.{{param.0}}"
              "...": 0
  FailAndReverse:
    steps:
      - type: http
        name: "fail-{{param.0}}-{{step_index}}"
        service: wallet
        method: POST
        path: /tx/fail
        body:
          tx: "{{param.0}}"
        expect:
          status: 200
  Refund:
    steps:
      - type: http
        name: "refund-{{param.0}}-{{step_index}}"
        service: wallet
        method: POST
        path: /tx/refund
        body:
          tx: "{{param.0}}"
        expect:
          status: 200
          body:
            - path: available
              equals: "{{state.available}}"
            - path: "refunds.{{param.0}}"
              equals: "{{state.refunds.{{param.0}}}}"
        observe:
          action: "{{action}}"
          params: ["{{param.0}}"]
          probes: [wallet_state]
          state:
            available:
              from: probe.wallet_state.available
              as: int
            status:
              "{{param.0}}":
                from: "probe.wallet_state.status.{{param.0}}"
              "...": 0
            refunds:
              "{{param.0}}":
                from: "probe.wallet_state.refunds.{{param.0}}"
                as: int
              "...": 0
"#
    }

    #[test]
    fn action_mode_synthesizes_valid_yaml_for_wallet_refund() {
        let tmp = tempfile::tempdir().unwrap();
        let map_path = tmp.path().join("action_map.yaml");
        let out_path = tmp.path().join("refund.yaml");
        std::fs::write(&map_path, wallet_action_map_yaml()).unwrap();

        let wallet_tla = repo_root().join("examples/python-wallet/WalletLedger.tla");
        let defaults = FormalDefaults::default();
        let report = synthesize(&SynthesizeOptions {
            spec: Some(&wallet_tla),
            cfg: None,
            map: &map_path,
            out: Some(&out_path),
            mode: SynthesizeMode::Action,
            target_action: Some("Refund"),
            suite: None,
            max_states: DEFAULT_SYNTH_MAX_STATES,
            max_depth: DEFAULT_SYNTH_MAX_DEPTH,
            concurrent: false,
            formal_defaults: &defaults,
            search_roots: &[],
        })
        .unwrap();

        assert_eq!(report.status, SynthesizeStatus::Synthesized);
        assert_eq!(report.specs.len(), 1);
        assert_eq!(
            report.specs[0].actions,
            vec!["OpenAndDebit", "Approve", "Refund"]
        );
        assert_eq!(report.specs[0].steps, 3);
        assert!(out_path.is_file());

        let yaml = std::fs::read_to_string(&out_path).unwrap();
        let parsed = ReproductionSpec::parse_str(&yaml).unwrap();
        assert_eq!(parsed.id, "wallet-synth-refund");
        assert_eq!(parsed.steps.len(), 3);
        assert!(parsed.formal.is_some());

        // Verify typed numeric interpolation (`available: 9`, `refunds.<tx>: 1`) on Refund step.
        let Step::Http(refund_step) = &parsed.steps[2] else {
            panic!("expected HttpStep for Refund");
        };
        assert_eq!(refund_step.expect.body[0].equals, Some(json!(9)));
        assert_eq!(refund_step.expect.body[1].equals, Some(json!(1)));
        assert_eq!(
            refund_step
                .observe
                .as_ref()
                .and_then(|o| o.action.as_deref()),
            Some("Refund")
        );
    }

    #[test]
    fn counterexample_mode_finds_overdraft_violation_and_synthesizes_repro() {
        let tmp = tempfile::tempdir().unwrap();
        let tla_path = tmp.path().join("BuggyWallet.tla");
        let cfg_path = tmp.path().join("finding-overdraft.cfg");
        let map_path = tmp.path().join("map.yaml");
        let out_path = tmp.path().join("overdraft-repro.yaml");

        // Buggy spec: Debit does NOT check `available >= 4`, allowing overdraft!
        std::fs::write(
            &tla_path,
            r#"---- MODULE BuggyWallet ----
EXTENDS Integers
CONSTANTS Txs
VARIABLES available, debits
vars == <<available, debits>>
Init ==
    /\ available = 5
    /\ debits = [t \in Txs |-> 0]
Debit(t) ==
    /\ debits[t] = 0
    /\ available' = available - 4
    /\ debits' = [debits EXCEPT ![t] = 1]
Next == \E t \in Txs : Debit(t)
Spec == Init /\ [][Next]_vars
AvailableNeverNegative == available >= 0
====
"#,
        )
        .unwrap();
        std::fs::write(
            &cfg_path,
            "SPECIFICATION Spec\nCONSTANTS\n  Txs = {t1, t2}\nINVARIANT AvailableNeverNegative\n",
        )
        .unwrap();
        std::fs::write(
            &map_path,
            r#"id_prefix: finding
requires:
  services: [wallet]
actions:
  Debit:
    steps:
      - type: http
        name: "debit-{{param.0}}-step-{{step_index}}"
        service: wallet
        method: POST
        path: /tx/debit
        body:
          tx: "{{param.0}}"
        expect:
          status: 200
          body:
            - path: available
              equals: "{{state.available}}"
"#,
        )
        .unwrap();

        let defaults = FormalDefaults::default();
        let report = synthesize(&SynthesizeOptions {
            spec: Some(&tla_path),
            cfg: Some(&cfg_path),
            map: &map_path,
            out: Some(&out_path),
            mode: SynthesizeMode::Counterexample,
            target_action: None,
            suite: None,
            max_states: DEFAULT_SYNTH_MAX_STATES,
            max_depth: DEFAULT_SYNTH_MAX_DEPTH,
            concurrent: false,
            formal_defaults: &defaults,
            search_roots: &[],
        })
        .unwrap();

        assert_eq!(report.status, SynthesizeStatus::Synthesized);
        assert_eq!(report.violation.as_deref(), Some("invariant"));
        assert_eq!(report.invariant.as_deref(), Some("AvailableNeverNegative"));
        assert_eq!(report.specs.len(), 1);
        assert_eq!(report.specs[0].actions, vec!["Debit", "Debit"]);

        let yaml = std::fs::read_to_string(&out_path).unwrap();
        let parsed = ReproductionSpec::parse_str(&yaml).unwrap();
        assert_eq!(parsed.steps.len(), 2);
        let Step::Http(second) = &parsed.steps[1] else {
            panic!("expected HttpStep");
        };
        assert_eq!(second.expect.body[0].equals, Some(json!(-3)));
        assert!(parsed.formal.is_some());
    }

    #[test]
    fn counterexample_mode_reports_no_counterexample_on_safe_model() {
        let tmp = tempfile::tempdir().unwrap();
        let map_path = tmp.path().join("action_map.yaml");
        std::fs::write(&map_path, wallet_action_map_yaml()).unwrap();

        let wallet_tla = repo_root().join("examples/python-wallet/WalletLedger.tla");
        let defaults = FormalDefaults::default();
        let report = synthesize(&SynthesizeOptions {
            spec: Some(&wallet_tla),
            cfg: None,
            map: &map_path,
            out: None,
            mode: SynthesizeMode::Counterexample,
            target_action: None,
            suite: None,
            max_states: DEFAULT_SYNTH_MAX_STATES,
            max_depth: DEFAULT_SYNTH_MAX_DEPTH,
            concurrent: false,
            formal_defaults: &defaults,
            search_roots: &[],
        })
        .unwrap();

        assert_eq!(report.status, SynthesizeStatus::NoCounterexample);
        assert!(report.specs.is_empty());
        assert!(!report.budget_exceeded);
    }

    #[test]
    fn concurrency_groups_consecutive_same_action_http_steps() {
        let tmp = tempfile::tempdir().unwrap();
        let tla_path = tmp.path().join("RaceWallet.tla");
        let cfg_path = tmp.path().join("RaceWallet.cfg");
        let map_path = tmp.path().join("map.yaml");
        let out_path = tmp.path().join("race.yaml");

        std::fs::write(
            &tla_path,
            r#"---- MODULE RaceWallet ----
EXTENDS Integers
CONSTANTS Txs
VARIABLES available, debits
vars == <<available, debits>>
Init ==
    /\ available = 5
    /\ debits = [t \in Txs |-> 0]
OpenAndDebit(t) ==
    /\ debits[t] = 0
    /\ available' = available - 4
    /\ debits' = [debits EXCEPT ![t] = 1]
Next == \E t \in Txs : OpenAndDebit(t)
Spec == Init /\ [][Next]_vars
AvailableNeverNegative == available >= 0
====
"#,
        )
        .unwrap();
        std::fs::write(
            &cfg_path,
            "SPECIFICATION Spec\nCONSTANTS\n  Txs = {t1, t2}\nINVARIANT AvailableNeverNegative\n",
        )
        .unwrap();
        std::fs::write(
            &map_path,
            r#"id_prefix: race
requires:
  services: [wallet]
formal:
  probes:
    wallet_state:
      type: http
      service: wallet
      method: GET
      path: /state
concurrency:
  enabled: true
  same_action_groups: [OpenAndDebit]
actions:
  OpenAndDebit:
    steps:
      - type: http
        name: "open-{{param.0}}"
        service: wallet
        method: POST
        path: /tx/open
        body:
          tx: "{{param.0}}"
        expect:
          status: 200
        observe:
          action: OpenAndDebit
          params: ["{{param.0}}"]
          probes: [wallet_state]
          state:
            available:
              from: probe.wallet_state.available
              as: int
            debits:
              "{{param.0}}":
                from: "probe.wallet_state.debits.{{param.0}}"
                as: int
              "...": 0
"#,
        )
        .unwrap();

        let defaults = FormalDefaults::default();
        let report = synthesize(&SynthesizeOptions {
            spec: Some(&tla_path),
            cfg: Some(&cfg_path),
            map: &map_path,
            out: Some(&out_path),
            mode: SynthesizeMode::Counterexample,
            target_action: None,
            suite: None,
            max_states: DEFAULT_SYNTH_MAX_STATES,
            max_depth: DEFAULT_SYNTH_MAX_DEPTH,
            concurrent: false,
            formal_defaults: &defaults,
            search_roots: &[],
        })
        .unwrap();

        assert_eq!(report.status, SynthesizeStatus::Synthesized);
        assert_eq!(report.specs[0].steps, 1);
        assert_eq!(report.specs[0].concurrent_groups, 1);

        let yaml = std::fs::read_to_string(&out_path).unwrap();
        let parsed = ReproductionSpec::parse_str(&yaml).unwrap();
        assert_eq!(parsed.steps.len(), 1);
        let Step::HttpConcurrent(conc) = &parsed.steps[0] else {
            panic!("expected HttpConcurrent step, got {:?}", parsed.steps[0]);
        };
        assert_eq!(conc.requests.len(), 2);
        assert_eq!(conc.expect.status, StatusExpect::Single(200));
        assert_eq!(conc.expect.counts.get(&200), Some(&2));
        let obs = conc.observe.as_ref().expect("merged observe preserved");
        assert_eq!(obs.action.as_deref(), Some("OpenAndDebit"));
        assert!(
            obs.params.is_none(),
            "distinct params cleared for race order independence"
        );
        assert_eq!(obs.probes, vec!["wallet_state"]);
        let debits_obj = obs.state["debits"].as_object().unwrap();
        assert!(debits_obj.contains_key("t1"));
        assert!(debits_obj.contains_key("t2"));
        assert!(debits_obj.contains_key(everystate::conform::REST_KEY));
    }

    #[test]
    fn suite_uncovered_mode_generates_yaml_from_suite_json_and_fallback() {
        let tmp = tempfile::tempdir().unwrap();
        let map_path = tmp.path().join("action_map.yaml");
        let suite_path = tmp.path().join("suite.json");
        let out_dir = tmp.path().join("generated");
        std::fs::write(&map_path, wallet_action_map_yaml()).unwrap();

        let wallet_tla = repo_root().join("examples/python-wallet/WalletLedger.tla");
        let suite_json = json!({
            "formal_coverage": [
                {
                    "spec": "WalletLedger.tla",
                    "spec_path": display_path(&wallet_tla),
                    "uncovered_actions": [
                        {
                            "action": "Refund",
                            "status": "found",
                            "unreachable_within_budget": false,
                            "witness": [
                                {
                                    "state": {
                                        "available": 10,
                                        "status": {"t1": "NONE", "t2": "NONE"},
                                        "debits": {"t1": 0, "t2": 0},
                                        "refunds": {"t1": 0, "t2": 0}
                                    }
                                },
                                {
                                    "action": "OpenAndDebit",
                                    "action_label": "OpenAndDebit(t1)",
                                    "state": {
                                        "available": 6,
                                        "status": {"t1": "PROCESSING", "t2": "NONE"},
                                        "debits": {"t1": 1, "t2": 0},
                                        "refunds": {"t1": 0, "t2": 0}
                                    }
                                },
                                {
                                    "action": "Approve",
                                    "action_label": "Approve(t1)",
                                    "state": {
                                        "available": 6,
                                        "status": {"t1": "APPROVED", "t2": "NONE"},
                                        "debits": {"t1": 1, "t2": 0},
                                        "refunds": {"t1": 0, "t2": 0}
                                    }
                                },
                                {
                                    "action": "Refund",
                                    "action_label": "Refund(t1)",
                                    "state": {
                                        "available": 9,
                                        "status": {"t1": "REFUNDED", "t2": "NONE"},
                                        "debits": {"t1": 1, "t2": 0},
                                        "refunds": {"t1": 1, "t2": 0}
                                    }
                                }
                            ]
                        },
                        {
                            "action": "FailAndReverse",
                            "status": "found",
                            "witness": null
                        }
                    ]
                }
            ]
        });
        std::fs::write(
            &suite_path,
            serde_json::to_string_pretty(&suite_json).unwrap(),
        )
        .unwrap();

        let defaults = FormalDefaults::default();
        let report = synthesize(&SynthesizeOptions {
            spec: None,
            cfg: None,
            map: &map_path,
            out: Some(&out_dir),
            mode: SynthesizeMode::SuiteUncovered,
            target_action: None,
            suite: Some(&suite_path),
            max_states: DEFAULT_SYNTH_MAX_STATES,
            max_depth: DEFAULT_SYNTH_MAX_DEPTH,
            concurrent: false,
            formal_defaults: &defaults,
            search_roots: &[],
        })
        .unwrap();

        assert_eq!(report.status, SynthesizeStatus::Synthesized);
        assert_eq!(report.specs.len(), 2);

        let refund_file = out_dir.join("wallet-synth-refund.yaml");
        let fail_file = out_dir.join("wallet-synth-failandreverse.yaml");
        assert!(refund_file.is_file());
        assert!(fail_file.is_file());

        let parsed_refund =
            ReproductionSpec::parse_str(&std::fs::read_to_string(&refund_file).unwrap()).unwrap();
        assert_eq!(parsed_refund.steps.len(), 3);
        let parsed_fail =
            ReproductionSpec::parse_str(&std::fs::read_to_string(&fail_file).unwrap()).unwrap();
        assert_eq!(parsed_fail.steps.len(), 2);
    }

    #[test]
    fn parse_action_label_handles_strings_numbers_bools_and_nested_exprs() {
        assert_eq!(parse_action_label_params("Tick"), Vec::<Value>::new());
        assert_eq!(
            parse_action_label_params("OpenAndDebit(t1)"),
            vec![json!("t1")]
        );
        assert_eq!(
            parse_action_label_params(r#"Transfer("a, b", 42, TRUE, <<1, 2>>)"#),
            vec![json!("a, b"), json!(42), json!(true), json!("<<1, 2>>")]
        );
    }

    #[test]
    fn preserves_runtime_variables_and_rejects_unknown_action_map_fields() {
        let bad_yaml = r#"
id_prefix: x
unknown_field: 123
actions:
  A:
    steps: []
"#;
        assert!(ActionMap::parse_str(bad_yaml).is_err());

        let tr = TraceTransition {
            action: "Open".to_string(),
            action_label: Some("Open(t1)".to_string()),
            params: vec![json!("t1")],
            named_params: BTreeMap::from([("t".to_string(), json!("t1"))]),
            prev_state: BTreeMap::new(),
            state: BTreeMap::from([("available".to_string(), json!(6))]),
        };
        let rendered = render_yaml_string("/tx/{{param.0}}/{{runtime_id}}", 1, &tr, false).unwrap();
        assert_eq!(rendered.as_str(), Some("/tx/t1/{{runtime_id}}"));

        let named = render_yaml_string("{{param.t}}", 1, &tr, true).unwrap();
        assert_eq!(named.as_str(), Some("t1"));

        assert!(render_yaml_string("{{param.5}}", 1, &tr, true).is_err());
        assert!(render_yaml_string("{{state.nope}}", 1, &tr, true).is_err());
    }

    #[test]
    fn cli_parses_all_synthesize_flags() {
        use clap::Parser;
        let cli = crate::cli::Cli::try_parse_from([
            "anabasis",
            "synthesize",
            "--spec",
            "WalletLedger.tla",
            "--cfg",
            "finding.cfg",
            "--map",
            "action_map.yaml",
            "--out",
            "out.yaml",
            "--mode",
            "action",
            "--target-action",
            "Refund",
            "--suite",
            "suite.json",
            "--max-states",
            "1000",
            "--max-depth",
            "12",
            "--concurrent",
        ])
        .unwrap();
        assert!(matches!(
            cli.command,
            crate::cli::Command::Synthesize {
                mode: Some(SynthesizeMode::Action),
                max_states: 1000,
                max_depth: 12,
                concurrent: true,
                ..
            }
        ));
    }

    #[test]
    fn deep_merge_replaces_projection_descriptors_instead_of_blending() {
        let mut a = json!({"from": "probe.a.x", "default": "NONE"});
        let b = json!({"from": "probe.b.y", "omit_if_null": true});
        deep_merge_state_value(&mut a, &b);
        assert_eq!(a, b);
    }

    #[test]
    fn suite_uncovered_skips_unmapped_action_witness_and_synthesizes_mappable_ones() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();

        let suite_json_path = root.join("suite.json");
        std::fs::write(
            &suite_json_path,
            serde_json::to_string_pretty(&serde_json::json!({
                "formal_coverage": [
                    {
                        "spec": "WalletLedger.tla",
                        "uncovered_actions": [
                            {
                                "action": "Refund",
                                "witness": [
                                    { "action": null, "action_label": null, "state": { "available": 10 } },
                                    { "action": "OpenAndDebit", "action_label": "OpenAndDebit(\"t1\")", "state": { "available": 6 } },
                                    { "action": "ProviderSettle", "action_label": "ProviderSettle(\"t1\")", "state": { "available": 6 } },
                                    { "action": "Refund", "action_label": "Refund(\"t1\")", "state": { "available": 10 } }
                                ]
                            },
                            {
                                "action": "OpenAndDebit",
                                "witness": [
                                    { "action": null, "action_label": null, "state": { "available": 10 } },
                                    { "action": "OpenAndDebit", "action_label": "OpenAndDebit(\"t1\")", "state": { "available": 6 } }
                                ]
                            }
                        ]
                    }
                ]
            }))
            .unwrap(),
        )
        .unwrap();

        let map_path = root.join("action_map.yaml");
        std::fs::write(
            &map_path,
            r#"
id_prefix: synth
formal:
  spec: WalletLedger.tla
actions:
  OpenAndDebit:
    steps:
      - type: http
        service: api
        method: POST
        path: "/tx/{{param.0}}/debit"
        expect:
          status: 200
  Refund:
    steps:
      - type: http
        service: api
        method: POST
        path: "/tx/{{param.0}}/refund"
        expect:
          status: 200
"#,
        )
        .unwrap();

        let out_dir = root.join("synthesized");
        let report = synthesize(&SynthesizeOptions {
            spec: None,
            cfg: None,
            map: &map_path,
            out: Some(&out_dir),
            mode: SynthesizeMode::SuiteUncovered,
            target_action: None,
            suite: Some(&suite_json_path),
            max_states: DEFAULT_SYNTH_MAX_STATES,
            max_depth: DEFAULT_SYNTH_MAX_DEPTH,
            concurrent: false,
            formal_defaults: &FormalDefaults::default(),
            search_roots: &[root.to_path_buf()],
        })
        .unwrap();

        assert_eq!(report.status, SynthesizeStatus::Synthesized);
        assert_eq!(report.specs.len(), 1, "{report:?}");
        assert_eq!(report.specs[0].target, "OpenAndDebit");
        assert!(report.specs[0].out_file.as_ref().unwrap().is_file());

        assert_eq!(report.skipped.len(), 1, "{report:?}");
        assert_eq!(report.skipped[0].action, "Refund");
        assert!(
            report.skipped[0]
                .reason
                .contains("unmapped action 'ProviderSettle' in witness"),
            "unexpected skip reason: {}",
            report.skipped[0].reason
        );
    }
}
