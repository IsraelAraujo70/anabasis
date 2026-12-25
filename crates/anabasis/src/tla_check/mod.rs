//! `anabasis check`: model-checks TLA+ specs on the embedded checker and holds
//! each result against what the manifest expects of it.
//!
//! One model (`anabasis check Model.tla`) must hold. A manifest
//! (`anabasis check --manifest checks.yaml`) lists models that must hold and
//! models that must be violated by a named invariant: a model expected to be
//! violated that passes, or is violated by something else, has lost the
//! ability to catch its bug, and fails like any other mismatch.
//!
//! A flow file (`anabasis check flows/pay.ts`, experimental, see `crate::flow`)
//! is a design that must hold, and one check for each rule that a mutant breaks.
//!
//! Exit codes follow the other commands: `0` everything as expected, `1` a
//! result differs from the expectation, `2` a time or state limit stopped a
//! check (never read as a pass), `3` invalid input (manifest, spec, config).

mod growth;
mod guards;
mod manifest;
mod report;
mod runner;
mod workers;

#[cfg(test)]
mod tests;

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Result, bail};

use crate::flow;

pub(crate) use self::manifest::glob_match;
pub use self::manifest::{Check, Defaults, Entry, Expect, Manifest, Selection, Shard, select};
pub(crate) use self::report::write_atomic;
pub use self::report::{
    ActualView, CheckItem, CheckOutput, ItemStatus, serialize_redacted_json, write_outputs,
};
pub use self::runner::{Actual, BudgetKind, Limits, RunResult, TraceStep, run_model, run_text};

/// Where the model of a check comes from.
#[derive(Debug, Clone)]
pub enum Model {
    /// The files of the check.
    Files,
    /// This check of a flow file.
    Flow(Arc<flow::FlowFile>, usize),
    /// A flow file that cannot be read, and why.
    Unreadable(String),
}

/// Options of one `anabasis check` run.
#[derive(Debug, Clone, Default)]
pub struct CheckOptions {
    pub selection: Selection,
    /// Checks running at the same time.
    pub jobs: usize,
    /// Workers in all, shared by the checks running at the same time, each of
    /// which has at least one (default: the cores of the machine).
    pub workers: Option<usize>,
    /// Ceiling for every check, in seconds (an entry may ask for less).
    pub timeout_s: Option<u64>,
    /// Ceiling of distinct states for every check (an entry may ask for less).
    pub max_states: Option<u64>,
    /// Ceiling of memory for every check, in MB (default: none for a `.tla`,
    /// [`flow::MAX_MEMORY_MB`] for a flow file).
    pub max_memory_mb: Option<u64>,
    /// Report deadlocks for every check.
    pub deadlock: bool,
    /// Minutes in all: no check starts after this deadline, and those left
    /// over are reported as not run.
    pub budget_min: Option<u64>,
    /// Print one line per finished check on stderr.
    pub progress: bool,
    /// Replaces `budget_min` with an exact duration (tests only need less than a minute).
    pub budget_override: Option<Duration>,
}

fn tighter(a: Option<u64>, b: Option<u64>) -> Option<u64> {
    match (a, b) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (a, b) => a.or(b),
    }
}

/// Runs a manifest, or one spec when `single` is given.
pub fn run_manifest(manifest: &Path, options: &CheckOptions) -> Result<CheckOutput> {
    let (_, checks) = Manifest::load(manifest)?;
    let selected = select(checks, &options.selection)?;
    let label = manifest.to_string_lossy().into_owned();
    execute(selected, "manifest", Some(label), options)
}

