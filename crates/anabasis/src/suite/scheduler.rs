//! Parallel worker queue, retry-once classification, and budget enforcement for `anabasis run <DIR>`.

use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use crate::cause::{Cause, PhaseTimings};
use crate::formal::FormalReport;
use crate::redact;
use crate::runner::{FormalSummary, Outcome, RunResult};

use super::discovery::LoadedSpec;
use super::report::SuiteItem;

/// Final verdict of one reproduction spec in a suite run (Contract Section 6.2).
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
pub enum SuiteStatus {
    Pass,
    /// Failed on both attempts.
    Fail,
    /// Failed on the first attempt and passed on retry.
    Flaky,
    /// Environment/setup error or unconfirmed single failure paired with inconclusive.
    Inconclusive,
    /// Time budget (`--budget-min`) expired before the spec started.
    NotRun,
}

impl SuiteStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            SuiteStatus::Pass => "Pass",
            SuiteStatus::Fail => "Fail",
            SuiteStatus::Flaky => "Flaky",
            SuiteStatus::Inconclusive => "Inconclusive",
            SuiteStatus::NotRun => "NotRun",
        }
    }
}

/// Result of one execution attempt of a spec inside the suite queue.
#[derive(Debug, Clone)]
pub struct Attempt {
    pub outcome: Outcome,
    pub summary: String,
    pub evidence_dir: Option<PathBuf>,
    pub steps_file: Option<PathBuf>,
    pub replay_html: Option<PathBuf>,
    pub formal: Option<FormalSummary>,
    pub formal_report: Option<FormalReport>,
    /// Why this attempt did not pass (`None` for `Pass`).
    pub cause: Option<Cause>,
    pub phases: PhaseTimings,
    pub warning: Option<String>,
    /// The attempt ran in an environment kept from a previous spec (`lifecycle.reuse_environment`).
    pub reused_environment: bool,
}

impl Attempt {
    pub fn from_run_result(res: RunResult) -> Self {
        Self {
            outcome: res.outcome,
            summary: res.summary,
            evidence_dir: Some(res.evidence_dir),
            steps_file: Some(res.steps_file),
            replay_html: res.replay,
            formal: res.formal,
            formal_report: res.formal_report,
            cause: res.cause,
            phases: res.phases,
            warning: res.warning,
            reused_environment: res.reused_environment,
        }
    }

    /// An attempt that never produced a run: the environment (containers, slot, evidence
    /// directory, startup) failed before the spec could execute.
    pub fn inconclusive(summary: impl Into<String>) -> Self {
        Self {
            outcome: Outcome::Inconclusive,
            summary: redact::text(&summary.into(), &[]),
            evidence_dir: None,
            steps_file: None,
            replay_html: None,
            formal: None,
            formal_report: None,
            cause: Some(Cause::Environment),
            phases: PhaseTimings::default(),
            warning: None,
            reused_environment: false,
        }
    }
}

