//! Which `return refused()` of a flow file never happens.
//!
//! A guard that never refuses hides that the data are too loose to need it:
//! without it the design would be as green. Each one gets a rule that says that
//! it never happens. A search ends at the first that does, so all but the last
//! are short, and those left when a search finds nothing are the idle ones.

use super::runner::{Actual, RunResult};
use anabasis_flow::FlowFile;

/// States that these searches may take in all, and the design at most.
pub const MAX_STATES: u64 = 2_000_000;

/// The numbers of the guards that never refuse.
pub fn idle(file: &FlowFile, states: u64, run: impl Fn(&str) -> RunResult) -> Vec<usize> {
    let guards = file.guards();
    let unreachable = guards.iter().enumerate().filter(|(_, g)| g.is_none());
    let mut idle: Vec<usize> = unreachable.map(|(i, _)| i).collect();
    let mut left: Vec<(usize, &str)> = (guards.iter().enumerate())
        .filter_map(|(i, g)| g.map(|g| (i, g)))
        .collect();
    if states > MAX_STATES {
        return idle;
    }
    let mut spent = 0;
    while !left.is_empty() && spent <= MAX_STATES {
        let rules: Vec<_> = left.iter().map(|(_, rule)| *rule).collect();
        let result = run(&file.design_with(&rules));
        spent += result.distinct;
        match result.actual {
            Actual::Violates { name, .. } if rules.contains(&name.as_str()) => {
                left.retain(|(_, rule)| *rule != name);
            }
            Actual::Pass => {
                idle.extend(left.iter().map(|(i, _)| *i));
                break;
            }
            // No answer is not a warning.
            _ => break,
        }
    }
    idle
}
