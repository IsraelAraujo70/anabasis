//! Which field of a flow file grows, when a search of it did not end.
//!
//! The search that was stopped only knows that there were too many states. So a
//! small one asks, for a limit that doubles, whether some number passes it: a
//! field that needs many steps to get there is one that goes up again and again.

use std::path::Path;
use std::time::{Duration, Instant};

use super::runner::{Actual, Limits, run_text};
use crate::flow::{FlowFile, Growth};

/// A number that took this many steps to get where it is did not get there by
/// one large amount.
const STEPS: usize = 20;
const FIRST_LIMIT: i64 = 16;
const MAX_STATES: u64 = 200_000;
const MAX_MEMORY: u64 = 1 << 30;
const IN_ALL: Duration = Duration::from_secs(20);

pub fn find(file: &FlowFile, check: usize, workers: usize) -> Option<Growth> {
    let started = Instant::now();
    let mut limit = FIRST_LIMIT;
    while limit <= i64::from(i32::MAX) / 2 {
        let (tla, cfg) = file.numbers_within(check, limit)?;
        let limits = Limits {
            timeout: Some(IN_ALL.checked_sub(started.elapsed())?),
            max_states: Some(MAX_STATES),
            max_memory: Some(MAX_MEMORY),
            check_deadlock: false,
            workers,
        };
        let spec = file.tla_path();
        let result = run_text((&spec, &tla), (Path::new("growth.cfg"), &cfg), limits);
        let Actual::Violates { name, .. } = &result.actual else {
            return None;
        };
        if result.trace.len() > STEPS {
            return file.growth(&result.trace, name);
        }
        limit *= 2;
    }
    None
}
