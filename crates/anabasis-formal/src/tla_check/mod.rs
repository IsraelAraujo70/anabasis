//! `anabasis check`: model-checks TLA+ specs on the embedded checker and holds
//! each result against what the manifest expects of it.
//!
//! One model (`anabasis check Model.tla`) must hold. A manifest
//! (`anabasis check --manifest checks.yaml`) lists models that must hold and
//! models that must be violated by a named invariant: a model expected to be
//! violated that passes, or is violated by something else, has lost the
//! ability to catch its bug, and fails like any other mismatch.
//!
//! A flow file (`anabasis check flows/pay.ts`, experimental, see `anabasis_flow`)
//! is a design that must hold, and one check for each rule that a mutant breaks.
//!
//! Exit codes follow the other commands: `0` everything as expected, `1` a
//! result differs from the expectation, `2` a time or state limit stopped a
//! check (never read as a pass), `3` invalid input (manifest, spec, config).

mod growth;
mod guards;
mod manifest;
mod report;
mod reuse;
mod runner;
mod workers;

#[cfg(test)]
mod tests;

use std::cell::Cell;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Result, bail};

use anabasis_flow as flow;

pub use self::manifest::glob_match;
pub use self::manifest::{Check, Defaults, Entry, Expect, Manifest, Selection, Shard, select};
pub use self::report::{
    ActualView, CheckItem, CheckOutput, ItemStatus, serialize_redacted_json, write_outputs,
};
pub use self::reuse::{Reuse, remember_program};
use self::runner::run_closed;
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
    /// Where answers of earlier searches of flow files are kept (default: every search is made).
    pub reuse: Option<Arc<Reuse>>,
    /// Replaces `budget_min` with an exact duration (tests only need less than a minute).
    pub budget_override: Option<Duration>,
}

fn tighter(a: Option<u64>, b: Option<u64>) -> Option<u64> {
    match (a, b) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (a, b) => a.or(b),
    }
}

/// Runs every check of a manifest.
pub fn run_manifest(manifest: &Path, options: &CheckOptions) -> Result<CheckOutput> {
    let (_, checks) = Manifest::load(manifest)?;
    let label = manifest.to_string_lossy().into_owned();
    execute_selected(checks, "manifest", Some(label), options)
}

/// Runs what the selection keeps, and says so when it left something out.
fn execute_selected(
    checks: Vec<Check>,
    mode: &'static str,
    manifest: Option<String>,
    options: &CheckOptions,
) -> Result<CheckOutput> {
    let all = checks.len();
    let mut output = execute(select(checks, &options.selection)?, mode, manifest, options)?;
    output.out_of = (output.total < all).then_some(all);
    Ok(output)
}

/// Checks one model, which must hold, or every check of a flow file. `cfg`
/// defaults to `<spec>.cfg`. A flow file takes the names and the shard of the selection.
pub fn run_single(spec: &Path, cfg: Option<&Path>, options: &CheckOptions) -> Result<CheckOutput> {
    if spec.is_dir() {
        return run_flows_of(spec, cfg, options);
    }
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
    let chosen = &options.selection;
    if !(chosen.tags.is_empty() && chosen.exclude_tags.is_empty() && chosen.dirs.is_empty()) {
        bail!("--tag, --exclude-tag and --dir need --manifest");
    }
    if !is_flow && !(chosen.names.is_empty() && chosen.shard.is_none()) {
        bail!("--name and --shard need --manifest or a flow file (.ts): a .tla model is one check");
    }
    let cfg = cfg
        .map(Path::to_path_buf)
        .unwrap_or_else(|| spec.with_extension("cfg"));
    let checks = checks_of(spec, cfg, is_flow);
    // Nobody knows the names in a file that cannot be read, and why it cannot comes first.
    if matches!(checks[0].model, Model::Unreadable(_)) {
        return execute(checks, "single", None, options);
    }
    execute_selected(checks, "single", None, options)
}

/// Every flow file of a folder and of the folders in it, each with its own checks. A `.ts` that
/// only another one imports is a module of it, and is not checked alone.
fn run_flows_of(dir: &Path, cfg: Option<&Path>, options: &CheckOptions) -> Result<CheckOutput> {
    if cfg.is_some() || options.deadlock {
        bail!("--cfg and --deadlock are for a .tla model, not for a flow file");
    }
    let chosen = &options.selection;
    if !(chosen.tags.is_empty() && chosen.exclude_tags.is_empty() && chosen.dirs.is_empty()) {
        bail!("--tag, --exclude-tag and --dir need --manifest");
    }
    let mut checks = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for entry in flow::covers::entries(dir)? {
        if entry.kind != flow::covers::Kind::Flow {
            continue;
        }
        let name = flow::dist_name(&entry.file);
        if !seen.insert(name.clone()) {
            bail!("two flow files of '{}' are named '{name}'", dir.display());
        }
        let cfg = entry.file.with_extension("cfg");
        checks.extend(check_of(&entry.file, cfg, name).of_flow());
    }
    if checks.is_empty() {
        bail!("there is no flow file (.ts) in '{}'", dir.display());
    }
    if checks
        .iter()
        .any(|c| matches!(c.model, Model::Unreadable(_)))
    {
        return execute(checks, "single", None, options);
    }
    execute_selected(checks, "single", None, options)
}

