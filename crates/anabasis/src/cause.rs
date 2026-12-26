//! Machine-readable cause of a result that did not pass, and per-phase wall-clock timings.
//!
//! A verdict (`Pass`/`Fail`/`Inconclusive`, and the suite statuses built from them) says
//! *what* happened; a [`Cause`] says *whose fault it is*, so a reader of `run`, `suite.json`,
//! `suite.md`, the replay, or `pr-proof` knows at a glance whether the product failed or the
//! environment did. Exit codes never depend on the cause.

use serde::{Deserialize, Serialize};

use crate::mysql_db;

/// Why a result did not pass.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[serde(rename_all = "snake_case")]
pub enum Cause {
    /// The product misbehaved: a proof assertion mismatched, or formal conformance failed.
    Product,
    /// The environment could not be brought up or stayed healthy: services, ports, health,
    /// fake providers, containers, database, a refused `up`, or a transport error mid-run.
    Environment,
    /// The spec itself is wrong or stale: a fixture or SQL the database rejected, an invalid
    /// projection, an undefined variable, a setup precondition that no longer holds.
    Spec,
    /// A limit was reached: the formal checker's bounds or the suite time budget.
    Limit,
}

impl Cause {
    pub fn as_str(self) -> &'static str {
        match self {
            Cause::Product => "product",
            Cause::Environment => "environment",
            Cause::Spec => "spec",
            Cause::Limit => "limit",
        }
    }

    /// Classifies an error chain: a database that answered with a syntax, data, or integrity
    /// error blames the spec; every other failure (connect, timeout, transport) the environment.
    pub fn of_error(err: &anyhow::Error) -> Cause {
        for cause in err.chain() {
            if let Some(blames_statement) = mysql_db::blames_statement(cause) {
                return match blames_statement {
                    true => Cause::Spec,
                    false => Cause::Environment,
                };
            }
            if let Some(pg) = cause.downcast_ref::<postgres::Error>()
                && let Some(db) = pg.as_db_error()
            {
                let code = db.code().code();
                // 22 data exception, 23 integrity violation, 42 syntax/undefined object.
                if ["22", "23", "42"]
                    .iter()
                    .any(|class| code.starts_with(class))
                {
                    return Cause::Spec;
                }
                return Cause::Environment;
            }
        }
        Cause::Environment
    }
}

/// Number of non-passing results per [`Cause`].
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct CauseCounts {
    #[serde(default)]
    pub product: usize,
    #[serde(default)]
    pub environment: usize,
    #[serde(default)]
    pub spec: usize,
    #[serde(default)]
    pub limit: usize,
}

impl CauseCounts {
    pub fn from_causes(causes: impl IntoIterator<Item = Cause>) -> Self {
        let mut counts = Self::default();
        for cause in causes {
            match cause {
                Cause::Product => counts.product += 1,
                Cause::Environment => counts.environment += 1,
                Cause::Spec => counts.spec += 1,
                Cause::Limit => counts.limit += 1,
            }
        }
        counts
    }

    pub fn is_empty(&self) -> bool {
        self.total() == 0
    }

    pub fn total(&self) -> usize {
        self.product + self.environment + self.spec + self.limit
    }

    /// `"2 product, 1 environment"`, skipping zero counts; empty when nothing failed.
    pub fn describe(&self) -> String {
        [
            (self.product, Cause::Product),
            (self.environment, Cause::Environment),
            (self.spec, Cause::Spec),
            (self.limit, Cause::Limit),
        ]
        .into_iter()
        .filter(|(n, _)| *n > 0)
        .map(|(n, c)| format!("{n} {}", c.as_str()))
        .collect::<Vec<_>>()
        .join(", ")
    }
}

/// Wall-clock milliseconds per phase of one run (or, summed, of a spec or a whole suite).
///
/// - `teardown`: `lifecycle.down` before and after the run, and stopping services/providers.
/// - `database`: database template check and clone, Redis flush.
/// - `startup`: containers, `build`, `reset`, fake providers, `up`, and health verification.
/// - `steps`: the spec's setup and proof steps, including fixtures and seeds.
/// - `probes`: formal observation probes captured during the run.
/// - `formal`: the formal conformance check itself.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct PhaseTimings {
    #[serde(default)]
    pub teardown_ms: u64,
    #[serde(default)]
    pub database_ms: u64,
    #[serde(default)]
    pub startup_ms: u64,
    #[serde(default)]
    pub steps_ms: u64,
    #[serde(default)]
    pub probes_ms: u64,
    #[serde(default)]
    pub formal_ms: u64,
    /// What `http_rate_limit` took of `steps_ms` and `probes_ms`. Not a phase of its own.
    #[serde(default, skip_serializing_if = "RateLimitWaits::is_none")]
    pub http_rate_limit: RateLimitWaits,
}

/// What was done, before a request, for the route to have room for it.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct RateLimitWaits {
    /// Times it waited.
    pub waits: u64,
    pub waited_ms: u64,
    /// Times it went on without the wait, because of `http_rate_limit.clear`.
    pub cleared: u64,
}

impl RateLimitWaits {
    fn is_none(&self) -> bool {
        *self == Self::default()
    }
}

impl PhaseTimings {
    pub fn add(&mut self, other: &PhaseTimings) {
        self.teardown_ms += other.teardown_ms;
        self.database_ms += other.database_ms;
        self.startup_ms += other.startup_ms;
        self.steps_ms += other.steps_ms;
        self.probes_ms += other.probes_ms;
        self.formal_ms += other.formal_ms;
        self.http_rate_limit.waits += other.http_rate_limit.waits;
        self.http_rate_limit.waited_ms += other.http_rate_limit.waited_ms;
        self.http_rate_limit.cleared += other.http_rate_limit.cleared;
    }

    pub fn total_ms(&self) -> u64 {
        self.teardown_ms
            + self.database_ms
            + self.startup_ms
            + self.steps_ms
            + self.probes_ms
            + self.formal_ms
    }
}

pub(crate) fn millis(d: std::time::Duration) -> u64 {
    u64::try_from(d.as_millis()).unwrap_or(u64::MAX)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn counts_describe_skips_zero_and_orders_by_cause() {
        let counts = CauseCounts::from_causes([
            Cause::Environment,
            Cause::Product,
            Cause::Environment,
            Cause::Limit,
        ]);
        assert_eq!(counts.total(), 4);
        assert_eq!(counts.describe(), "1 product, 2 environment, 1 limit");
        assert_eq!(CauseCounts::default().describe(), "");
    }

    #[test]
    fn plain_errors_blame_the_environment() {
        let err = anyhow::anyhow!("connection refused");
        assert_eq!(Cause::of_error(&err), Cause::Environment);
    }

    #[test]
    fn phases_add_and_total() {
        let mut a = PhaseTimings {
            startup_ms: 10,
            steps_ms: 5,
            ..Default::default()
        };
        let json = |phases: &PhaseTimings| serde_json::to_value(phases).unwrap();
        assert!(json(&a).get("http_rate_limit").is_none());
        a.add(&PhaseTimings {
            startup_ms: 1,
            formal_ms: 2,
            http_rate_limit: RateLimitWaits {
                waits: 1,
                waited_ms: 900,
                cleared: 4,
            },
            ..Default::default()
        });
        assert_eq!(json(&a)["http_rate_limit"]["cleared"], 4);
        assert_eq!((a.startup_ms, a.steps_ms, a.formal_ms), (11, 5, 2));
        assert_eq!(a.total_ms(), 18, "a wait is part of the steps");
    }
}