/// Combines 0, 1, or 2 execution attempts into the Contract Section 6.2 suite verdict:
/// - `[]` -> `NotRun`
/// - `[Pass]` -> `Pass` (no retry)
/// - `[Fail, Fail]` -> `Fail` (cites attempt 1)
/// - `[Fail, Pass]` -> `Flaky` (cites attempt 0, the failure)
/// - `[Inconclusive, Inconclusive]` -> `Inconclusive` (cites attempt 1)
/// - `[Fail, Inconclusive]` -> `Inconclusive` (cites attempt 0, the failure)
/// - `[Inconclusive, Fail]` -> `Inconclusive` (cites attempt 1, the failure)
/// - `[Inconclusive, Pass]` -> `Pass` with `retried_after_inconclusive = true` and warning,
///   unless the inconclusive attempt blamed the product (a request took the service down, a
///   setup step got a 5xx): that is `Flaky` (cites attempt 0) like `[Fail, Pass]`, because a
///   product bug that shows once must not turn green on the second try
///
/// A failing first attempt that ran in a *reused* environment is repeated in a brand-new one
/// (the second attempt); a `Flaky` verdict then says the failure is either intermittent
/// behavior or state left behind by another spec, and how to rule the latter out.
pub fn classify_attempts(
    attempts: &[Attempt],
) -> (SuiteStatus, String, Option<usize>, bool, Option<String>) {
    let from_outcome = |o: Outcome| match o {
        Outcome::Pass => SuiteStatus::Pass,
        Outcome::Fail => SuiteStatus::Fail,
        Outcome::Inconclusive => SuiteStatus::Inconclusive,
    };

    let (first, second) = match attempts {
        [] => return (SuiteStatus::NotRun, String::new(), None, false, None),
        [only] => {
            return (
                from_outcome(only.outcome),
                only.summary.clone(),
                Some(0),
                false,
                None,
            );
        }
        [a, .., b] => (a, b),
    };

    match (first.outcome, second.outcome) {
        (Outcome::Fail, Outcome::Fail) | (Outcome::Inconclusive, Outcome::Inconclusive) => (
            from_outcome(second.outcome),
            second.summary.clone(),
            Some(1),
            false,
            None,
        ),
        (Outcome::Inconclusive, Outcome::Pass) if first.cause != Some(Cause::Product) => (
            SuiteStatus::Pass,
            second.summary.clone(),
            Some(1),
            true,
            Some(format!(
                "retried_after_inconclusive: first attempt was inconclusive: {}",
                first.summary
            )),
        ),
        (Outcome::Inconclusive | Outcome::Fail, Outcome::Pass) => {
            let what = if first.outcome == Outcome::Fail {
                "failed"
            } else {
                "was inconclusive because the product misbehaved"
            };
            let summary = if first.reused_environment {
                format!(
                    "{what} on first attempt in a reused environment and passed in a fresh one: \
                     either the behavior is intermittent, or state left behind by another spec \
                     inside the service caused it (if so, set `requires.fresh_environment: true` \
                     on this spec). First failure: {}",
                    first.summary
                )
            } else {
                format!(
                    "{what} on first attempt and passed on retry. First failure: {}",
                    first.summary
                )
            };
            (SuiteStatus::Flaky, summary, Some(0), false, None)
        }
        (Outcome::Fail, Outcome::Inconclusive) => (
            SuiteStatus::Inconclusive,
            format!(
                "failed on first attempt ({}) and retry was inconclusive: {}",
                first.summary, second.summary
            ),
            Some(0),
            false,
            None,
        ),
        (Outcome::Inconclusive, Outcome::Fail) => (
            SuiteStatus::Inconclusive,
            format!(
                "first attempt was inconclusive ({}) and retry failed: {}",
                first.summary, second.summary
            ),
            Some(1),
            false,
            None,
        ),
        // Passing specs are not retried; if a caller passes two attempts starting with Pass,
        // preserve the second outcome cleanly.
        (Outcome::Pass, _) => (
            from_outcome(second.outcome),
            second.summary.clone(),
            Some(1),
            false,
            None,
        ),
    }
}

/// Executes `specs` concurrently across `parallel` worker threads using a shared queue.
///
/// - Passing specs execute once; failing/inconclusive specs retry once.
/// - Once `budget` elapses, no new spec starts and remaining specs are recorded as `NotRun`.
/// - Results are always returned in the exact original order of `specs`.
pub fn execute_queue<F>(
    specs: &[LoadedSpec],
    parallel: usize,
    budget: Option<Duration>,
    run_attempt: F,
) -> Vec<SuiteItem>
where
    F: Fn(&LoadedSpec) -> Attempt + Sync,
{
    execute_queue_with_state(
        specs,
        parallel,
        budget,
        || (),
        |_, loaded| run_attempt(loaded),
    )
}

/// Like [`execute_queue`], giving each worker thread its own RAII state created once
/// via `init_worker` and dropped when the worker exits (used for `scope: suite` containers).
pub fn execute_queue_with_state<S, Init, F>(
    specs: &[LoadedSpec],
    parallel: usize,
    budget: Option<Duration>,
    init_worker: Init,
    run_attempt: F,
) -> Vec<SuiteItem>
where
    Init: Fn() -> S + Sync,
    F: Fn(&mut S, &LoadedSpec) -> Attempt + Sync,
{
    execute_queue_ordered(
        specs,
        None,
        parallel,
        budget,
        init_worker,
        |state, loaded, _| run_attempt(state, loaded),
    )
}

