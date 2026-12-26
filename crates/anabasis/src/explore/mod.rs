//! Model-guided concurrency fuzzing and automatic shrinking (`anabasis explore`).
//!
//! Uses the embedded `everystate` TLA+ engine to drive a live API through
//! coverage-guided sequential and concurrent (`http_concurrent`) traces derived
//! from a `.tla`/`.cfg` model and `action_map.yaml`. Between the steps it also asks
//! for actions the model forbids there, which the API has to refuse. When a real violation
//! (`FormalStatus::Invariant`, `FormalStatus::Mismatch`, or concrete `Proof`
//! step failure) is detected, automatically shrinks the failing trace using
//! model-grounded delta-debugging (prefix search, single-step deletion, and
//! concurrent burst size reduction) down to the smallest valid reproduction
//! YAML, writing `repro-<n>.yaml`, dual-track `repro-<n>-replay.{html,md}`,
//! `explore.json`, and `explore.md`.

mod compile;
mod driver;
mod forbidden;
mod report;
mod shrink;
mod strategy;
#[cfg(test)]
mod tests;
mod unanswered;

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;

use anyhow::{Context, Result, bail};

use crate::cause::Cause;
use crate::config::DatabaseKind;
use crate::containers::{self, RunningContainers};
use crate::formal::FormalStatus;
use crate::interleave;
use crate::lifecycle::{
    RunOnceOptions, SlotContext, SlotReservation, WarmEnvironment, Workbench, attach_run_replay,
};
use crate::runner::{Outcome, RunResult};
use crate::spec::{MAX_FORMAL_HIDDEN, ReproductionSpec};
use crate::synthesize::{
    ActionMap, build_probe_formal_spec, display_path, refuse, render_and_validate_spec, slugify,
    step_problems,
};

pub use self::driver::SplitMix64;
pub use self::report::{
    ExploreReport, ExploreStatus, InterleaveTotals, ShrunkRepro, SkippedForbidden,
    serialize_redacted_json,
};
pub use self::unanswered::{AllowUnanswered, RepeatedWalks, UnansweredWalks};

#[allow(unused_imports)]
pub(crate) use self::compile::CompiledCandidate;
use self::compile::FORBIDDEN_STEP_PREFIX;
pub(crate) use self::compile::compile_candidate_trace;
pub(crate) use self::driver::ModelDriver;
#[allow(unused_imports)]
pub(crate) use self::driver::{CandidateEvent, CandidateTrace, ModelInitInfo};

use self::report::{
    build_bug_summary, build_bug_title, build_explore_report, copy_bug_replay, create_unique_dir,
    describe_forbidden_call, ensure_destination_not_symlink, formal_status_label, short_sha,
    utc_timestamp, write_atomic, write_explore_outputs,
};
use self::shrink::{BugFingerprint, FailureKind, shrink_failing_trace};
use self::unanswered::no_answer;

/// Default number of exploration iterations (`--iterations`).
pub const DEFAULT_EXPLORE_ITERATIONS: usize = 20;

/// Default maximum trace depth per iteration (`--max-depth`).
pub const DEFAULT_EXPLORE_MAX_DEPTH: usize = 8;

/// Default deterministic PRNG seed (`--seed`).
pub const DEFAULT_EXPLORE_SEED: u64 = 42;

/// Default probability of injecting a concurrent burst (`--concurrency`).
pub const DEFAULT_EXPLORE_CONCURRENCY: f64 = 0.35;

/// Default maximum distinct bugs to collect before stopping (`--max-bugs`).
pub const DEFAULT_EXPLORE_MAX_BUGS: usize = 1;

/// Default maximum live shrinking runs per discovered bug (`--shrink-budget`).
pub const DEFAULT_EXPLORE_SHRINK_BUDGET: usize = 20;

