//! Controls the order in which concurrent requests move in the database (`interleave:` of an
//! `http_concurrent` step), to find races on purpose and to repeat the same order later.
//!
//! [`PgProxy`] sits between the services and the database for the runs that ask for it, and only
//! delays messages, so every order it produces is one the service could meet by itself.
//! [`search`] repeats a run, each time from a clean environment, with one schedule after another.

mod burst;
mod mysql;
mod pg;
mod proxy;
mod schedule;
mod wire;

use std::collections::{BTreeMap, BTreeSet};
use std::process::Command;
use std::sync::Arc;

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

use crate::cause::{Cause, PhaseTimings};
use crate::config::{DatabaseKind, ProjectConfig};
use crate::mysql_db;
use crate::redact;
use crate::runner::{Outcome, RunResult};
use crate::spec::{HttpConcurrentStep, ReproductionSpec, Step};

pub use burst::{Burst, BurstReport};
pub use proxy::PgProxy;
pub use schedule::{Plan, Planner, Reach};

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
    /// The search ends once every single switch was tried, and goes on to no pair of them.
    #[serde(skip)]
    pub(crate) only_single: bool,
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
    /// For each step that searches, how many of its single switches were tried.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub reach: Vec<StepReach>,
}

/// How far the search of one step went. A single switch stops a request before one of its
/// commands and lets another request run to its end: most races need only that.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct StepReach {
    pub step: String,
    /// Single switches tried.
    pub switches_tried: usize,
    /// Single switches there are. At least this many when `total_at_least` is set: some request
    /// has not run first yet, and its switches are not counted.
    pub switches_total: usize,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub total_at_least: bool,
}

impl StepReach {
    fn of(step: &str, reach: Reach) -> Self {
        Self {
            step: step.to_string(),
            switches_tried: reach.tried,
            switches_total: reach.total,
            total_at_least: !reach.exact,
        }
    }

    /// Every single switch was tried.
    pub fn complete(&self) -> bool {
        !self.total_at_least && self.switches_tried == self.switches_total
    }

