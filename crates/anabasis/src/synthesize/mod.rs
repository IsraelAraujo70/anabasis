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
//! [`crate::spec::ReproductionSpec::parse_str`] before being written to disk.

mod action_map;
mod emit;
mod observe;
mod placeholders;
mod short_form;
mod step_check;
mod suite_uncovered;
#[cfg(test)]
mod tests;
mod trace;

use std::path::{Path, PathBuf};

use anyhow::{Result, bail};
use clap::ValueEnum;
use serde::{Deserialize, Serialize};

use crate::config::FormalDefaults;
use crate::formal::{DEFAULT_WITNESS_MAX_DEPTH, DEFAULT_WITNESS_MAX_STATES};

pub use self::action_map::{ActionMap, ConcurrencyConfig, FormalTemplate, How, MappedAction};

pub(crate) use self::action_map::refuse;
pub(crate) use self::emit::{
    build_probe_formal_spec, display_path, expand_transition_steps, format_output_formal_path,
    merge_observations, render_and_validate_spec, slugify,
};
pub(crate) use self::observe::{Observer, saved_vars};
pub(crate) use self::placeholders::interpolate_initial_observe;
#[allow(unused_imports)]
pub(crate) use self::placeholders::parse_action_label_params;
pub(crate) use self::step_check::step_problems;
#[allow(unused_imports)]
pub(crate) use self::trace::run_in_everystate_thread;
pub(crate) use self::trace::{
    TraceTransition, hash_state, state_passes_constraints, state_to_json_map,
    transition_from_action,
};

use self::suite_uncovered::synthesize_suite_uncovered;
use self::trace::{synthesize_action, synthesize_counterexample};

/// Default state-space cap for synthesis searches.
pub const DEFAULT_SYNTH_MAX_STATES: usize = DEFAULT_WITNESS_MAX_STATES;

/// Default depth cap for synthesis searches.
pub const DEFAULT_SYNTH_MAX_DEPTH: usize = DEFAULT_WITNESS_MAX_DEPTH;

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
    /// Actions of the trace that no step of the spec runs or waits for: the service does them by
    /// itself, and the action map does not say how to see them.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub not_driven: Vec<String>,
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

impl SynthesizeReport {
    /// `2` when a search stopped at `--max-states` or `--max-depth` before it could tell, also if
    /// other specs were written: "not found" is only an answer when everything was searched.
    pub fn exit_code(&self) -> u8 {
        if self.budget_exceeded {
            crate::cli::EXIT_INCONCLUSIVE
        } else {
            crate::cli::EXIT_OK
        }
    }
}

fn is_false(b: &bool) -> bool {
    !*b
}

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