/// Options passed to [`run_explore`].
#[derive(Debug, Clone)]
pub struct ExploreOptions<'a> {
    pub spec: &'a Path,
    pub cfg: Option<&'a Path>,
    pub map: &'a Path,
    pub sha: Option<&'a str>,
    pub iterations: usize,
    pub max_depth: usize,
    pub seed: u64,
    pub concurrency: f64,
    pub max_bugs: usize,
    pub shrink_budget: usize,
    /// Schedules to try per run with a concurrent burst; 0 leaves the order to chance.
    pub interleave: usize,
    /// Each walk turns on only a random part of the actions of the map.
    pub swarm: bool,
    /// Actions that have to be seen done by the service: if one is not, the result is not green.
    pub require: &'a [String],
    /// Minutes after which no walk starts; `None` leaves it to `iterations`.
    pub budget_min: Option<u64>,
    /// Walks that may go without an answer before the result stops being green.
    pub allow_unanswered: AllowUnanswered,
    pub out_dir: Option<&'a Path>,
}

/// What `explore --dry-run` says of the walks it made: nothing is called, and no service starts.
/// A walk counts every action it makes as seen, which is what a run that conforms would show.
#[derive(Debug, Clone, serde::Serialize)]
pub struct WalkPlan {
    pub spec: String,
    pub seed: u64,
    pub swarm: bool,
    pub walks: usize,
    pub steps: usize,
    pub total_actions: usize,
    pub actions: Vec<String>,
    /// Different steps taken alone (a state, a call, the state it leads to). A burst is not one.
    pub transitions: usize,
    pub states: usize,
}

/// The search `--interleave` asks of every burst.
#[derive(Debug, Clone, Copy)]
pub(crate) struct InterleaveSearch {
    schedules: usize,
    seed: u64,
}

/// RAII session state holding the reusable environment, optional `scope: suite` containers and
/// Level 2 slot reservation across exploration iterations and shrinking runs.
///
/// Field declaration order guarantees that `warm` drops first (stopping the services), then
/// `suite_containers` (removing Docker containers), and `reservation` (releasing the slot lock)
/// last.
pub(crate) struct ExploreSession {
    warm: Option<WarmEnvironment>,
    suite_containers: Option<RunningContainers>,
    reservation: Option<Arc<SlotReservation>>,
    pub(crate) startup_err: Option<String>,
    interleave: Option<InterleaveSearch>,
    /// What any of its runs warned of: also of one that was cut, made again or tried to shorten a
    /// failure.
    warnings: RefCell<BTreeSet<String>>,
}

impl ExploreSession {
    /// How a run of this session goes: on its slot, and on the environment that it keeps.
    pub(crate) fn run_options(&self) -> RunOnceOptions<'_> {
        RunOnceOptions {
            reservation: self.reservation.as_deref(),
            reused_containers: self.suite_containers.as_ref(),
            warm: self.warm.as_ref(),
            confirm_reused: true,
            ..RunOnceOptions::default()
        }
    }

    pub(crate) fn start(
        workbench: &Workbench,
        sha_ref: Option<&str>,
        interleave: Option<InterleaveSearch>,
    ) -> Self {
        let use_suite_containers = containers::has_suite_scoped_containers(&workbench.config);
        let is_level2 = workbench.config.is_level2() || sha_ref.is_some();

        let mut reservation: Option<Arc<SlotReservation>> = None;
        let mut suite_containers: Option<RunningContainers> = None;
        let mut startup_err: Option<String> = None;

        if is_level2 {
            let sha = sha_ref.unwrap_or("");
            match workbench.reserve_slots(&[sha]) {
                Ok(mut reserved) => {
                    if let Some(res) = reserved.pop() {
                        if use_suite_containers {
                            match RunningContainers::start_suite_containers(
                                &workbench.config,
                                &res.context,
                            ) {
                                Ok(running) => {
                                    suite_containers = Some(running);
                                    reservation = Some(res);
                                }
                                Err(err) => {
                                    startup_err =
                                        Some(format!("suite containers startup: {err:#}"));
                                }
                            }
                        } else {
                            reservation = Some(res);
                        }
                    } else {
                        startup_err =
                            Some("failed to reserve slot for explore session".to_string());
                    }
                }
                Err(err) => {
                    startup_err = Some(format!("slot reservation failed: {err:#}"));
                }
            }
        } else if use_suite_containers {
            match SlotContext::new(
                &workbench.config,
                0,
                "",
                workbench.workdir.clone(),
                workbench.config_dir.clone(),
            )
            .and_then(|ctx| RunningContainers::start_suite_containers(&workbench.config, &ctx))
            {
                Ok(running) => {
                    suite_containers = Some(running);
                }
                Err(err) => {
                    startup_err = Some(format!("suite containers startup: {err:#}"));
                }
            }
        }

        Self {
            warm: workbench
                .reuse_environment_enabled()
                .then(WarmEnvironment::new),
            suite_containers,
            reservation,
            startup_err,
            interleave,
            warnings: RefCell::default(),
        }
    }
}