    /// What a search that did not try them all leaves unsaid, and what to do about it.
    /// `cover` is how many schedules it takes to try them all, when that is known.
    fn note(&self, cover: Option<usize>) -> Option<String> {
        if self.complete() {
            return None;
        }
        let (tried, total) = (self.switches_tried, self.switches_total);
        let tried_of = match (self.total_at_least, tried) {
            (true, 0) => "no single switch was tried (not every request has run first yet)".into(),
            (true, _) => format!(
                "only {tried} of at least {total} single switches were tried (not every request has run first yet)"
            ),
            (false, _) => format!("only {tried} of {total} single switches were tried"),
        };
        let what_to_do = match cover {
            Some(n) if n <= MAX_SCHEDULES => {
                format!(
                    "raise schedules to {n} or more to try them all, or change seed to try others"
                )
            }
            Some(_) => format!(
                "they take more than {MAX_SCHEDULES} schedules, which is the most there is, so change seed to try others"
            ),
            None => "raise schedules to try more, or change seed to try others".into(),
        };
        Some(format!(
            "'{}': {tried_of}, so a race at a command that was never switched was not looked for; {what_to_do}",
            self.step
        ))
    }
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
            reach: Vec::new(),
        })
    }

    /// The first burst whose order was not controlled, and why.
    pub(crate) fn uncontrolled(&self) -> Option<(&str, &str)> {
        let mut bursts = self.bursts.iter();
        bursts.find_map(|b| Some((b.step.as_str(), b.report.uncontrolled.as_deref()?)))
    }

    /// The interruptions that an `order` asks for and that did not happen, with nothing that waited
    /// for a lock to explain it. An `order` interrupts a request when it moves to another one and
    /// asks for the first again later; if the request was already answered at that point there was
    /// nothing to interrupt, the requests ran one after the other, and a pass says little. Commands
    /// left over at the end of a stretch of the order are not that.
    pub(crate) fn unfollowed(&self, spec: &ReproductionSpec) -> Option<String> {
        let notes: Vec<String> = self
            .bursts
            .iter()
            .filter(|b| b.report.lock_waits == 0)
            .filter_map(|b| {
                let (_, interleave) = steps(spec).find(|(s, _)| s.name == b.step)?;
                let asked = interleave.order.as_deref()?;
                let missed = missed_interruptions(asked, &b.report.before_answer);
                let clauses: Vec<String> = missed
                    .into_iter()
                    .map(|(k, after, answered)| {
                        format!(
                            "the order interrupts request {k} after its command {after}, but it was answered after {answered}"
                        )
                    })
                    .collect();
                (!clauses.is_empty()).then(|| {
                    format!(
                        "'{}': {}, so the requests may have run one after the other and this pass may have tested nothing; search again with schedules and write down the new order",
                        b.step,
                        clauses.join("; ")
                    )
                })
            })
            .collect();
        (!notes.is_empty()).then(|| notes.join("; "))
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

/// For each request that `order` interrupts (moves to another one and asks for it again later),
/// the first such point at which it was already answered: the request, the commands asked for up to
/// there, and how many it was answered after. `before_answer` has one entry per request, or none.
fn missed_interruptions(order: &[usize], before_answer: &[usize]) -> Vec<(usize, usize, usize)> {
    let mut asked: BTreeMap<usize, usize> = BTreeMap::new();
    let mut missed: Vec<(usize, usize, usize)> = Vec::new();
    for (i, k) in order.iter().enumerate() {
        let count = asked.entry(*k).or_default();
        *count += 1;
        let leaves = order.get(i + 1).is_some_and(|next| next != k);
        if leaves
            && order[i + 1..].contains(k)
            && let Some(answered) = before_answer.get(k - 1)
            && answered <= count
            && !missed.iter().any(|(m, ..)| m == k)
        {
            missed.push((*k, *count, *answered));
        }
    }
    missed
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
///
/// `run` is told whether it has to start a new environment. The first schedule always does: the
/// others are planned from what the service sends there, and an `order` was written down there.
/// `kept` says whether the services of the last run are still up. If so, the first schedule is
/// repeated on them, and only a service that sends the same commands again is used for the rest: one
/// that remembers something would not be stopped where the plan says.
pub(crate) fn search(
    spec: &ReproductionSpec,
    kept: impl Fn() -> bool,
    mut run: impl FnMut(&ReproductionSpec, bool) -> Result<RunResult>,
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
        return run(spec, is_used(spec));
    }
    let more_than_one = searches.values().any(|(schedules, _)| *schedules > 1);

    let mut spec = spec.clone();
    let mut done = 0;
    let mut seen: BTreeSet<Vec<Vec<usize>>> = BTreeSet::new();
    // The order of the last run of each step, and how many commands of each request went before it
    // was answered.
    let mut last: BTreeMap<String, (Vec<usize>, Vec<usize>)> = BTreeMap::new();
    let mut inconclusive: Option<RunResult> = None;
    let mut latest: Option<RunResult> = None;
    let mut phases = PhaseTimings::default();
    let mut warnings: Vec<String> = Vec::new();
    let mut fresh = true;
    let mut compared = false;
    loop {
        // The first schedule once more, to compare.
        let again = done == 1 && !compared && more_than_one && kept();
        compared |= done == 1;
        let mut something_new = again;
        for step in spec.steps.iter_mut().filter(|_| !again) {
            if let Step::HttpConcurrent(s) = step
                && let Some(interleave) = &mut s.interleave
                && let Some((schedules, planner)) = searches.get_mut(&s.name)
                && done < *schedules
                && !(interleave.only_single && planner.reach().complete())
                && let (order, answered) = last.get(&s.name).cloned().unwrap_or_default()
                && let Some(plan) = planner.next(&order, &answered)
            {
                interleave.plan = Some(plan);
                something_new = true;
            }
        }
        if !something_new {
            break;
        }
        done += usize::from(!again);
        let mut result = run(&spec, fresh && !again)?;
        phases.add(&result.phases);
        if let Some(why) = disturbance(&result) {
            // Most often a moment in which the machine was busy.
            warnings.push(format!("schedule {done} was tried twice: {why}"));
            result = run(&spec, fresh && !again)?;
            phases.add(&result.phases);
        }
        // A step with `order` says the same at every schedule: once is enough.
        if let Some(note) = result.warning.take()
            && !warnings.contains(&note)
        {
            warnings.push(note);
        }
        result.phases = phases;
        result.warning = (!warnings.is_empty()).then(|| warnings.join("; "));
        if let Some(summary) = &mut result.interleave {
            let sent: BTreeMap<_, _> = summary
                .bursts
                .iter()
                .map(|burst| {
                    let report = &burst.report;
                    let sent = (report.order.clone(), report.before_answer.clone());
                    (burst.step.clone(), sent)
                })
                .collect();
            if again {
                fresh = !result.reused_environment || sent != last;
                if fresh && result.reused_environment {
                    warnings.push(
                        "every schedule started its own environment: a service kept from the first \
                         one did not send the same commands again, so it remembers something"
                            .into(),
                    );
                    result.warning = Some(warnings.join("; "));
                }
            } else {
                seen.insert(summary.orders());
                last.extend(sent);
            }
            summary.schedules = done;
            summary.orders = seen.len();
            summary.reach = reach_of(&searches);
        }
        match result.outcome {
            Outcome::Fail => return Ok(result),
            // What stops the first schedule stops all of them.
            Outcome::Inconclusive if done == 1 && !again => return Ok(result),
            // A schedule that took the service down says more than one that was not controlled.
            Outcome::Inconclusive => {
                // No other schedule can go on where this one stopped.
                let is_over = result.summary.contains(mysql_db::KEPT_CONNECTION);
                let known = inconclusive.as_ref().map(|r| r.cause);
                if known.is_none_or(|c| c != Some(Cause::Product))
                    && (known.is_none() || result.cause == Some(Cause::Product))
                {
                    inconclusive = Some(result);
                }
                if is_over {
                    break;
                }
            }
            // The repeat of the first schedule only compares.
            Outcome::Pass if again => {}
            Outcome::Pass => latest = Some(result),
        }
    }
    let mut result = inconclusive
        .or(latest)
        .context("interleave: no schedule to run")?;
    if let Some(summary) = &mut result.interleave {
        summary.schedules = done;
        summary.orders = seen.len();
        summary.reach = reach_of(&searches);
    }
    // A green that did not try every single switch says so, in both places a reader looks.
    let mut left_out: Vec<String> = Vec::new();
    if result.outcome == Outcome::Pass {
        left_out = searches
            .iter()
            .filter_map(|(step, (_, planner))| {
                StepReach::of(step, planner.reach()).note(planner.schedules_to_cover())
            })
            .collect();
        warnings.extend(left_out.iter().cloned());
    }
    // What was counted when this result was made may not be all.
    result.phases = phases;
    result.warning = (!warnings.is_empty()).then(|| warnings.join("; "));
    let orders = seen.len();
    result.summary = match result.outcome {
        Outcome::Pass if !left_out.is_empty() => format!(
            "{} ({done} schedules, {orders} different orders; {})",
            result.summary,
            left_out.join("; ")
        ),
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

/// How far each searching step got.
fn reach_of(searches: &BTreeMap<String, (usize, Planner)>) -> Vec<StepReach> {
    searches
        .iter()
        .map(|(step, (_, planner))| StepReach::of(step, planner.reach()))
        .collect()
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
    admin_url: Option<String>,
) -> Result<Option<Arc<PgProxy>>> {
    if !is_used(spec) {
        return Ok(None);
    }
    let url = database_url.context("interleave needs a 'database' in anabasis.yaml")?;
    if mysql_db::is_mysql(url) {
        let address = mysql_db::parse_url(url).context("invalid database address")?;
        let (host, port) = (address.get_ip_or_hostname(), address.get_tcp_port());
        let admin = admin_url.context(mysql_db::NEEDS_ADMIN)?;
        // It says now what the administrator may not see, and not in the middle of the search.
        check_admin(&admin)?;
        let proxy = PgProxy::start_for(DatabaseKind::Mysql, &host, port, Some(admin))?;
        return Ok(Some(Arc::new(proxy)));
    }
    let config: postgres::Config = url.parse().context("invalid database address")?;
    let host = match config.get_hosts().first() {
        Some(postgres::config::Host::Tcp(host)) => host.clone(),
        _ => bail!("interleave needs a database that listens on TCP"),
    };
    let port = config.get_ports().first().copied().unwrap_or(5432);
    Ok(Some(Arc::new(PgProxy::start(&host, port)?)))
}

/// Whether this user of a MySQL sees who waits for a lock, or what it lacks.
fn check_admin(admin_url: &str) -> Result<()> {
    mysql::Locks::connect(admin_url).map(drop)
}

/// Points the services at the proxy: every variable of `cmd` that holds a URL with the address of the
/// database gets the address of the proxy. `{{interleave.port}}` has it already.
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
    for arg in cmd.get_args() {
        proxy.note_port_in(&arg.to_string_lossy());
    }
    for (k, v) in env {
        let Some(v) = v else {
            continue;
        };
        proxy.note_port_in(&v);
        if let Some(url) = proxy.redirect_url(&v) {
            cmd.env(k, url);
        }
    }
}

/// What `{{interleave.port}}` is: the port of the proxy, or of the database when there is none.
pub(crate) fn port_of(proxy: Option<&Arc<PgProxy>>, config: &ProjectConfig) -> Option<u16> {
    let database = config.database.as_ref()?;
    let in_url = || match (&database.url, database.kind) {
        (None, _) => None,
        (Some(url), DatabaseKind::Mysql) => Some(mysql_db::parse_url(url).ok()?.get_tcp_port()),
        (Some(url), DatabaseKind::Postgres) => {
            let url: postgres::Config = url.parse().ok()?;
            Some(url.get_ports().first().copied().unwrap_or(5432))
        }
    };
    proxy.map(|p| p.port()).or(database.port).or_else(in_url)
}

/// Whether `config` leaves out what ordering the commands takes.
pub(crate) fn lacks(config: &ProjectConfig) -> Option<&'static str> {
    let database = config.database.as_ref()?;
    let lacks_admin = database.kind == DatabaseKind::Mysql && database.admin_url.is_none();
    lacks_admin.then_some(mysql_db::NEEDS_ADMIN)
}

/// The result of a run that a wrong setup of `interleave` stopped before its steps.
pub(crate) fn blame_spec(mut result: RunResult) -> RunResult {
    result.cause = Some(Cause::Spec);
    result
}

/// Says why a service did not start, when the proxy knows more than the service said.
pub(crate) fn explain(proxy: Option<&Arc<PgProxy>>, mut result: RunResult) -> RunResult {
    if let Some(proxy) = proxy.filter(|p| p.refused_tls()) {
        result.summary = format!("{}; {}", burst::tls_refused(proxy.kind()), result.summary);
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
            "interleave: the order would not be controlled, because no environment variable of the services holds {{{{interleave.port}}}} or a {}:// URL with the address of the database, {}; set one in services.<name>.env or slots.env",
            match proxy.kind() {
                DatabaseKind::Postgres => "postgres",
                DatabaseKind::Mysql => "mysql",
            },
            proxy.database()
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::schedule::{Choice, Chooser, Standing};
    use super::*;

    /// A spec with one `http_concurrent` step per entry: its name, the paths of its requests and
    /// `schedules`.
    fn spec(steps: &[(&str, &[&str], usize)]) -> ReproductionSpec {
        let mut yaml = String::from("id: reach\ntitle: Reach\nsource: unit test\nsteps:\n");
        for (name, paths, schedules) in steps {
            yaml.push_str(&format!(
                "  - type: http_concurrent\n    name: {name}\n    interleave: {{ schedules: {schedules} }}\n    requests:\n"
            ));
            for path in *paths {
                yaml.push_str(&format!(
                    "      - {{ service: api, method: POST, path: {path} }}\n"
                ));
            }
            yaml.push_str("    expect:\n      status: { one_of: [201] }\n");
        }
        ReproductionSpec::parse_str(&yaml).expect("spec")
    }

    /// The order in which `plan` releases the commands of requests with these many commands.
    fn released(plan: Plan, commands: &[usize]) -> Vec<usize> {
        let mut left = commands.to_vec();
        let mut chooser = Chooser::new(plan);
        let mut order = Vec::new();
        loop {
            let standing: Vec<Standing> = left
                .iter()
                .map(|n| {
                    if *n > 0 {
                        Standing::Ready
                    } else {
                        Standing::Finished
                    }
                })
                .collect();
            let Choice::Release(k) = chooser.choose(&standing) else {
                return order;
            };
            left[k - 1] -= 1;
            order.push(k);
        }
    }

    fn burst_report(order: Vec<usize>, before_answer: Vec<usize>) -> BurstReport {
        BurstReport {
            order,
            before_answer,
            connections: 2,
            together: 2,
            lock_waits: 0,
            unmatched: 0,
            background: Vec::new(),
            uncontrolled: None,
            cause: None,
            disturbed: false,
        }
    }

    fn result(outcome: Outcome, bursts: Vec<StepBurst>) -> RunResult {
        RunResult {
            spec_id: "reach".into(),
            outcome,
            summary: "all steps as expected".into(),
            evidence_dir: PathBuf::new(),
            steps_dir: PathBuf::new(),
            steps_file: PathBuf::new(),
            duration_ms: 0,
            cause: None,
            phases: PhaseTimings::default(),
            warning: None,
            reused_environment: false,
            proofs: BTreeMap::new(),
            forged_ip: false,
            formal: None,
            replay: None,
            interleave: InterleaveSummary::of(bursts),
            formal_report: None,
            observations: Vec::new(),
            secrets: Vec::new(),
        }
    }

    /// Searches `spec`, whose steps have requests with `commands` database commands each. The run
    /// number `fails_at` (from 1) is a `Fail`, when there is one.
    fn searched(
        spec: &ReproductionSpec,
        commands: &[(&str, &[usize])],
        fails_at: Option<usize>,
    ) -> RunResult {
        searched_after(spec, commands, &[], fails_at, None)
    }

    /// The same, when the requests of a step were answered after `answered` of their commands.
    fn searched_after(
        spec: &ReproductionSpec,
        commands: &[(&str, &[usize])],
        answered: &[(&str, &[usize])],
        fails_at: Option<usize>,
        warning: Option<&str>,
    ) -> RunResult {
        let mut runs = 0;
        search(
            spec,
            || false,
            |spec, _| {
                runs += 1;
                let bursts = super::steps(spec)
                    .map(|(step, interleave)| {
                        let commands = commands.iter().find(|(name, _)| *name == step.name);
                        let order = released(interleave.plan(), commands.expect("step").1);
                        let before_answer =
                            match answered.iter().find(|(name, _)| *name == step.name) {
                                Some((_, n)) => n.to_vec(),
                                None => (1..=step.requests.len())
                                    .map(|k| order.iter().filter(|o| **o == k).count())
                                    .collect(),
                            };
                        StepBurst {
                            step: step.name.clone(),
                            report: burst_report(order, before_answer),
                        }
                    })
                    .collect();
                let outcome = if fails_at == Some(runs) {
                    Outcome::Fail
                } else {
                    Outcome::Pass
                };
                let mut result = result(outcome, bursts);
                result.warning = warning.map(str::to_string);
                Ok(result)
            },
        )
        .expect("search")
    }

    fn reach(result: &RunResult) -> Vec<(String, usize, usize, bool)> {
        let summary = result.interleave.as_ref().expect("interleave");
        let steps = summary.reach.iter();
        steps
            .map(|r| {
                (
                    r.step.clone(),
                    r.switches_tried,
                    r.switches_total,
                    r.total_at_least,
                )
            })
            .collect()
    }

    #[test]
    fn a_search_that_tried_every_single_switch_has_no_warning() {
        let spec = spec(&[("both", &["/a", "/a"], 10)]);
        let out = searched(&spec, &[("both", &[4, 4])], None);
        assert_eq!(out.outcome, Outcome::Pass);
        assert_eq!(out.warning, None);
        assert!(
            out.summary
                .starts_with("all steps as expected (10 schedules, "),
            "{}",
            out.summary
        );
        assert!(!out.summary.contains("single switch"), "{}", out.summary);
        assert_eq!(reach(&out), [("both".to_string(), 3, 3, false)]);
    }

    #[test]
    fn a_pass_that_stopped_early_says_how_many_single_switches_it_tried() {
        let spec = spec(&[("both", &["/a", "/a"], 6)]);
        let out = searched(&spec, &[("both", &[20, 20])], None);
        assert_eq!(out.outcome, Outcome::Pass);
        assert_eq!(reach(&out), [("both".to_string(), 5, 19, false)]);
        let note = "'both': only 5 of 19 single switches were tried, so a race at a command that was never switched was not looked for; raise schedules to 20 or more to try them all, or change seed to try others";
        assert_eq!(out.warning.as_deref(), Some(note));
        assert_eq!(
            out.summary,
            format!("all steps as expected (6 schedules, 6 different orders; {note})")
        );
    }

    #[test]
    fn the_total_is_at_least_what_is_known_while_a_request_has_not_run_first() {
        let spec = spec(&[("both", &["/a", "/b"], 3)]);
        let out = searched(&spec, &[("both", &[10, 5])], None);
        assert_eq!(reach(&out), [("both".to_string(), 2, 9, true)]);
        let warning = out.warning.expect("warning");
        assert!(
            warning.contains("only 2 of at least 9 single switches"),
            "{warning}"
        );
        assert!(warning.contains("raise schedules to try more"), "{warning}");
        assert!(!warning.contains("raise schedules to 1"), "{warning}");
    }

    #[test]
    fn more_switches_than_schedules_can_hold_leave_only_the_seed() {
        let spec = spec(&[("both", &["/a", "/a"], 6)]);
        let out = searched(&spec, &[("both", &[700, 700])], None);
        let warning = out.warning.expect("warning");
        assert!(
            warning.contains("only 5 of 699 single switches"),
            "{warning}"
        );
        assert!(warning.contains("change seed"), "{warning}");
        assert!(!warning.contains("raise schedules to 7"), "{warning}");
    }

    #[test]
    fn each_step_has_its_numbers_and_the_warning_names_the_one_left_out() {
        let spec = spec(&[("short", &["/a", "/a"], 6), ("long", &["/b", "/b"], 6)]);
        let commands: &[(&str, &[usize])] = &[("short", &[3, 3]), ("long", &[20, 20])];
        let out = searched(&spec, commands, None);
        let mut steps = reach(&out);
        steps.sort();
        assert_eq!(
            steps,
            [
                ("long".to_string(), 5, 19, false),
                ("short".to_string(), 2, 2, false)
            ]
        );
        let warning = out.warning.expect("warning");
        assert!(warning.contains("'long': only 5 of 19"), "{warning}");
        assert!(!warning.contains("short"), "{warning}");
    }

    #[test]
    fn commands_sent_after_the_answer_are_not_single_switches() {
        let spec = spec(&[("both", &["/a", "/a"], 6)]);
        // 55 commands in the burst, 32 of them before the answer.
        let commands: &[(&str, &[usize])] = &[("both", &[55, 55])];
        let out = searched_after(&spec, commands, &[("both", &[32, 32])], None, None);
        assert_eq!(reach(&out), [("both".to_string(), 5, 31, false)]);
        let warning = out.warning.expect("warning");
        assert!(
            warning.contains("only 5 of 31 single switches"),
            "{warning}"
        );
        // The ones after the answer are tried as well, so covering all takes all of them.
        assert!(
            warning.contains("raise schedules to 55 or more"),
            "{warning}"
        );
        assert!(!warning.contains("54"), "{warning}");

        // The budget that covers what is before the answer has nothing to say.
        let spec = spec_with_budget(4);
        let commands: &[(&str, &[usize])] = &[("both", &[10, 10])];
        let out = searched_after(&spec, commands, &[("both", &[4, 4])], None, None);
        assert_eq!(reach(&out), [("both".to_string(), 3, 3, false)]);
        assert_eq!(out.warning, None);
    }

    fn spec_with_budget(schedules: usize) -> ReproductionSpec {
        spec(&[("both", &["/a", "/a"], schedules)])
    }

    /// A spec whose only step repeats `order`.
    fn spec_with_order(order: &[usize]) -> ReproductionSpec {
        let order: Vec<String> = order.iter().map(usize::to_string).collect();
        let yaml = format!(
            "id: reach\ntitle: Reach\nsource: unit test\nsteps:\n  - type: http_concurrent\n    name: both\n    interleave: {{ order: [{}] }}\n    requests:\n      - {{ service: api, method: POST, path: /a }}\n      - {{ service: api, method: POST, path: /a }}\n    expect:\n      status: {{ one_of: [201] }}\n",
            order.join(", ")
        );
        ReproductionSpec::parse_str(&yaml).expect("spec")
    }

    /// `1` repeated `a` times, then `2` `b` times, and so on: `[(1, 28), (2, 60), (1, 20)]`.
    fn stretches(stretches: &[(usize, usize)]) -> Vec<usize> {
        let stretch = |(k, n): &(usize, usize)| vec![*k; *n];
        stretches.iter().flat_map(stretch).collect()
    }

    fn unfollowed(
        asked: &[usize],
        got: &[usize],
        answered: &[usize],
        locks: usize,
    ) -> Option<String> {
        let spec = spec_with_order(asked);
        let report = BurstReport {
            lock_waits: locks,
            unmatched: asked.len() - got.len(),
            ..burst_report(got.to_vec(), answered.to_vec())
        };
        let burst = StepBurst {
            step: "both".to_string(),
            report,
        };
        InterleaveSummary::of(vec![burst])
            .expect("summary")
            .unfollowed(&spec)
    }

    #[test]
    fn left_over_commands_at_the_end_of_a_stretch_are_no_warning() {
        // Asked for 1 x28, 2 x60, 1 x20; it went 1 x28, 2 x32, 1 x6: request 1 was interrupted
        // where the order asked, and request 2 only had 32 commands.
        let asked = stretches(&[(1, 28), (2, 60), (1, 20)]);
        let got = stretches(&[(1, 28), (2, 32), (1, 6)]);
        assert_eq!(asked.len() - got.len(), 42);
        assert_eq!(unfollowed(&asked, &got, &[34, 32], 0), None);
    }

    #[test]
    fn an_interruption_of_a_request_that_was_already_answered_is_a_warning() {
        // 1 x51, 2 x40, 1 x10: request 1 was answered after 32 commands, so it was not interrupted.
        let asked = stretches(&[(1, 51), (2, 40), (1, 10)]);
        let got = stretches(&[(1, 32), (2, 30)]);
        let note = unfollowed(&asked, &got, &[32, 30], 0).expect("warning");
        assert_eq!(
            note,
            "'both': the order interrupts request 1 after its command 51, but it was answered after 32, so the requests may have run one after the other and this pass may have tested nothing; search again with schedules and write down the new order"
        );
        // A command that waited for a lock explains why the order was not followed.
        assert_eq!(unfollowed(&asked, &got, &[32, 30], 1), None);
        // An order that goes back and forth: the first interruption of a request that did not
        // happen is named, not the ones before it that did (request 1 was answered after 5).
        let asked = stretches(&[(1, 3), (2, 3), (1, 3), (2, 3), (1, 3)]);
        let got = stretches(&[(1, 3), (2, 3), (1, 2)]);
        let note = unfollowed(&asked, &got, &[5, 6], 0).expect("warning");
        assert!(
            note.contains("interrupts request 1 after its command 6, but it was answered after 5"),
            "{note}"
        );
        assert!(!note.contains("request 2"), "{note}");
        // Nothing to know when the answers were not seen, or when no request comes back.
        assert_eq!(unfollowed(&asked, &got, &[], 0), None);
        let once = stretches(&[(1, 10), (2, 10)]);
        assert_eq!(
            unfollowed(&once, &stretches(&[(1, 4), (2, 4)]), &[4, 4], 0),
            None
        );
    }

    #[test]
    fn a_warning_that_every_schedule_repeats_is_said_once() {
        // A spec with a step that repeats an `order` and another that searches.
        let spec = spec(&[("both", &["/a", "/a"], 5)]);
        let note = "'fixed': the order interrupts request 1 after its command 51";
        let out = searched_after(&spec, &[("both", &[3, 3])], &[], None, Some(note));
        assert!(out.interleave.is_some_and(|i| i.schedules > 2));
        assert_eq!(out.warning.as_deref(), Some(note));
    }

    #[test]
    fn a_failure_is_a_failure_with_no_warning_about_the_search() {
        let spec = spec(&[("both", &["/a", "/a"], 6)]);
        let out = searched(&spec, &[("both", &[20, 20])], Some(3));
        assert_eq!(out.outcome, Outcome::Fail);
        assert_eq!(out.warning, None);
        assert_eq!(reach(&out), [("both".to_string(), 2, 19, false)]);
    }

    #[test]
    fn an_old_report_without_reach_still_reads() {
        let old = r#"{"schedules":2,"orders":2,"bursts":[]}"#;
        let summary: InterleaveSummary = serde_json::from_str(old).expect("old report");
        assert!(summary.reach.is_empty());
        let json = serde_json::to_string(&summary).expect("json");
        assert!(!json.contains("reach"), "{json}");
    }
}
