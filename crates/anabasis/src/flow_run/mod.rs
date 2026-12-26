//! `anabasis run flows/pay.ts` (experimental): makes each `scenario` and `regression` of a flow
//! file against the running service.
//!
//! The path that was possible in the model is the one that runs. First the model is asked
//! whether it is, and what the design answers to each call. Then the calls are sent, and after
//! each step the service is read where the file says (`readFrom`) and held to the `expect`, the
//! `until` and every `never`. A scenario of which nothing was read is never green.

mod plan;
mod report;
#[cfg(test)]
mod tests;

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, bail};

use crate::cause::Cause;
use crate::config::DatabaseKind;
use crate::explore::ExploreSession;
use crate::flow::{self, FlowFile, look::Seen};
use crate::lifecycle::{RunOnceOptions, Workbench, create_unique_dir, utc_timestamp};
use crate::runner::{Outcome, RunResult};
use crate::spec::Step;
use crate::tla_check::{self, Actual, ItemStatus, Limits};

pub use self::report::{
    Call, ClaimRun, Evidence, FlowRun, Kind, Order, Place, RuleRun, ScenarioRule, ScenarioRun,
    Status, StepRun,
};

/// Orders of the requests of a `together` to try in Postgres, when nobody says how many.
const ORDERS: usize = 20;
/// Seconds that an `until` waits, when nobody says how many.
pub const DEFAULT_UNTIL_S: u64 = 30;

#[derive(Debug, Clone, Copy)]
pub struct FlowRunOptions<'a> {
    pub sha: Option<&'a str>,
    pub out: Option<&'a Path>,
    /// Only the scenarios with these names, as `check` has them; `*` matches any text.
    pub names: &'a [String],
    /// How many times to make a scenario with a `together`: each time in another order when
    /// Postgres can be ordered, and in whatever order they arrive otherwise.
    pub tries: Option<usize>,
    pub until_s: u64,
}

/// Runs the scenarios of a flow file, one after the other.
pub fn run_flow(
    workbench: &Workbench,
    path: &Path,
    options: &FlowRunOptions<'_>,
) -> Result<FlowRun> {
    if options.tries == Some(0) {
        bail!("--tries must be at least 1");
    }
    if options.until_s == 0 {
        bail!("--until-s must be at least 1");
    }
    if options.sha.is_some() && workbench.repo.is_none() {
        bail!("'anabasis run --sha' requires Level 2 configuration with 'repo' (or --repo)");
    }
    let label = path.to_string_lossy().into_owned();
    let file = Arc::new(FlowFile::load(path, &label)?);
    let stem = (path.file_stem().and_then(|s| s.to_str())).context("the file has no name")?;
    let plan = plan::Plan::new(workbench, file.clone(), path, stem)?;
    let chosen: Vec<usize> = (0..file.scenarios())
        .filter(|i| {
            let name = format!("{stem}.{}", file.scenario_name(*i));
            options.names.is_empty()
                || (options.names.iter()).any(|n| tla_check::glob_match(n, &name))
        })
        .collect();
    if chosen.is_empty() {
        match options.names.is_empty() {
            true => {
                bail!("'{label}' has no `scenario` nor `regression`, so there is nothing to run")
            }
            false => bail!("--name matches no scenario of '{label}'"),
        }
    }
    for i in &chosen {
        plan.validate(workbench, *i)?;
    }
    let out = match options.out {
        Some(dir) => {
            std::fs::create_dir_all(dir)
                .with_context(|| format!("failed to create '{}'", dir.display()))?;
            crate::lifecycle::absolutize_path(dir)?
        }
        None => create_unique_dir(
            &workbench.evidence_root(),
            &format!("flow-{}-{stem}", utc_timestamp()),
        )?,
    };

    let design = ask_model(path, stem, &file, &chosen)?;
    let sha = match &workbench.repo {
        Some(_) => Some(workbench.resolve_sha(options.sha.unwrap_or("HEAD"))?),
        None => None,
    };
    let mut session = None;
    let mut scenarios = Vec::new();
    for i in chosen {
        let mut run = plan.blank(i);
        run.warnings.extend(design[&i].warning.clone());
        if let Some((status, cause, why)) = design[&i].stops.clone().or_else(|| plan.cannot_run(i))
        {
            run.stop(status, cause, why);
        } else {
            let session = session
                .get_or_insert_with(|| ExploreSession::start(workbench, sha.as_deref(), None));
            match &session.startup_err {
                Some(why) => run.stop(Status::Inconclusive, Some(Cause::Environment), why.clone()),
                None => {
                    let runner = Runner {
                        workbench,
                        session,
                        sha: sha.as_deref(),
                        out: &out,
                        options,
                        plan: &plan,
                    };
                    runner.scenario(i, &design[&i].answers, &mut run)?;
                }
            }
        }
        eprint!("{}", run.render());
        scenarios.push(run);
    }
    drop(session);
    let done = FlowRun::new(&file, label, sha, &out, scenarios);
    done.write(&out)?;
    eprint!("{}", done.render_rules());
    Ok(done)
}