pub(super) fn execute_candidate(
    workbench: &Workbench,
    session: &ExploreSession,
    spec: &ReproductionSpec,
    sha_ref: Option<&str>,
    evidence_dir: &Path,
    spec_dir: &Path,
    fresh_environment: bool,
) -> Result<RunResult> {
    let searching = session.interleave.as_ref().map(|search| {
        let mut spec = spec.clone();
        interleave::request_search(&mut spec, search.schedules, search.seed);
        spec
    });
    let result = workbench.run_once(
        searching.as_ref().unwrap_or(spec),
        RunOnceOptions {
            sha: sha_ref,
            out_dir: Some(evidence_dir),
            spec_dir: Some(spec_dir),
            generate_replay: false,
            fresh_environment,
            ..session.run_options()
        },
    )?;
    (session.warnings.borrow_mut()).extend(result.warning.clone());
    Ok(result)
}

/// Checks the options, loads the map, and compiles the model (an error here is exit `3`).
fn open_model(
    workbench: &Workbench,
    opts: &ExploreOptions<'_>,
) -> Result<(ActionMap, ModelDriver, Vec<String>)> {
    validate_explore_options(workbench, opts)?;

    let action_map = ActionMap::load(opts.map)?;
    validate_action_map_against_config(&action_map, workbench)?;

    let probe_formal = build_probe_formal_spec(opts.spec, opts.cfg, &action_map)?;
    let model_search_roots = build_search_roots(workbench, opts.spec, opts.map);

    let driver = ModelDriver::spawn_swarm(
        probe_formal,
        workbench.config.formal.clone(),
        model_search_roots,
        &action_map,
        opts.seed,
        opts.swarm,
    )?;
    let required = check_required(opts.require, &driver.info.declared_actions, &action_map)?;
    Ok((action_map, driver, required))
}

/// The actions to require, once each. One that the model does not have, or that no run could
/// see the service do, is refused before a service starts.
fn check_required(
    require: &[String],
    declared: &[String],
    action_map: &ActionMap,
) -> Result<Vec<String>> {
    let mut required: Vec<String> = Vec::new();
    for action in require {
        if !declared.contains(action) {
            bail!(
                "--require '{action}' is not an action of the model. Its actions are: {}.",
                declared.join(", ")
            );
        }
        if let Some(why) = action_map.cannot_exercise(action) {
            bail!("--require '{action}' can never be seen done by the service: {why}");
        }
        if !required.contains(action) {
            required.push(action.clone());
        }
    }
    Ok(required)
}