/// Checks one model, which must hold, or every check of a flow file. `cfg`
/// defaults to `<spec>.cfg`.
pub fn run_single(spec: &Path, cfg: Option<&Path>, options: &CheckOptions) -> Result<CheckOutput> {
    let is_flow = flow::is_flow(spec);
    if !is_flow && spec.extension().and_then(|e| e.to_str()) != Some("tla") {
        bail!(
            "'{}' is not a .tla file nor a flow file (.ts)",
            spec.display()
        );
    }
    if is_flow && (cfg.is_some() || options.deadlock) {
        bail!("--cfg and --deadlock are for a .tla model, not for a flow file");
    }
    let cfg = cfg
        .map(Path::to_path_buf)
        .unwrap_or_else(|| spec.with_extension("cfg"));
    execute(checks_of(spec, cfg, is_flow), "single", None, options)
}

/// The check of a model, or those of a flow file.
fn checks_of(spec: &Path, cfg: PathBuf, is_flow: bool) -> Vec<Check> {
    let name = spec
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "model".into());
    let check = check_of(spec, cfg, name);
    match is_flow {
        true => check.of_flow(),
        false => vec![check],
    }
}

fn check_of(spec: &Path, cfg: PathBuf, name: String) -> Check {
    Check {
        name,
        spec_label: spec.to_string_lossy().into_owned(),
        cfg_label: cfg.to_string_lossy().into_owned(),
        spec: spec.to_path_buf(),
        cfg,
        dir: ".".into(),
        tags: Vec::new(),
        expect: Expect::Pass,
        timeout: None,
        max_states: None,
        deadlock: false,
        workers: None,
        model: Model::Files,
    }
}

/// These checks of a flow file, by name, in this order.
pub(crate) fn run_flow_checks(
    file: &Arc<flow::FlowFile>,
    spec: &Path,
    stem: &str,
    names: &[String],
) -> Result<Vec<CheckItem>> {
    let options = CheckOptions {
        jobs: 1,
        ..CheckOptions::default()
    };
    let whole = check_of(spec, spec.with_extension("cfg"), stem.to_string());
    let mut checks = whole.of_file(file);
    checks.retain(|c| names.contains(&c.name));
    let place = |c: &Check| names.iter().position(|n| *n == c.name);
    checks.sort_by_key(place);
    Ok(execute(checks, "single", None, &options)?.checks)
}

fn execute(
    checks: Vec<Check>,
    mode: &'static str,
    manifest: Option<String>,
    options: &CheckOptions,
) -> Result<CheckOutput> {
    if options.jobs == 0 {
        bail!("--jobs must be at least 1");
    }
    for (flag, value) in [
        ("--timeout-s", options.timeout_s),
        ("--max-states", options.max_states),
        ("--max-memory-mb", options.max_memory_mb),
        ("--budget-min", options.budget_min),
    ] {
        if value == Some(0) {
            bail!("{flag} must be at least 1");
        }
    }
    if options.workers == Some(0) {
        bail!("--workers must be at least 1");
    }
    let started = Instant::now();
    let deadline = options
        .budget_override
        .or(options
            .budget_min
            .map(|m| Duration::from_secs(m.saturating_mul(60))))
        .and_then(|d| started.checked_add(d));
    let full_trace = mode == "single" && checks.iter().all(|c| matches!(c.model, Model::Files));
    let slots: Vec<Mutex<Option<CheckItem>>> = checks.iter().map(|_| Mutex::new(None)).collect();
    let next = AtomicUsize::new(0);
    let jobs = options.jobs.min(checks.len()).max(1);
    let total = options.workers.unwrap_or_else(workers::cores);
    let pool = workers::Pool::new(total, jobs, checks.len());

    std::thread::scope(|scope| {
        for _ in 0..jobs {
            scope.spawn(|| {
                loop {
                    let i = next.fetch_add(1, Ordering::SeqCst);
                    let Some(check) = checks.get(i) else { break };
                    let item = if deadline.is_some_and(|d| Instant::now() >= d) {
                        report::not_run(check)
                    } else {
                        let mine = pool.take(check.workers);
                        run_check(check, options, mine.count(), full_trace)
                    };
                    if options.progress {
                        eprintln!("{}", report::progress_line(&item));
                    }
                    *slots[i].lock().expect("slot lock") = Some(item);
                }
            });
        }
    });

    let items = slots
        .into_iter()
        .map(|s| s.into_inner().expect("slot lock").expect("every check ran"))
        .collect();
    Ok(report::build_output(
        mode,
        manifest,
        options,
        total,
        items,
        started.elapsed(),
    ))
}

