//! Controls the order in which concurrent requests move in Postgres (`interleave:` of an
//! `http_concurrent` step), to find races on purpose and to repeat the same order later.
//!
//! [`PgProxy`] sits between the services and the database for the runs that ask for it, and only
//! delays messages, so every order it produces is one the service could meet by itself.
//! [`search`] repeats a run, each time from a clean environment, with one schedule after another.

mod burst;
mod proxy;
mod schedule;
mod wire;

use std::collections::{BTreeMap, BTreeSet};
use std::process::Command;
use std::sync::Arc;

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

use crate::cause::{Cause, PhaseTimings};
use crate::redact;
use crate::runner::{Outcome, RunResult};
use crate::spec::{HttpConcurrentStep, ReproductionSpec, Step};

pub use burst::{Burst, BurstReport};
pub use proxy::PgProxy;
pub use schedule::{Plan, Planner};

/// Most schedules one step may ask for.
pub const MAX_SCHEDULES: usize = 500;

/// `interleave:` of an `http_concurrent` step: either a search or one order to repeat.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct InterleaveSpec {
    /// How many schedules to try, each one in a clean run.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub schedules: Option<usize>,
    /// Shuffles the schedules that have the same number of switches.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seed: Option<u64>,
    /// Requests (from 1) in the order in which their database commands go.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub order: Option<Vec<usize>>,
    /// The schedule [`search`] chose for this run.
    #[serde(skip)]
    pub plan: Option<Plan>,
}

impl InterleaveSpec {
    pub fn validate(&self, requests: usize) -> Result<()> {
        match (self.schedules, &self.order) {
            (Some(n), None) if !(1..=MAX_SCHEDULES).contains(&n) => {
                bail!("interleave.schedules must be 1..={MAX_SCHEDULES}, got {n}")
            }
            (Some(_), None) => Ok(()),
            (None, Some(_)) if self.seed.is_some() => {
                bail!("interleave.seed only goes with interleave.schedules")
            }
            (None, Some(order)) if order.is_empty() => bail!("interleave.order cannot be empty"),
            (None, Some(order)) => match order.iter().find(|k| !(1..=requests).contains(*k)) {
                Some(k) => {
                    bail!("interleave.order names request {k}, and the step has 1..={requests}")
                }
                None => Ok(()),
            },
            _ => bail!("interleave needs exactly one of schedules or order"),
        }
    }

    pub(crate) fn plan(&self) -> Plan {
        match (&self.plan, &self.order) {
            (Some(plan), _) => plan.clone(),
            (None, Some(order)) => Plan::Follow(order.clone()),
            (None, None) => Plan::Switch {
                start: 1,
                switches: Vec::new(),
            },
        }
    }
}

/// What `interleave` did, in the result of a run.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct InterleaveSummary {
    /// Clean runs made, one per schedule.
    pub schedules: usize,
    /// How many different orders they gave.
    pub orders: usize,
    /// The bursts of the run this result describes: the one that failed, or else the last one.
    pub bursts: Vec<StepBurst>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct StepBurst {
    pub step: String,
    #[serde(flatten)]
    pub report: BurstReport,
}

impl InterleaveSummary {
    pub(crate) fn of(bursts: Vec<StepBurst>) -> Option<Self> {
        (!bursts.is_empty()).then_some(Self {
            schedules: 1,
            orders: 1,
            bursts,
        })
    }

    /// The first burst whose order was not controlled, and why.
    pub(crate) fn uncontrolled(&self) -> Option<(&str, &str)> {
        let mut bursts = self.bursts.iter();
        bursts.find_map(|b| Some((b.step.as_str(), b.report.uncontrolled.as_deref()?)))
    }

    /// The cause of a run that is inconclusive because of [`Self::uncontrolled`].
    pub(crate) fn cause(&self) -> Option<Cause> {
        self.bursts.iter().find_map(|b| b.report.cause)
    }

    /// The order of each burst, for a summary that does not say it yet.
    pub(crate) fn describe_orders(&self, summary: &str) -> String {
        let mut text = String::new();
        for StepBurst { step, report } in &self.bursts {
            let order = report.describe_order();
            if !summary.contains(&order) {
                text.push_str(&format!("; order of '{step}': {order}"));
                if let Some(why) = &report.uncontrolled {
                    text.push_str(&format!(" (not controlled: {why})"));
                }
            }
        }
        text
    }