/// Makes the walks of an exploration and says what they reach, without running any of them.
pub fn plan_explore(workbench: &Workbench, opts: ExploreOptions<'_>) -> Result<WalkPlan> {
    let (action_map, driver, required) = open_model(workbench, &opts)?;
    let mut actions: BTreeSet<String> = BTreeSet::new();
    let mut edges: HashSet<(u64, String, u64)> = HashSet::new();
    let mut states: HashSet<u64> = HashSet::new();
    let mut steps = 0;
    for _ in 0..opts.iterations {
        let pending: BTreeSet<String> = required
            .iter()
            .filter(|a| !actions.contains(*a))
            .cloned()
            .collect();
        let trace =
            driver.generate_trace_keeping(opts.max_depth, opts.concurrency, &actions, &pending)?;
        steps += trace
            .events
            .iter()
            .filter(|e| !matches!(e, CandidateEvent::Forbidden { .. }))
            .count();
        states.extend(&trace.visited_state_hashes);
        edges.extend(trace.edges.iter().cloned());
        for event in &trace.events {
            match event {
                CandidateEvent::Sequential { transition, .. } => {
                    if !action_map.is_silent(&transition.action) {
                        actions.insert(transition.action.clone());
                    }
                }
                CandidateEvent::ConcurrentBurst { transitions, .. } => {
                    actions.extend(transitions.iter().map(|t| t.action.clone()));
                }
                CandidateEvent::Forbidden { .. } => {}
            }
        }
    }
    Ok(WalkPlan {
        spec: display_path(&driver.info.spec_path),
        seed: opts.seed,
        swarm: opts.swarm,
        walks: opts.iterations,
        steps,
        total_actions: driver.info.declared_actions.len(),
        actions: actions.into_iter().collect(),
        transitions: edges.len(),
        states: states.len(),
    })
}