/// Like [`execute_queue_with_state`], starting specs in `order` (indexes into `specs`; every
/// index exactly once) instead of file order. The returned items are always in `specs` order.
/// The suite uses it to run specs that share an environment back to back. `run_attempt`
/// also learns whether this is the repeat of a failed first attempt, which a reusing suite
/// runs in a brand-new environment.
pub fn execute_queue_ordered<S, Init, F>(
    specs: &[LoadedSpec],
    order: Option<&[usize]>,
    parallel: usize,
    budget: Option<Duration>,
    init_worker: Init,
    run_attempt: F,
) -> Vec<SuiteItem>
where
    Init: Fn() -> S + Sync,
    F: Fn(&mut S, &LoadedSpec, bool) -> Attempt + Sync,
{
    let suite_start = Instant::now();
    let queue: Mutex<VecDeque<usize>> = Mutex::new(match order {
        Some(order) => order.iter().copied().collect(),
        None => (0..specs.len()).collect(),
    });
    let results: Mutex<Vec<Option<SuiteItem>>> = Mutex::new(vec![None; specs.len()]);
    let workers = parallel.max(1).min(specs.len().max(1));

    std::thread::scope(|scope| {
        for _ in 0..workers {
            scope.spawn(|| {
                let mut worker_state = init_worker();
                loop {
                    let next_idx = {
                        let mut q = queue.lock().unwrap_or_else(|e| e.into_inner());
                        q.pop_front()
                    };
                    let Some(idx) = next_idx else {
                        return;
                    };

                    let loaded = &specs[idx];
                    let t0 = Instant::now();
                    let mut attempts = Vec::new();
                    if budget.is_none_or(|limit| suite_start.elapsed() < limit) {
                        attempts.push(run_attempt(&mut worker_state, loaded, false));
                        if attempts[0].outcome != Outcome::Pass {
                            attempts.push(run_attempt(&mut worker_state, loaded, true));
                        }
                    }

                    let (status, summary, cited, retried_after_inconclusive, warning) =
                        classify_attempts(&attempts);
                    let cited_attempt = cited.and_then(|n| attempts.get(n));

                    let evidence = cited_attempt
                        .and_then(|a| a.steps_file.clone().or_else(|| a.evidence_dir.clone()));
                    let attempt_evidence_dir = cited_attempt.and_then(|a| a.evidence_dir.clone());
                    let attempt_replay_html = cited_attempt.and_then(|a| a.replay_html.clone());
                    let formal = cited_attempt.and_then(|a| a.formal.clone());
                    let attempt_formal_report = cited_attempt.and_then(|a| a.formal_report.clone());
                    let cause = match status {
                        SuiteStatus::Pass => None,
                        // The time budget ran out before the spec started.
                        SuiteStatus::NotRun => Some(Cause::Limit),
                        SuiteStatus::Fail | SuiteStatus::Flaky => Some(
                            cited_attempt
                                .and_then(|a| a.cause)
                                .unwrap_or(Cause::Product),
                        ),
                        SuiteStatus::Inconclusive => Some(
                            cited_attempt
                                .and_then(|a| a.cause)
                                .unwrap_or(Cause::Environment),
                        ),
                    };
                    let mut phases = PhaseTimings::default();
                    for attempt in &attempts {
                        phases.add(&attempt.phases);
                    }
                    let warning = match (warning, cited_attempt.and_then(|a| a.warning.clone())) {
                        (Some(a), Some(b)) => Some(format!("{a}; {b}")),
                        (a, b) => a.or(b),
                    };

                    let item = SuiteItem {
                        id: loaded.id.clone(),
                        title: loaded.spec.title.clone(),
                        tags: loaded.spec.tags.clone(),
                        file: loaded.file.clone(),
                        status,
                        summary,
                        evidence,
                        replay: None,
                        failed_step: None,
                        forged_ip: loaded.spec.requires.forge_origin_ip,
                        retried_after_inconclusive,
                        warning,
                        formal,
                        cause,
                        phases,
                        attempts: attempts.len(),
                        duration_ms: u64::try_from(t0.elapsed().as_millis()).unwrap_or(u64::MAX),
                        attempt_evidence_dir,
                        attempt_replay_html,
                        attempt_formal_report,
                    }
                    .redacted();

                    let mut slots = results.lock().unwrap_or_else(|e| e.into_inner());
                    slots[idx] = Some(item);
                }
            });
        }
    });

    results
        .into_inner()
        .unwrap_or_else(|e| e.into_inner())
        .into_iter()
        .flatten()
        .collect()
}