    /// The SQL of the service and the errors of the database are not ours to show as they are.
    pub(crate) fn redact(&mut self, secrets: &[String]) {
        for StepBurst { report, .. } in &mut self.bursts {
            for text in report.background.iter_mut().chain(&mut report.uncontrolled) {
                *text = redact::text(text, secrets);
            }
        }
    }

    fn orders(&self) -> Vec<Vec<usize>> {
        self.bursts.iter().map(|b| b.report.order.clone()).collect()
    }
}

/// The steps with `interleave:`.
fn steps(spec: &ReproductionSpec) -> impl Iterator<Item = (&HttpConcurrentStep, &InterleaveSpec)> {
    spec.steps.iter().filter_map(|step| match step {
        Step::HttpConcurrent(s) => s.interleave.as_ref().map(|i| (s, i)),
        _ => None,
    })
}

pub(crate) fn is_used(spec: &ReproductionSpec) -> bool {
    steps(spec).next().is_some()
}

/// Asks for a search on every concurrent step of `spec` (`anabasis explore --interleave`).
pub(crate) fn request_search(spec: &mut ReproductionSpec, schedules: usize, seed: u64) {
    for step in &mut spec.steps {
        if let Step::HttpConcurrent(s) = step {
            s.interleave = Some(InterleaveSpec {
                schedules: Some(schedules),
                seed: Some(seed),
                ..InterleaveSpec::default()
            });
        }
    }
}

/// Writes on every concurrent step of `spec` the order it had in `summary`.
pub(crate) fn pin_orders(spec: &mut ReproductionSpec, summary: &InterleaveSummary) {
    for step in &mut spec.steps {
        if let Step::HttpConcurrent(s) = step
            && let Some(burst) = summary.bursts.iter().find(|b| b.step == s.name)
            && !burst.report.order.is_empty()
        {
            s.interleave = Some(InterleaveSpec {
                order: Some(burst.report.order.clone()),
                ..InterleaveSpec::default()
            });
        }
    }
}

/// Runs `spec` once per schedule until one fails, or once when it does not search.
pub(crate) fn search(
    spec: &ReproductionSpec,
    mut run: impl FnMut(&ReproductionSpec) -> Result<RunResult>,
) -> Result<RunResult> {
    let mut searches: BTreeMap<String, (usize, Planner)> = BTreeMap::new();
    for (step, interleave) in steps(spec) {
        if let Some(schedules) = interleave.schedules {
            let same = step.requests.windows(2).all(|pair| pair[0] == pair[1]);
            let seed = interleave.seed.unwrap_or(0);
            let planner = Planner::new(step.requests.len(), same, seed);
            searches.insert(step.name.clone(), (schedules, planner));
        }
    }
    if searches.is_empty() {
        return run(spec);
    }

    let mut spec = spec.clone();
    let mut done = 0;
    let mut seen: BTreeSet<Vec<Vec<usize>>> = BTreeSet::new();
    let mut last: BTreeMap<String, Vec<usize>> = BTreeMap::new();
    let mut inconclusive: Option<RunResult> = None;
    let mut latest: Option<RunResult> = None;
    let mut phases = PhaseTimings::default();
    let mut warnings: Vec<String> = Vec::new();
    loop {
        let mut something_new = false;
        for step in &mut spec.steps {
            if let Step::HttpConcurrent(s) = step
                && let Some(interleave) = &mut s.interleave
                && let Some((schedules, planner)) = searches.get_mut(&s.name)
                && done < *schedules
                && let Some(plan) = planner.next(last.get(&s.name).map_or(&[], Vec::as_slice))
            {
                interleave.plan = Some(plan);
                something_new = true;
            }
        }
        if !something_new {
            break;
        }
        done += 1;
        let mut result = run(&spec)?;
        phases.add(&result.phases);
        if let Some(why) = disturbance(&result) {
            // Most often a moment in which the machine was busy.
            warnings.push(format!("schedule {done} was tried twice: {why}"));
            result = run(&spec)?;
            phases.add(&result.phases);
        }
        warnings.extend(result.warning.take());
        result.phases = phases;
        result.warning = (!warnings.is_empty()).then(|| warnings.join("; "));
        if let Some(summary) = &mut result.interleave {
            seen.insert(summary.orders());
            for burst in &summary.bursts {
                last.insert(burst.step.clone(), burst.report.order.clone());
            }
            summary.schedules = done;
            summary.orders = seen.len();
        }
        match result.outcome {
            Outcome::Fail => return Ok(result),
            // What stops the first schedule stops all of them.
            Outcome::Inconclusive if done == 1 => return Ok(result),
            // A schedule that took the service down says more than one that was not controlled.
            Outcome::Inconclusive => {
                let known = inconclusive.as_ref().map(|r| r.cause);
                if known.is_none_or(|c| c != Some(Cause::Product))
                    && (known.is_none() || result.cause == Some(Cause::Product))
                {
                    inconclusive = Some(result);
                }
            }
            Outcome::Pass => latest = Some(result),
        }
    }
    let mut result = inconclusive
        .or(latest)
        .context("interleave: no schedule to run")?;
    if let Some(summary) = &mut result.interleave {
        summary.schedules = done;
        summary.orders = seen.len();
    }
    // What was counted when this result was made may not be all.
    result.phases = phases;
    result.warning = (!warnings.is_empty()).then(|| warnings.join("; "));
    let orders = seen.len();
    result.summary = match result.outcome {
        Outcome::Pass => format!(
            "{} ({done} schedules, {orders} different orders)",
            result.summary
        ),
        _ => format!(
            "{} (one of {done} schedules; none of them failed)",
            result.summary
        ),
    };
    Ok(result)
}