/// Validates inputs, compiles the TLA+ model, runs model-guided exploration
/// against the live API, automatically shrinks discovered bugs, and writes
/// `repro-<n>.yaml`, `repro-<n>-replay.{html,md}`, `explore.json`, and `explore.md`.
pub fn run_explore(workbench: &Workbench, opts: ExploreOptions<'_>) -> Result<ExploreReport> {
    let (action_map, driver, required) = open_model(workbench, &opts)?;
    let output_search_roots = build_output_search_roots(workbench);
    let deadline = opts.budget_min.and_then(|minutes| {
        Instant::now().checked_add(std::time::Duration::from_secs(minutes.saturating_mul(60)))
    });
    let mut stopped_by_budget = false;
    let finish = |report: ExploreReport, stopped_by_budget: bool| {
        let mut report = ExploreReport {
            swarm: opts.swarm,
            stopped_by_budget,
            allow_unanswered: opts.allow_unanswered,
            ..report.require(&required)
        };
        report.status = report.verdict();
        report.redacted()
    };

    let resolved_sha: Option<String> = match opts.sha {
        Some(sha_ref) => Some(workbench.resolve_sha(sha_ref)?),
        None if workbench.repo.is_some() => Some(workbench.resolve_sha("HEAD")?),
        None => None,
    };
    let sha_ref = resolved_sha.as_deref();

    let out_dir = match opts.out_dir {
        Some(custom) => {
            std::fs::create_dir_all(custom).with_context(|| {
                format!(
                    "failed to create explore output directory '{}'",
                    custom.display()
                )
            })?;
            custom.to_path_buf()
        }
        None => {
            let suffix = resolved_sha.as_deref().map(short_sha).unwrap_or("local");
            create_unique_dir(
                &workbench.workdir.join("explore"),
                &format!("{}-{suffix}-seed{}", utc_timestamp(), opts.seed),
            )?
        }
    };

    let started = Instant::now();
    let search = (opts.interleave > 0).then_some(InterleaveSearch {
        schedules: opts.interleave,
        seed: 0,
    });
    let mut interleaved = search.as_ref().map(|_| InterleaveTotals::default());
    let mut session = ExploreSession::start(workbench, sha_ref, search);

    let declared_actions = driver.info.declared_actions.clone();
    let total_actions = declared_actions.len();
    let spec_display = display_path(&driver.info.spec_path);

    let mut unanswered: Vec<UnansweredWalks> = Vec::new();
    if let Some(err) = session.startup_err.take() {
        unanswered::count(&mut unanswered, Cause::Environment, err, None);
        let report = build_explore_report(
            spec_display,
            opts.seed,
            0,
            0,
            &declared_actions,
            &action_map,
            &SeenActions::default(),
            0,
            unanswered,
            0,
            started.elapsed(),
            Vec::new(),
            out_dir.clone(),
        );
        let report = finish(report, false);
        write_explore_outputs(&out_dir, &report)?;
        return Ok(report);
    }

    let mut seen = SeenActions::default();
    let mut confirmed_unique_states: HashSet<u64> = HashSet::new();
    let mut seen_fingerprints: BTreeSet<BugFingerprint> = BTreeSet::new();
    let mut shrunk_repros: Vec<ShrunkRepro> = Vec::new();
    let mut executed_iterations = 0usize;
    let mut passed_runs = 0usize;
    let mut empty_walks = 0usize;
    let mut repeated = RepeatedWalks::default();
    // Off after a repeat that did not help, until a walk is answered: with the service down for
    // good, every walk would wait for it twice.
    let mut repeat_helps = true;
    let mut forbidden_calls = 0usize;
    let mut skipped: BTreeMap<(String, &'static str), usize> = BTreeMap::new();
    let mut asked: BTreeSet<String> = BTreeSet::new();

    'walks: for iter_idx in 1..=opts.iterations {
        if deadline.is_some_and(|at| Instant::now() >= at) {
            stopped_by_budget = true;
            break;
        }
        // A swarm walk may turn off anything but what the service still has to be seen doing.
        let pending: BTreeSet<String> = required
            .iter()
            .filter(|action| !seen.covered.contains(*action))
            .cloned()
            .collect();
        let mut trace = driver.generate_trace_keeping(
            opts.max_depth,
            opts.concurrency,
            &seen.any(),
            &pending,
        )?;
        for call in &trace.skipped {
            *skipped
                .entry((call.action.clone(), call.reason))
                .or_default() += 1;
        }
        if trace.events.is_empty() {
            // The model has nothing to ask from there: no question, and so no missing answer.
            empty_walks += 1;
            executed_iterations += 1;
            continue;
        }

        let iter_id = format!("{}-iter-{iter_idx}", slugify(&action_map.id_prefix));
        executed_iterations += 1;
        if let Some(search) = &mut session.interleave
            && iter_idx > 1
        {
            // A long request has more switches than the budget: each iteration starts elsewhere.
            search.seed = opts.seed.wrapping_add(iter_idx as u64).max(1);
        }
        let (compiled, result) = loop {
            let compiled = compile_candidate_trace(
                &trace,
                &action_map,
                &iter_id,
                &format!("Explore iteration {iter_idx} ({})", trace.root_name),
                Some(&out_dir),
                &output_search_roots,
            )?;
            compiled.spec.validate_against_config(&workbench.config)?;

            let attempt = |fresh_environment| -> Result<(PathBuf, Result<RunResult>)> {
                let run_dir = create_unique_dir(
                    &workbench.evidence_root(),
                    &format!("explore-iter-{}-{iter_idx}", utc_timestamp()),
                )?;
                let run = execute_candidate(
                    workbench,
                    &session,
                    &compiled.spec,
                    sha_ref,
                    &run_dir,
                    &out_dir,
                    fresh_environment,
                );
                Ok((run_dir, run))
            };
            let (mut run_dir, mut run) = attempt(false)?;
            // A run on kept services that did not pass was already repeated on new ones.
            let mut again = session.warm.as_ref().and_then(WarmEnvironment::take_repeat);
            if again.is_none()
                && repeat_helps
                && let Some((Cause::Environment, why)) = no_answer(&run)
            {
                (run_dir, run) = attempt(true)?;
                again = Some(why);
            }
            if let Some(why) = again {
                if repeated.walks == 0 {
                    repeated.reason = why;
                }
                repeated.walks += 1;
                repeated.answered += usize::from(no_answer(&run).is_none());
            }
            let missing = no_answer(&run);
            repeat_helps = match &missing {
                None => true,
                Some((cause, _)) => repeat_helps && *cause != Cause::Environment,
            };
            // What the service answered up to a refusal may still be judged, below.
            let Ok(result) = run else {
                if let Some((cause, why)) = missing {
                    unanswered::count(&mut unanswered, cause, why, Some(&run_dir));
                }
                continue 'walks;
            };
            // The service refused a call it had every right to refuse, and the rest of the walk
            // made no sense: judge the walk up to there.
            let Some(refused) = compiled.refused_before_failure(&result) else {
                if let Some((cause, why)) = missing {
                    unanswered::count(&mut unanswered, cause, why, Some(&run_dir));
                }
                break (compiled, result);
            };
            let plan = trace.event_plans()[..=refused].to_vec();
            let Some(shorter) = driver.reground_trace(trace.init_index, plan)? else {
                let why = "the walk could not be cut at the call the service refused".to_string();
                unanswered::count(&mut unanswered, Cause::Spec, why, Some(&run_dir));
                continue 'walks;
            };
            trace = shorter;
        };
        // The checker only counts so many unobserved steps, and the service may have taken
        // more: it is a bug only if the model forbids the call however many there were.
        if trace.ends_unproven()
            && FailureKind::classify(&result).is_some_and(|k| k != FailureKind::ConcreteProof)
            && let Some((call, _)) = describe_forbidden_call(&trace, &result)
        {
            let plan = trace.event_plans();
            match driver.reground_thoroughly(trace.init_index, plan)? {
                Some(proven) if !proven.ends_unproven() => trace = proven,
                _ => {
                    let why = format!(
                        "{call} was accepted where no {MAX_FORMAL_HIDDEN} unobserved steps \
                         allow it, and with more of them the model may: this could not be \
                         told"
                    );
                    let run_dir = Some(result.evidence_dir.as_path());
                    unanswered::count(&mut unanswered, Cause::Limit, why, run_dir);
                    continue;
                }
            }
        }
        seen.count_answers(&compiled.spec, &result);

        if let (Some(totals), Some(summary)) = (&mut interleaved, &result.interleave) {
            totals.add(summary);
        }
        if result.outcome != Outcome::Inconclusive {
            forbidden_calls += trace.forbidden_calls();
            asked.extend(trace.events.iter().filter_map(|event| match event {
                CandidateEvent::Forbidden { transition, .. } => Some(transition.action.clone()),
                _ => None,
            }));
        }

        // Update coverage & unique states from executed runs.
        match result.outcome {
            Outcome::Pass => {
                passed_runs += 1;
                confirmed_unique_states.extend(&trace.visited_state_hashes);
                seen.record(&result);
            }
            // Counted where its cause is known.
            Outcome::Inconclusive => {}
            Outcome::Fail => {
                confirmed_unique_states.extend(&trace.visited_state_hashes);
                seen.record(&result);

                let Some(initial_kind) = FailureKind::classify(&result) else {
                    continue;
                };
                let original_steps = compiled.spec.steps.len();
                let next_bug_idx = shrunk_repros.len() + 1;

                let shrunk = shrink_failing_trace(
                    workbench,
                    &session,
                    &driver,
                    &action_map,
                    sha_ref,
                    &out_dir,
                    &output_search_roots,
                    trace,
                    result,
                    initial_kind,
                    opts.shrink_budget,
                    next_bug_idx,
                )?;

                let fingerprint = BugFingerprint::from_bug(&shrunk.failure_kind, &shrunk.trace);
                if !seen_fingerprints.insert(fingerprint) {
                    continue;
                }

                let bug_id = format!("bug-{next_bug_idx}");
                let final_spec_id = format!("{}-{bug_id}", slugify(&action_map.id_prefix));
                let forbidden = describe_forbidden_call(&shrunk.trace, &shrunk.result);
                let final_title = build_bug_title(
                    &shrunk.trace.root_name,
                    &shrunk.failure_kind,
                    forbidden.as_ref().map(|(call, _)| call.as_str()),
                    next_bug_idx,
                );
                let mut final_compiled = compile_candidate_trace(
                    &shrunk.trace,
                    &action_map,
                    &final_spec_id,
                    &final_title,
                    Some(&out_dir),
                    &output_search_roots,
                )?;

                if let Some(summary) = &shrunk.result.interleave {
                    interleave::pin_orders(&mut final_compiled.spec, summary);
                    final_compiled.yaml = render_and_validate_spec(&final_compiled.spec)?;
                }

                let yaml_filename = format!("repro-{next_bug_idx}.yaml");
                let yaml_dest = out_dir.join(&yaml_filename);
                ensure_destination_not_symlink(&yaml_dest)?;
                write_atomic(&yaml_dest, &final_compiled.yaml)?;

                // Generate dual-track replay for the final shrunk bug evidence and copy it to `<out>`.
                let mut final_result = shrunk.result;
                attach_run_replay(&final_compiled.spec, &mut final_result, sha_ref);
                let replay_filename = copy_bug_replay(&out_dir, &final_result, next_bug_idx);

                let formal_status = final_result
                    .formal_report
                    .as_ref()
                    .map(|r| formal_status_label(r.status).to_string());
                let invariant_name = shrunk.failure_kind.invariant_name();
                let summary = match forbidden {
                    Some((_, summary)) => summary,
                    None => build_bug_summary(&final_result),
                };

                shrunk_repros.push(ShrunkRepro {
                    id: bug_id,
                    original_steps,
                    shrunk_steps: final_compiled.spec.steps.len(),
                    kind: shrunk.failure_kind.kind_str().to_string(),
                    summary,
                    yaml_path: yaml_filename,
                    replay_path: replay_filename,
                    formal_status,
                    invariant_name,
                });

                if shrunk_repros.len() >= opts.max_bugs {
                    break;
                }
            }
        }
    }

    let mut report = build_explore_report(
        spec_display,
        opts.seed,
        executed_iterations,
        confirmed_unique_states.len(),
        &declared_actions,
        &action_map,
        &seen,
        passed_runs,
        unanswered,
        forbidden_calls,
        started.elapsed(),
        shrunk_repros,
        out_dir.clone(),
    );
    report.interleave = interleaved;
    report.empty_walks = empty_walks;
    report.forbidden_skipped = skipped
        .into_iter()
        .map(|((action, reason), times)| SkippedForbidden {
            never_asked: !asked.contains(&action),
            action,
            times,
            reason: reason.to_string(),
        })
        .collect();
    report.warnings = session.warnings.take().into_iter().collect();
    report.repeated_walks = (repeated.walks > 0).then_some(repeated);
    let report = finish(report, stopped_by_budget);

    debug_assert_eq!(report.total_actions, total_actions);
    write_explore_outputs(&out_dir, &report)?;
    Ok(report)
}

