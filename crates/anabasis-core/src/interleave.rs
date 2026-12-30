//! What the `interleave:` of an `http_concurrent` step says, as the spec is read.

use anyhow::{Result, bail};
use serde::{Deserialize, Serialize};

use crate::config::{DatabaseKind, ProjectConfig};

/// What the burst is asked to do.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub enum Plan {
    /// Release the commands in this order, one request number per command.
    Follow(Vec<usize>),
    /// Run `start` until it ends, then the others. Each switch hands over to another request before
    /// the command of that position (counted from 0 in the whole burst).
    Switch {
        start: usize,
        switches: Vec<(usize, usize)>,
    },
}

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
    /// The schedule `search` chose for this run.
    #[serde(skip)]
    pub plan: Option<Plan>,
    /// The search ends once every single switch was tried, and goes on to no pair of them.
    #[serde(skip)]
    pub only_single: bool,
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

    pub fn plan(&self) -> Plan {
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

/// Whether `config` leaves out what ordering the commands takes.
pub fn lacks(config: &ProjectConfig) -> Option<&'static str> {
    let database = config.database.as_ref()?;
    let lacks_admin = database.kind == DatabaseKind::Mysql && database.admin_url.is_none();
    lacks_admin.then_some(crate::mysql_url::NEEDS_ADMIN)
}
