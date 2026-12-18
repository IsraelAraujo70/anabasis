//! Parallel worker queue, retry-once classification, and budget enforcement for `anabasis suite`.

use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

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
        }
    }

    pub fn inconclusive(summary: impl Into<String>) -> Self {
        Self {
            outcome: Outcome::Inconclusive,
            summary: redact::text(&summary.into(), &[]),
            evidence_dir: None,
            steps_file: None,
            replay_html: None,
            formal: None,
            formal_report: None,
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
/// - `[Inconclusive, Pass]` -> `Pass` with `retried_after_inconclusive = true` and warning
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
        (Outcome::Inconclusive, Outcome::Pass) => (
            SuiteStatus::Pass,
            second.summary.clone(),
            Some(1),
            true,
            Some(format!(
                "retried_after_inconclusive: first attempt was inconclusive: {}",
                first.summary
            )),
        ),
        (Outcome::Fail, Outcome::Pass) => (
            SuiteStatus::Flaky,
            format!(
                "failed on first attempt and passed on retry. First failure: {}",
                first.summary
            ),
            Some(0),
            false,
            None,
        ),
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
    let suite_start = Instant::now();
    let queue: Mutex<VecDeque<usize>> = Mutex::new((0..specs.len()).collect());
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
                        attempts.push(run_attempt(&mut worker_state, loaded));
                        if attempts[0].outcome != Outcome::Pass {
                            attempts.push(run_attempt(&mut worker_state, loaded));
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
