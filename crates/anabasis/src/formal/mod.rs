//! Formal TLA+ verification bridge powered by the embedded `anabasis-everystate`
//! (`everystate::conform`) engine.
//!
//! Provides four building blocks for Slices 2, 5, and 6:
//! 1. **Model loading & compilation** ([`load_model`], [`validate_model`]): resolves
//!    `.tla`/`.cfg` files across search roots, merges inline `specification`,
//!    `init`/`next`, `constants`, and `invariants` overrides, and compiles the
//!    TLA+ model in-process without a JVM.
//! 2. **State projection** ([`project_observation`]): projects live `step`, `probe`,
//!    and `var` data into partial JSON observations supporting `{{var}}`
//!    interpolation, `{ from, as, default, omit_if_null, map, divide_by }`, and
//!    `everystate::conform::REST_KEY` (`"..."`), while recording `step_index` /
//!    `step_name` metadata for dual-track replay.
//! 3. **Trace conformance checking** ([`check_formal_trace`], [`write_formal_report`]):
//!    runs `everystate::conform::check_trace` inside a clean per-check arena thread,
//!    produces a redacted [`FormalReport`] ready for `formal.json`, and computes
//!    the pure [`VerdictEffect`] for `run`, `pair`, and `mutant`.
//! 4. **Suite model coverage & minimal witnesses** ([`compute_model_coverage`]):
//!    aggregates TLA+ action coverage across conforming runs and runs a single
//!    bounded BFS from `Init` to synthesize shortest-path witnesses for every
//!    uncovered action.

mod action_names;
mod conformance;
mod coverage;
mod model;
mod params;
mod projection;
mod relevance;
mod risk;

#[cfg(test)]
mod tests;

/// Stack size (8 MiB) for dedicated `everystate` arena worker threads so
/// recursive TLA+ operators behave consistently across Linux, macOS, and Windows.
pub(crate) const EVERYSTATE_THREAD_STACK_BYTES: usize = 8 * 1024 * 1024;

/// Default state-space cap for uncovered-action witness BFS.
pub const DEFAULT_WITNESS_MAX_STATES: usize = 50_000;

/// Default depth cap for uncovered-action witness BFS.
pub const DEFAULT_WITNESS_MAX_DEPTH: usize = 20;

pub use conformance::{
    FormalBehaviorStep, FormalDiagnostics, FormalDiff, FormalEnabled, FormalNearest, FormalReport,
    FormalStatus, VerdictEffect, check_formal_trace, check_formal_trace_on_model,
    effective_conform_options, verdict_effect_for, write_formal_report,
};
pub(crate) use conformance::{
    LIMIT_ADVICE, collect_declared_actions as declared_actions, everystate_json_to_serde,
    state_to_json_map,
};
pub(crate) use coverage::{
    BfsNode, Hit, hash_state, search_actions, state_passes_constraints, steps_checker,
};
pub use coverage::{
    CoveredAction, ModelCoverageReport, SuiteFormalRun, UncoveredAction, WitnessBudget,
    WitnessStatus, WitnessStep, compute_model_coverage, compute_model_coverage_and_risk,
    compute_model_coverage_and_risk_on_model, compute_model_coverage_on_model, risk_of_report,
};
pub use model::{
    FormalLoadError, FormalLoadErrorKind, LoadedModel, ModelSummary, ResolvedFormalPaths,
    format_tla_constant, load_model, priority_model_files, priority_model_problems,
    resolve_formal_paths, validate_model, validate_spec_model,
};
pub(crate) use model::{display_path, normalize_path};
pub use projection::{
    ObservedBurstAction, ProjectedObservation, ProjectionContext, project_observation,
    project_observation_with_defaults, serialize_trace_jsonl,
};
pub(crate) use relevance::{Relevance, Relevant};
pub use risk::{ActionRisk, GapKind, IgnoredInvariant, InvariantReads, ModelRisk, RiskBasis};
pub(crate) use risk::{PRIORITY_FACTOR, mark_priority, order_by as risk_order_by};

// -----------------------------------------------------------------------------
// Dedicated per-check arena worker thread
// -----------------------------------------------------------------------------

/// Runs `f` inside `everystate::arena::run` on a fresh dedicated OS thread so
/// repeated formal checks in one process never leak allocations or hit the
/// once-per-thread arena invariant.
pub(crate) fn run_in_everystate_thread<T, E, F>(f: F) -> std::result::Result<T, E>
where
    T: Send + 'static,
    E: From<FormalLoadError> + Send + 'static,
    F: FnOnce() -> std::result::Result<T, E> + Send + 'static,
{
    let handle = std::thread::Builder::new()
        .name("anabasis-everystate".to_string())
        .stack_size(EVERYSTATE_THREAD_STACK_BYTES)
        .spawn(move || everystate::arena::run(f))
        .map_err(|e| {
            FormalLoadError::new(
                FormalLoadErrorKind::InternalError,
                format!("failed to spawn everystate worker thread: {e}"),
            )
        })?;

    match handle.join() {
        Ok(result) => result,
        Err(payload) => {
            let detail = payload
                .downcast_ref::<&str>()
                .copied()
                .or_else(|| payload.downcast_ref::<String>().map(String::as_str))
                .unwrap_or("unknown panic");
            Err(FormalLoadError::new(
                FormalLoadErrorKind::InternalError,
                format!("everystate worker panicked: {detail}"),
            )
            .into())
        }
    }
}