pub(super) fn validate_explore_options(
    workbench: &Workbench,
    opts: &ExploreOptions<'_>,
) -> Result<()> {
    if opts.iterations == 0 {
        bail!("--iterations must be at least 1");
    }
    if opts.max_depth == 0 {
        bail!("--max-depth must be at least 1");
    }
    if !opts.concurrency.is_finite() || !(0.0..=1.0).contains(&opts.concurrency) {
        bail!(
            "--concurrency must be a finite number in 0.0..=1.0, got {}",
            opts.concurrency
        );
    }
    if opts.max_bugs == 0 {
        bail!("--max-bugs must be at least 1");
    }
    if opts.budget_min == Some(0) {
        bail!("--budget-min must be at least 1");
    }
    if opts.interleave > interleave::MAX_SCHEDULES {
        bail!(
            "--interleave must be 0..={}, got {}",
            interleave::MAX_SCHEDULES,
            opts.interleave
        );
    }
    if opts.interleave > 0 && workbench.config.database.is_none() {
        bail!("--interleave needs 'database' in anabasis.yaml");
    }
    if opts.interleave > 0 && workbench.config.database_kind() == DatabaseKind::Mysql {
        bail!(
            "--interleave orders commands only in Postgres, and the database is MySQL: without it, bursts go in whatever order they arrive"
        );
    }
    if let Some(sha_ref) = opts.sha
        && workbench.repo.is_none()
    {
        bail!(
            "'anabasis explore --sha {sha_ref}' requires Level 2 configuration with 'repo' (or --repo)"
        );
    }
    if let Some(out) = opts.out_dir
        && out.exists()
        && !out.is_dir()
    {
        bail!("--out '{}' exists and is not a directory", out.display());
    }
    Ok(())
}