/// The check of a model, or those of a flow file.
fn checks_of(spec: &Path, cfg: PathBuf, is_flow: bool) -> Vec<Check> {
    // `order` for `flows/order.ts` and for `flows/order/index.ts`, wherever it is checked from.
    let name = match is_flow {
        true => flow::dist_name(spec),
        false => spec
            .file_stem()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_else(|| "model".into()),
    };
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
pub fn run_flow_checks(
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
    let tasks = batch_tasks(&checks);
    let slots: Vec<Mutex<Option<CheckItem>>> = checks.iter().map(|_| Mutex::new(None)).collect();
    let next = AtomicUsize::new(0);
    let jobs = options.jobs.min(tasks.len()).max(1);
    let total = options.workers.unwrap_or_else(workers::cores);
    let pool = workers::Pool::new(total, jobs, tasks.len());

    std::thread::scope(|scope| {
        for _ in 0..jobs {
            scope.spawn(|| {
                loop {
                    let t = next.fetch_add(1, Ordering::SeqCst);
                    let Some(task) = tasks.get(t) else { break };
                    match task {
                        Task::One(i) => {
                            let check = &checks[*i];
                            let item = if deadline.is_some_and(|d| Instant::now() >= d) {
                                report::not_run(check)
                            } else {
                                let mine = pool.take(check.workers);
                                run_check(check, options, mine.count(), full_trace)
                            };
                            if options.progress {
                                eprintln!("{}", report::progress_line(&item));
                            }
                            *slots[*i].lock().expect("slot lock") = Some(item);
                        }
                        Task::MultiMutant(indices) => {
                            let items = if deadline.is_some_and(|d| Instant::now() >= d) {
                                indices
                                    .iter()
                                    .map(|i| report::not_run(&checks[*i]))
                                    .collect()
                            } else {
                                let mine = pool.take(checks[indices[0]].workers);
                                run_multi_mutant(
                                    &checks,
                                    indices,
                                    options,
                                    mine.count(),
                                    full_trace,
                                )
                            };
                            for (&i, item) in indices.iter().zip(items) {
                                if options.progress {
                                    eprintln!("{}", report::progress_line(&item));
                                }
                                *slots[i].lock().expect("slot lock") = Some(item);
                            }
                        }
                    }
                }
            });
        }
    });

    if let Some(reuse) = &options.reuse {
        reuse.tidy();
    }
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

enum Task {
    One(usize),
    /// Two or more selected checks of the same flow file & mutant differing only in target rule.
    MultiMutant(Vec<usize>),
}

fn batch_tasks(checks: &[Check]) -> Vec<Task> {
    let mut assigned = vec![false; checks.len()];
    let mut tasks = Vec::new();
    for i in 0..checks.len() {
        if assigned[i] {
            continue;
        }
        let Model::Flow(ref file, c) = checks[i].model else {
            assigned[i] = true;
            tasks.push(Task::One(i));
            continue;
        };
        let Some(mutant_id) = file.mutant_of(c) else {
            assigned[i] = true;
            tasks.push(Task::One(i));
            continue;
        };
        if !matches!(checks[i].expect, Expect::Violates(_)) {
            assigned[i] = true;
            tasks.push(Task::One(i));
            continue;
        }
        let mut group = vec![i];
        assigned[i] = true;
        for j in (i + 1)..checks.len() {
            if assigned[j] {
                continue;
            }
            let Model::Flow(ref other, cj) = checks[j].model else {
                continue;
            };
            if Arc::ptr_eq(file, other)
                && other.mutant_of(cj) == Some(mutant_id)
                && matches!(checks[j].expect, Expect::Violates(_))
                && checks[j].timeout == checks[i].timeout
                && checks[j].max_states == checks[i].max_states
                && checks[j].workers == checks[i].workers
            {
                assigned[j] = true;
                group.push(j);
            }
        }
        if group.len() >= 2 {
            tasks.push(Task::MultiMutant(group));
        } else {
            tasks.push(Task::One(i));
        }
    }
    tasks
}

fn flow_limits(
    check: &Check,
    file: &flow::FlowFile,
    options: &CheckOptions,
    workers: usize,
) -> Limits {
    let timeout = tighter(check.timeout.map(|t| t.as_secs()), options.timeout_s)
        .map(Duration::from_secs)
        .or(Some(Duration::from_secs(flow::TIMEOUT_S)));
    let max_states = tighter(check.max_states, options.max_states).or(Some(flow::MAX_STATES));
    let memory_mb =
        tighter(file.limits().memory_mb, options.max_memory_mb).unwrap_or(flow::MAX_MEMORY_MB);
    Limits {
        timeout,
        max_states,
        max_memory: Some(memory_mb.saturating_mul(1 << 20)),
        // A flow that ends is not a deadlock.
        check_deadlock: false,
        workers,
    }
}

/// Makes the searches of a check of a flow file, or finds their answers.
struct Asker<'a> {
    reuse: Option<&'a Reuse>,
    limits: Limits,
    counts: Cell<report::Searches>,
}

impl<'a> Asker<'a> {
    fn new(options: &'a CheckOptions, limits: Limits) -> Asker<'a> {
        Asker {
            reuse: options.reuse.as_deref(),
            limits,
            counts: Cell::default(),
        }
    }

    fn count(&self, reused: bool) {
        let mut counts = self.counts.get();
        counts.made += usize::from(!reused);
        counts.reused += usize::from(reused);
        self.counts.set(counts);
    }

    /// The searches since the last time.
    fn take_counts(&self) -> report::Searches {
        self.counts.take()
    }

    /// Asks for `cfg` when `spent` of the time of the check is gone. The question that is kept
    /// has all the time, as what is left is never the same.
    fn ask(&self, modules: Vec<(String, String)>, cfg: &str, spent: Duration) -> RunResult {
        let mut limits = self.limits;
        if let Some(all) = limits.timeout {
            limits.timeout = all.checked_sub(spent);
            if limits.timeout.is_none() {
                return RunResult::of(Actual::Budget(BudgetKind::Timeout));
            }
        }
        let search = |modules| run_closed(modules, cfg, limits, None);
        let (result, reused) = match self.reuse {
            None => (search(modules), false),
            Some(reuse) => {
                let given = modules.clone();
                reuse.answer(&modules, cfg, self.limits, || search(given))
            }
        };
        self.count(reused);
        result
    }
}

fn run_multi_mutant(
    checks: &[Check],
    indices: &[usize],
    options: &CheckOptions,
    workers: usize,
    full_trace: bool,
) -> Vec<CheckItem> {
    let first = &checks[indices[0]];
    let Model::Flow(ref file, c0) = first.model else {
        unreachable!("MultiMutant always holds Model::Flow checks");
    };
    let limits = flow_limits(first, file, options, workers);
    let rule_names: Vec<&str> = indices
        .iter()
        .map(|&idx| match &checks[idx].expect {
            Expect::Violates(name) => name.as_str(),
            Expect::Pass => unreachable!("MultiMutant only batches Expect::Violates"),
        })
        .collect();
    let combined_cfg = file.cfg_with_rules(c0, &rule_names);
    let watch = Arc::new(everystate::checker::Watch::multi_rule(
        rule_names.iter().map(|s| (*s).to_string()).collect(),
    ));
    let started = Instant::now();
    let asker = Asker::new(options, limits);
    // What each rule finds in it is not in its result, so it is always made.
    let shared = run_closed(file.modules(c0), &combined_cfg, limits, Some(watch.clone()));
    asker.count(false);
    // Those that each rule is told of: the one of them all, and its own.
    let mut searches = vec![asker.take_counts(); indices.len()];
    let search_elapsed = started.elapsed();
    let shared_failed = matches!(shared.actual, Actual::Error(_) | Actual::Invalid(_));

    let mut results: Vec<RunResult> = Vec::with_capacity(indices.len());
    for (slot, &rule) in rule_names.iter().enumerate() {
        let hit = watch
            .hit(slot)
            .filter(|h| limits.max_states.is_none_or(|max| h.distinct <= max));
        if let Some(hit) = hit {
            results.push(RunResult {
                actual: Actual::Violates {
                    kind: "invariant".into(),
                    name: rule.to_string(),
                },
                distinct: hit.distinct,
                generated: hit.generated,
                depth: hit.depth,
                trace: Vec::new(),
                trace_len_override: Some(hit.depth as usize),
            });
        } else if shared_failed {
            // An evaluation error on one rule must never hide another rule's real verdict.
            let Model::Flow(_, ck) = checks[indices[slot]].model else {
                unreachable!();
            };
            results.push(asker.ask(file.modules(ck), file.cfg(ck), Duration::ZERO));
            searches[slot].add(asker.take_counts());
        } else {
            results.push(shared.clone());
        }
    }

    let mut extras: Vec<report::Extra> = (0..indices.len())
        .map(|_| report::Extra::default())
        .collect();
    let run_control = |cfg: &str| asker.ask(file.modules(c0), cfg, search_elapsed);

    // Control check for mutant data: check all violated rules together in 1 pass; fall back
    // per-rule (each with its own remaining budget from `search_elapsed`) if any rule fails.
    let violated: Vec<usize> = results
        .iter()
        .enumerate()
        .filter_map(|(k, r)| matches!(r.actual, Actual::Violates { .. }).then_some(k))
        .collect();
    if !violated.is_empty() && file.control(c0).is_some() {
        let violated_rules: Vec<&str> = violated.iter().map(|&k| rule_names[k]).collect();
        if let Some(combined_control) = file.control_with_rules(c0, &violated_rules) {
            let ctrl = run_control(&combined_control);
            let of_all = asker.take_counts();
            for &k in &violated {
                searches[k].add(of_all);
            }
            if ctrl.actual == Actual::Pass {
                for &k in &violated {
                    extras[k].control = Some(ctrl.clone());
                }
            } else {
                for &k in &violated {
                    let Model::Flow(_, ck) = checks[indices[k]].model else {
                        unreachable!();
                    };
                    let ctrl = file.control(ck).map(run_control);
                    // When control returns an Error without a trace of its own, `item_of` sets
                    // `Unexpected` and falls back to the mutant's trace; materialize it for this
                    // rare case so the user never gets `trace: None` with `trace_len > 0`.
                    if ctrl
                        .as_ref()
                        .is_some_and(|c| matches!(c.actual, Actual::Error(_)) && c.trace.is_empty())
                        && results[k].trace.is_empty()
                    {
                        let single = asker.ask(file.modules(ck), file.cfg(ck), Duration::ZERO);
                        if matches!(single.actual, Actual::Violates { .. }) {
                            results[k] = single;
                        }
                    }
                    extras[k].control = ctrl;
                    searches[k].add(asker.take_counts());
                }
            }
        }
    }

    let any_budget = results
        .iter()
        .any(|r| matches!(r.actual, Actual::Budget(_)));
    let shared_growth = if any_budget {
        growth::find(file, c0, workers)
    } else {
        None
    };
    if shared_growth.is_some() {
        for (r, extra) in results.iter().zip(&mut extras) {
            if matches!(r.actual, Actual::Budget(_)) {
                extra.growth = shared_growth.clone();
            }
        }
    }

    let elapsed = started.elapsed();
    indices
        .iter()
        .zip(results)
        .zip(extras)
        .zip(searches)
        .map(|(((&idx, result), extra), searches)| {
            let item = report::item_of(&checks[idx], result, extra, workers, elapsed, full_trace);
            item.with_searches(searches)
        })
        .collect()
}

fn run_check(check: &Check, options: &CheckOptions, workers: usize, full_trace: bool) -> CheckItem {
    let limits = Limits {
        timeout: tighter(check.timeout.map(|t| t.as_secs()), options.timeout_s)
            .map(Duration::from_secs),
        max_states: tighter(check.max_states, options.max_states),
        max_memory: options.max_memory_mb.map(|mb| mb.saturating_mul(1 << 20)),
        check_deadlock: check.deadlock || options.deadlock,
        workers,
    };
    let limits = match &check.model {
        Model::Flow(file, _) => flow_limits(check, file, options, workers),
        _ => limits,
    };
    let asker = Asker::new(options, limits);
    let started = Instant::now();
    let result = match &check.model {
        Model::Files => run_model(&check.spec, &check.cfg, limits),
        Model::Unreadable(why) => RunResult::of(Actual::Invalid(why.clone())),
        Model::Flow(file, c) => asker.ask(file.modules(*c), file.cfg(*c), Duration::ZERO),
    };
    let mut extra = report::Extra::default();
    if let Model::Flow(file, c) = &check.model {
        // The time of a check is for all that it asks.
        let run = |cfg: &str| asker.ask(file.modules(*c), cfg, started.elapsed());
        if matches!(result.actual, Actual::Pass | Actual::Violates { .. }) {
            extra.expects = file.expects(*c).map(run);
        }
        let wrong = extra.expects.as_ref().map(|e| &e.actual);
        match &result.actual {
            // What an `expect` finds says more than where the scenario stops.
            _ if matches!(wrong, Some(Actual::Violates { .. })) => {}
            Actual::Violates { name, .. } if matches!(&check.expect, Expect::Violates(want) if want == name) =>
            {
                extra.control = file.control(*c).map(run);
            }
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
        .with_searches(asker.take_counts())
}
