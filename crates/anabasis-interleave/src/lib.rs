//! Controls the order in which concurrent requests move in the database (`interleave:` of an
//! `http_concurrent` step), to find races on purpose and to repeat the same order later.
//!
//! [`PgProxy`] sits between the services and the database for the runs that ask for it, and only
//! delays messages, so every order it produces is one the service could meet by itself.
//! The search that repeats a run with one schedule after another lives in `anabasis-runner`, which
//! owns what a run is: this crate depends on the specs and the config only.

pub(crate) use anabasis_core::{cause, config, redact, spec};

mod burst;
mod mysql;
pub mod mysql_db;
mod pg;
mod proxy;
pub mod schedule;
mod wire;

use std::collections::BTreeMap;
use std::process::Command;
use std::sync::Arc;

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

use crate::cause::Cause;
use crate::config::{DatabaseKind, ProjectConfig};
use crate::spec::{HttpConcurrentStep, ReproductionSpec, Step};

pub use anabasis_core::interleave::lacks;
pub use anabasis_core::interleave::{InterleaveSpec, MAX_SCHEDULES, Plan};
pub use burst::{Burst, BurstReport, tls_refused};
pub use proxy::PgProxy;
pub use schedule::{Planner, Reach};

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
    pub fn of(step: &str, reach: Reach) -> Self {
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
    pub fn note(&self, cover: Option<usize>) -> Option<String> {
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
    pub fn of(bursts: Vec<StepBurst>) -> Option<Self> {
        (!bursts.is_empty()).then_some(Self {
            schedules: 1,
            orders: 1,
            bursts,
            reach: Vec::new(),
        })
    }

    /// The first burst whose order was not controlled, and why.
    pub fn uncontrolled(&self) -> Option<(&str, &str)> {
        let mut bursts = self.bursts.iter();
        bursts.find_map(|b| Some((b.step.as_str(), b.report.uncontrolled.as_deref()?)))
    }

    /// The interruptions that an `order` asks for and that did not happen, with nothing that waited
    /// for a lock to explain it. An `order` interrupts a request when it moves to another one and
    /// asks for the first again later; if the request was already answered at that point there was
    /// nothing to interrupt, the requests ran one after the other, and a pass says little. Commands
    /// left over at the end of a stretch of the order are not that.
    pub fn unfollowed(&self, spec: &ReproductionSpec) -> Option<String> {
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
    pub fn cause(&self) -> Option<Cause> {
        self.bursts.iter().find_map(|b| b.report.cause)
    }

    /// The order of each burst, for a summary that does not say it yet.
    pub fn describe_orders(&self, summary: &str) -> String {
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
    pub fn redact(&mut self, secrets: &[String]) {
        for StepBurst { report, .. } in &mut self.bursts {
            for text in report.background.iter_mut().chain(&mut report.uncontrolled) {
                *text = redact::text(text, secrets);
            }
        }
    }

    pub fn orders(&self) -> Vec<Vec<usize>> {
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
pub fn steps(
    spec: &ReproductionSpec,
) -> impl Iterator<Item = (&HttpConcurrentStep, &InterleaveSpec)> {
    spec.steps.iter().filter_map(|step| match step {
        Step::HttpConcurrent(s) => s.interleave.as_ref().map(|i| (s, i)),
        _ => None,
    })
}

pub fn is_used(spec: &ReproductionSpec) -> bool {
    steps(spec).next().is_some()
}

/// Asks for a search on every concurrent step of `spec` (`anabasis explore --interleave`).
pub fn request_search(spec: &mut ReproductionSpec, schedules: usize, seed: u64) {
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
pub fn pin_orders(spec: &mut ReproductionSpec, summary: &InterleaveSummary) {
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

/// Starts the proxy when `spec` needs it.
pub fn start(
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
pub fn redirect(proxy: Option<&Arc<PgProxy>>, cmd: &mut Command) {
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
pub fn port_of(proxy: Option<&Arc<PgProxy>>, config: &ProjectConfig) -> Option<u16> {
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

/// Fails when no service was pointed at the proxy.
pub fn check_redirected(proxy: Option<&Arc<PgProxy>>) -> Result<()> {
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
#[path = "../../anabasis/tests/support/live_env.rs"]
pub(crate) mod live_env;