/// What the model says of a scenario before it runs.
#[derive(Default)]
struct Design {
    /// Why it does not run at all.
    stops: Option<(Status, Option<Cause>, String)>,
    warning: Option<String>,
    /// For each step with calls, every way in which the design may answer them. `None` when
    /// the search stopped at a limit.
    answers: Option<BTreeMap<usize, BTreeSet<Vec<bool>>>>,
}

fn ask_model(
    path: &Path,
    stem: &str,
    file: &Arc<FlowFile>,
    chosen: &[usize],
) -> Result<BTreeMap<usize, Design>> {
    let names = chosen.iter().map(|i| file.scenario_name(*i));
    let names: Vec<String> = names.map(|name| format!("{stem}.{name}")).collect();
    let checked = tla_check::run_flow_checks(file, path, stem, &names)?;
    let mut all = BTreeMap::new();
    for (i, item) in chosen.iter().zip(checked) {
        let mut design = Design::default();
        match item.status {
            ItemStatus::Ok => design.answers = answers(file, *i),
            ItemStatus::Budget | ItemStatus::NotRun => {
                design.warning = Some(format!(
                    "the model was not searched to its end ({}), so nobody knows that the design \
                     can follow this path",
                    item.message
                ));
            }
            ItemStatus::Unexpected | ItemStatus::Invalid => {
                let why = format!(
                    "the design itself does not follow this path, so it was not run: {}. \
                     `anabasis check {}` tells how",
                    item.message,
                    path.display()
                );
                design.stops = Some((Status::Invalid, Some(Cause::Spec), why));
            }
        }
        if design.stops.is_none() && design.answers.is_none() && design.warning.is_none() {
            design.warning = Some(
                "what the design answers to each call could not be told, so a call that the \
                 service accepts or refuses by mistake is only seen in what it changes"
                    .into(),
            );
        }
        all.insert(*i, design);
    }
    Ok(all)
}

/// Every way in which the design may answer the calls of scenario `i`: the checker is asked for
/// one that is not known yet until there is none.
fn answers(file: &FlowFile, i: usize) -> Option<BTreeMap<usize, BTreeSet<Vec<bool>>>> {
    const MOST: usize = 200;
    let limits = Limits {
        timeout: Some(Duration::from_secs(60)),
        max_states: Some(2_000_000),
        max_memory: Some(flow::MAX_MEMORY_MB << 20),
        check_deadlock: false,
        workers: 1,
    };
    let mut known: BTreeMap<usize, BTreeSet<Vec<bool>>> = BTreeMap::new();
    for _ in 0..MOST {
        let (modules, cfg) = file.answers(i, &known);
        let result = tla_check::run_text(modules, cfg, limits);
        match result.actual {
            Actual::Pass => return Some(known),
            Actual::Violates { .. } => {
                let last = result.trace.last()?;
                let (step, said) = file.read_answers(i, &last.state.0)?;
                if !known.entry(step).or_default().insert(said) {
                    return None;
                }
            }
            _ => return None,
        }
    }
    None
}

struct Runner<'a> {
    workbench: &'a Workbench,
    session: &'a ExploreSession,
    sha: Option<&'a str>,
    out: &'a Path,
    options: &'a FlowRunOptions<'a>,
    plan: &'a plan::Plan,
}