/// Why this run counts for nothing. A service that went down is another matter: that is the
/// product, and must not turn green on a second try.
fn disturbance(result: &RunResult) -> Option<&str> {
    if result.outcome != Outcome::Inconclusive || result.cause == Some(Cause::Product) {
        return None;
    }
    let mut bursts = result.interleave.iter().flat_map(|i| &i.bursts);
    let disturbed = bursts.find(|b| b.report.disturbed)?;
    disturbed.report.uncontrolled.as_deref()
}

/// Starts the proxy when `spec` needs it.
pub(crate) fn start(
    spec: &ReproductionSpec,
    database_url: Option<&str>,
) -> Result<Option<Arc<PgProxy>>> {
    if !is_used(spec) {
        return Ok(None);
    }
    let url = database_url.context("interleave needs a 'database' in anabasis.yaml")?;
    let config: postgres::Config = url.parse().context("invalid database address")?;
    let host = match config.get_hosts().first() {
        Some(postgres::config::Host::Tcp(host)) => host.clone(),
        _ => bail!("interleave needs a database that listens on TCP"),
    };
    let port = config.get_ports().first().copied().unwrap_or(5432);
    Ok(Some(Arc::new(PgProxy::start(&host, port)?)))
}

/// Points the services at the proxy: every variable of `cmd` that holds a Postgres URL with the
/// address of the database gets the address of the proxy.
pub(crate) fn redirect(proxy: Option<&Arc<PgProxy>>, cmd: &mut Command) {
    let Some(proxy) = proxy else {
        return;
    };
    let mut env: BTreeMap<String, Option<String>> =
        std::env::vars().map(|(k, v)| (k, Some(v))).collect();
    for (k, v) in cmd.get_envs() {
        let (k, v) = (k.to_string_lossy(), v.map(|v| v.to_string_lossy()));
        env.insert(k.into_owned(), v.map(|v| v.into_owned()));
    }
    for (k, v) in env {
        if let Some(url) = v.and_then(|v| proxy.redirect_url(&v)) {
            cmd.env(k, url);
        }
    }
}

/// The result of a run that a wrong setup of `interleave` stopped before its steps.
pub(crate) fn blame_spec(mut result: RunResult) -> RunResult {
    result.cause = Some(Cause::Spec);
    result
}

/// Says why a service did not start, when the proxy knows more than the service said.
pub(crate) fn explain(proxy: Option<&Arc<PgProxy>>, mut result: RunResult) -> RunResult {
    if proxy.is_some_and(|p| p.refused_tls()) {
        result.summary = format!("{}; {}", burst::TLS_REFUSED, result.summary);
        return blame_spec(result);
    }
    result
}

/// Fails when no service was pointed at the proxy.
pub(crate) fn check_redirected(proxy: Option<&Arc<PgProxy>>) -> Result<()> {
    if let Some(proxy) = proxy
        && !proxy.was_redirected()
    {
        bail!(
            "interleave: no environment variable of the services holds a postgres:// URL with the address of the database, {}; set one in services.<name>.env or slots.env",
            proxy.database()
        );
    }
    Ok(())
}