fn validate_action_map_against_config(action_map: &ActionMap, workbench: &Workbench) -> Result<()> {
    for svc in &action_map.requires.services {
        if !workbench.config.services.contains_key(svc) {
            bail!(
                "action map requires service '{svc}', which is not declared in anabasis.yaml services"
            );
        }
    }
    refuse(&step_problems(action_map, Some(&workbench.config)))
        .context("the action map does not agree with anabasis.yaml")
}

fn build_output_search_roots(workbench: &Workbench) -> Vec<PathBuf> {
    let mut roots = Vec::new();
    if let Some(repo) = &workbench.repo
        && repo.is_dir()
    {
        roots.push(repo.clone());
    }
    if !roots.iter().any(|r| r == &workbench.config_dir) {
        roots.push(workbench.config_dir.clone());
    }
    roots
}

fn build_search_roots(workbench: &Workbench, spec_path: &Path, map_path: &Path) -> Vec<PathBuf> {
    let mut roots = Vec::new();
    let mut push_unique = |p: PathBuf| {
        if !p.as_os_str().is_empty() && !roots.iter().any(|existing| existing == &p) {
            roots.push(p);
        }
    };
    if let Some(repo) = &workbench.repo
        && repo.is_dir()
    {
        push_unique(repo.clone());
    }
    push_unique(workbench.config_dir.clone());
    if let Some(parent) = spec_path.parent().filter(|p| !p.as_os_str().is_empty()) {
        push_unique(parent.to_path_buf());
    }
    if let Some(map_dir) = map_path.parent().filter(|p| !p.as_os_str().is_empty()) {
        push_unique(map_dir.to_path_buf());
    }
    if let Ok(cwd) = std::env::current_dir() {
        push_unique(cwd);
    }
    roots
}