type Known = Option<BTreeMap<usize, BTreeSet<Vec<bool>>>>;

impl Runner<'_> {
    fn scenario(&self, i: usize, known: &Known, run: &mut ScenarioRun) -> Result<()> {
        let within = Duration::from_secs(self.options.until_s);
        let (spec, of_step) = self.plan.spec(i, known.as_ref(), within);
        let name = run.name.clone();
        let orders = (spec.steps.iter()).any(|s| matches!(s, Step::HttpConcurrent(_)));
        let holds = (spec.steps.iter()).any(|s| matches!(s, Step::Send(s) if s.acts.len() > 1));
        let speaks = spec.requires.stand_ins.iter().any(|s| s.holds);
        if !orders && !holds {
            let result = self.once(&spec, &name)?;
            run.fill(self.plan, i, &of_step, &result, self.out)?;
            return Ok(());
        }
        let config = &self.workbench.config;
        let can_order = config.database.is_some() && config.database_kind() != DatabaseKind::Mysql;
        let mut why = match config.database_kind() {
            DatabaseKind::Mysql => {
                "the database is MySQL, and requests are ordered only in Postgres"
            }
            DatabaseKind::Postgres => {
                "there is no `database` in anabasis.yaml, so nothing orders the requests"
            }
        };
        let not_controlled;
        if holds {
            why = match speaks {
                true => {
                    "the scenario answers for a provider, and requests that it holds cannot be \
                     ordered in the database"
                }
                false => {
                    "only requests can be ordered in the database, and not a `sql` or a `command`"
                }
            };
        } else if can_order {
            let mut ordered = spec.clone();
            let orders = self.options.tries.unwrap_or(ORDERS);
            crate::interleave::request_search(&mut ordered, orders, 0);
            for step in &mut ordered.steps {
                if let Step::HttpConcurrent(s) = step
                    && let Some(interleave) = &mut s.interleave
                {
                    interleave.only_single = true;
                }
            }
            let result = self.once(&ordered, &name)?;
            match nothing_to_order(&result) {
                None => {
                    run.fill(self.plan, i, &of_step, &result, self.out)?;
                    run.order = result.interleave.as_ref().map(Order::controlled);
                    return Ok(());
                }
                Some(reason) => {
                    not_controlled = reason;
                    why = &not_controlled;
                }
            }
        }
        let tries = self.options.tries.unwrap_or(1);
        for k in 1..=tries {
            let first = holds || !can_order;
            let dir = match (tries, !first) {
                (1, false) => name.clone(),
                _ => format!("{name}/by-chance-{k}"),
            };
            let result = self.once(&spec, &dir)?;
            let passed = result.outcome == Outcome::Pass;
            if k == tries || !passed {
                run.fill(self.plan, i, &of_step, &result, self.out)?;
                run.order = Some(Order::Chance {
                    times: k,
                    why: why.to_string(),
                });
                return Ok(());
            }
        }
        unreachable!("there is at least one try")
    }

    fn once(&self, spec: &crate::spec::ReproductionSpec, dir: &str) -> Result<RunResult> {
        let dir = self.out.join(dir);
        self.workbench.run_once(
            spec,
            RunOnceOptions {
                sha: self.options.sha.and(self.sha),
                out_dir: Some(&dir),
                skip_formal: true,
                service_logs: true,
                ..self.session.run_options()
            },
        )
    }
}

/// Why the order of the requests was not in our hands, when something in the service or in the
/// configuration makes it so: then they run in the order that they arrive.
fn nothing_to_order(result: &RunResult) -> Option<String> {
    if result.outcome != Outcome::Inconclusive || result.cause != Some(Cause::Spec) {
        return None;
    }
    match result.interleave.as_ref().and_then(|i| i.uncontrolled()) {
        Some((_, why)) => Some(why.to_string()),
        // The environment did not start with the proxy, and nothing began.
        None => (!report::began(&result.steps_file).ok()?).then(|| result.summary.clone()),
    }
}

/// What a look saw, from its line of evidence.
fn seen_in(line: &serde_json::Value) -> Option<Seen> {
    serde_json::from_value(line["received"]["seen"].clone()).ok()
}