fn run_check(check: &Check, options: &CheckOptions, workers: usize, full_trace: bool) -> CheckItem {
    let mut limits = Limits {
        timeout: tighter(check.timeout.map(|t| t.as_secs()), options.timeout_s)
            .map(Duration::from_secs),
        max_states: tighter(check.max_states, options.max_states),
        max_memory: options.max_memory_mb.map(|mb| mb.saturating_mul(1 << 20)),
        check_deadlock: check.deadlock || options.deadlock,
        workers,
    };
    let started = Instant::now();
    let result = match &check.model {
        Model::Files => run_model(&check.spec, &check.cfg, limits),
        Model::Unreadable(why) => RunResult::of(Actual::Invalid(why.clone())),
        Model::Flow(file, c) => {
            limits.timeout = limits
                .timeout
                .or(Some(Duration::from_secs(flow::TIMEOUT_S)));
            limits.max_states = limits.max_states.or(Some(flow::MAX_STATES));
            let memory_mb = tighter(file.limits().memory_mb, options.max_memory_mb);
            let memory_mb = memory_mb.unwrap_or(flow::MAX_MEMORY_MB);
            limits.max_memory = Some(memory_mb.saturating_mul(1 << 20));
            // A flow that ends is not a deadlock.
            limits.check_deadlock = false;
            run_text(file.modules(*c), file.cfg(*c), limits)
        }
    };
    let mut extra = report::Extra::default();
    if let Model::Flow(file, c) = &check.model {
        // The time of a check is for all that it asks.
        let run = |cfg: &str| {
            let mut limits = limits;
            if let Some(all) = limits.timeout {
                limits.timeout = all.checked_sub(started.elapsed());
                if limits.timeout.is_none() {
                    return RunResult::of(Actual::Budget(BudgetKind::Timeout));
                }
            }
            run_text(file.modules(*c), cfg, limits)
        };
        if matches!(result.actual, Actual::Pass | Actual::Violates { .. }) {
            extra.expects = file.expects(*c).map(run);
        }
        let wrong = extra.expects.as_ref().map(|e| &e.actual);
        match &result.actual {
            // What an `expect` finds says more than where the scenario stops.
            _ if matches!(wrong, Some(Actual::Violates { .. })) => {}
            Actual::Violates { .. } => extra.control = file.control(*c).map(run),
            // The scenario does not end: the first step that it never gets past.
            Actual::Pass if check.expect != Expect::Pass => {
                let stops = file.stops(*c);
                let mut step = stops.len();
                // The whole path is the first, and this check said no to it.
                for cfg in stops.iter().skip(1) {
                    step -= 1;
                    match run(cfg).actual {
                        Actual::Pass => {}
                        Actual::Violates { .. } => {
                            extra.stuck = Some(step);
                            break;
                        }
                        // Without an answer no line is to blame.
                        _ => {
                            step = 0;
                            break;
                        }
                    }
                }
                if step == 1 && extra.stuck.is_none() {
                    extra.stuck = Some(0);
                }
            }
            Actual::Pass if check.expect == Expect::Pass => {
                extra.idle_guards = guards::idle(file, result.distinct, run);
            }
            _ => {}
        }
    }
    let elapsed = started.elapsed();
    extra.growth = match (&check.model, &result.actual) {
        (Model::Flow(file, c), Actual::Budget(_)) => growth::find(file, *c, workers),
        _ => None,
    };
    report::item_of(check, result, extra, workers, elapsed, full_trace)
}