/// What the runs showed of each action, from their formal reports.
#[derive(Debug, Clone, Default)]
pub(super) struct SeenActions {
    /// Done by the service.
    pub(super) covered: BTreeSet<String>,
    /// Done by the test, in place of something outside the service.
    pub(super) simulated: BTreeSet<String>,
    pub(super) inferred: BTreeSet<String>,
    /// How many times each call was answered, and refused.
    pub(super) answers: BTreeMap<String, (usize, usize)>,
}

impl SeenActions {
    fn record(&mut self, result: &RunResult) {
        let Some(report) = &result.formal_report else {
            return;
        };
        if report.status != FormalStatus::Conforms {
            return;
        }
        self.covered.extend(report.covered_actions.iter().cloned());
        self.simulated
            .extend(report.simulated_actions.iter().cloned());
        self.inferred
            .extend(report.inferred_actions.iter().cloned());
    }

    /// Counts the answers to the calls of `spec`, leaving out the forbidden ones.
    fn count_answers(&mut self, spec: &ReproductionSpec, result: &RunResult) {
        for seen in &result.observations {
            let step = seen
                .step_index
                .checked_sub(1)
                .and_then(|i| spec.steps.get(i));
            if step.is_none_or(|s| s.name().starts_with(FORBIDDEN_STEP_PREFIX)) {
                continue;
            }
            // A step that names its action passed only with a status that accepts it.
            let named = seen.observe.action.iter().map(|action| (action, false));
            let entries = seen.observe.burst.iter().zip(&seen.statuses);
            let tied = entries.filter_map(|(entry, status)| {
                let entry = entry.as_ref()?;
                Some((&entry.action, entry.happened(*status) == Some(false)))
            });
            for (action, refused) in named.take(seen.statuses.len()).chain(tied) {
                let (answered, no) = self.answers.entry(action.clone()).or_default();
                *answered += 1;
                *no += usize::from(refused);
            }
        }
    }

    /// The actions the walks need not look for any more.
    fn any(&self) -> BTreeSet<String> {
        let sets = [&self.covered, &self.simulated];
        sets.into_iter().flatten().cloned().collect()
    }
}
