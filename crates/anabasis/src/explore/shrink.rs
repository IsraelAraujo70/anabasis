//! Failure classification, bug deduplication fingerprinting, and deterministic
//! model-grounded delta-debugging shrinker for `anabasis explore`.

use std::collections::{BTreeSet, HashSet};
use std::path::{Path, PathBuf};

use anyhow::Result;

use crate::formal::FormalStatus;
use crate::lifecycle::Workbench;
use crate::runner::{Outcome, RunResult};
use crate::synthesize::{ActionMap, slugify};

use super::compile::compile_candidate_trace;
use super::driver::{CandidateEvent, CandidateTrace, EventPlan, ModelDriver};
use super::report::{create_unique_dir, utc_timestamp};
use super::{ExploreSession, execute_candidate};

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum FailureKind {
    FormalInvariant(Option<String>),
    FormalMismatch,
    ConcreteProof,
}

impl FailureKind {
    pub(super) fn classify(result: &RunResult) -> Option<Self> {
        if result.outcome != Outcome::Fail {
            return None;
        }
        if let Some(report) = &result.formal_report {
            match report.status {
                FormalStatus::Invariant => {
                    let inv = report
                        .diagnostics
                        .as_ref()
                        .and_then(|d| d.invariant_name.clone());
                    return Some(Self::FormalInvariant(inv));
                }
                FormalStatus::Mismatch => {
                    return Some(Self::FormalMismatch);
                }
                _ => {}
            }
        }
        Some(Self::ConcreteProof)
    }

    /// Returns `true` when `candidate` preserves the failure nature of `self`.
    pub(super) fn matches_for_shrink(&self, candidate: &Self) -> bool {
        match (self, candidate) {
            (Self::FormalInvariant(Some(expected)), Self::FormalInvariant(Some(actual))) => {
                expected == actual
            }
            (Self::FormalInvariant(None), Self::FormalInvariant(_)) => true,
            (Self::FormalMismatch, Self::FormalMismatch | Self::FormalInvariant(_)) => true,
            (Self::ConcreteProof, _) => true,
            _ => false,
        }
    }

    pub(super) fn kind_str(&self) -> &'static str {
        match self {
            Self::FormalInvariant(_) => "formal_invariant",
            Self::FormalMismatch => "formal_mismatch",
            Self::ConcreteProof => "concrete_proof",
        }
    }

    pub(super) fn invariant_name(&self) -> Option<String> {
        match self {
            Self::FormalInvariant(inv) => inv.clone(),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub(super) struct BugFingerprint {
    kind: String,
    invariant_name: Option<String>,
    action_sequence: Vec<String>,
}

impl BugFingerprint {
    pub(super) fn from_bug(kind: &FailureKind, trace: &CandidateTrace) -> Self {
        Self {
            kind: kind.kind_str().to_string(),
            invariant_name: kind.invariant_name(),
            action_sequence: trace
                .events
                .iter()
                .map(CandidateEvent::action_signature)
                .collect(),
        }
    }
}

pub(super) struct ShrinkOutcome {
    pub(super) trace: CandidateTrace,
    pub(super) result: RunResult,
    pub(super) failure_kind: FailureKind,
}

/// What happened with a prefix of a failing trace.
pub(super) enum Tried {
    /// It still fails. What ran, which may be shorter than what was asked: a trace that is made
    /// again may lose its silent tail.
    Failed(Vec<EventPlan>),
    Passed,
    OutOfBudget,
}

/// Binary search for a short prefix that still fails.
pub(super) fn shorten_tail(
    mut best: Vec<EventPlan>,
    mut attempt: impl FnMut(Vec<EventPlan>) -> Result<Tried>,
) -> Result<()> {
    let mut lo = 1usize;
    let mut hi = best.len();
    while lo < hi {
        let mid = lo + (hi - lo) / 2;
        match attempt(best[..mid].to_vec())? {
            Tried::Failed(ran) => {
                best = ran;
                hi = mid.min(best.len());
            }
            Tried::Passed => lo = mid + 1,
            Tried::OutOfBudget => break,
        }
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub(super) fn shrink_failing_trace(
    workbench: &Workbench,
    session: &ExploreSession,
    driver: &ModelDriver,
    action_map: &ActionMap,
    sha_ref: Option<&str>,
    out_dir: &Path,
    search_roots: &[PathBuf],
    initial_trace: CandidateTrace,
    initial_result: RunResult,
    target_kind: FailureKind,
    shrink_budget: usize,
    bug_idx: usize,
) -> Result<ShrinkOutcome> {
    let mut best_trace = initial_trace;
    let mut best_result = initial_result;
    let mut best_kind = target_kind.clone();
    let mut remaining = shrink_budget;
    let mut trial_seq = 0usize;
    let mut tested_plans: HashSet<Vec<EventPlan>> = HashSet::new();
    tested_plans.insert(best_trace.event_plans());

    // Helper closure to test a candidate plan via model re-grounding + live execution.
    let mut try_plan = |init_index: usize,
                        plan: Vec<EventPlan>,
                        remaining: &mut usize|
     -> Result<Option<(CandidateTrace, RunResult, FailureKind)>> {
        if *remaining == 0 || plan.is_empty() || !tested_plans.insert(plan.clone()) {
            return Ok(None);
        }
        let Some(regrounded) = driver.reground_thoroughly(init_index, plan)? else {
            // Invalid in the TLA+ model: skip without consuming shrink budget!
            return Ok(None);
        };
        if regrounded.events.is_empty() || regrounded.ends_unproven() {
            return Ok(None);
        }
        trial_seq += 1;
        let trial_id = format!(
            "{}-shrink-{bug_idx}-{trial_seq}",
            slugify(&action_map.id_prefix)
        );
        let compiled = compile_candidate_trace(
            &regrounded,
            action_map,
            &trial_id,
            &format!("Explore shrink trial {bug_idx}.{trial_seq}"),
            Some(out_dir),
            search_roots,
        )?;
        *remaining -= 1;

        let run_dir = create_unique_dir(
            &workbench.evidence_root(),
            &format!("explore-shrink-{}-{bug_idx}-{trial_seq}", utc_timestamp()),
        )?;
        let res = match execute_candidate(
            workbench,
            session,
            &compiled.spec,
            sha_ref,
            &run_dir,
            out_dir,
            false,
        ) {
            Ok(r) => r,
            Err(_) => return Ok(None),
        };
        if compiled.refused_before_failure(&res).is_none()
            && let Some(kind) = FailureKind::classify(&res)
            && target_kind.matches_for_shrink(&kind)
        {
            return Ok(Some((regrounded, res, kind)));
        }
        Ok(None)
    };

    // Phase 1: Prefix binary search (tail shortening) — finds short failing prefixes in O(log n).
    shorten_tail(best_trace.event_plans(), |prefix| {
        if remaining == 0 {
            return Ok(Tried::OutOfBudget);
        }
        let Some((t, r, k)) = try_plan(best_trace.init_index, prefix, &mut remaining)? else {
            return Ok(Tried::Passed);
        };
        best_trace = t;
        best_result = r;
        best_kind = k;
        Ok(Tried::Failed(best_trace.event_plans()))
    })?;

    // The forbidden calls before the failing event change nothing, so most often none is needed.
    let plans = best_trace.event_plans();
    if let Some((last, before)) = plans.split_last() {
        let steps = before
            .iter()
            .filter(|p| !matches!(p, EventPlan::Forbidden { .. }));
        let plan = steps.chain([last]).cloned().collect();
        if let Some((t, r, k)) = try_plan(best_trace.init_index, plan, &mut remaining)? {
            best_trace = t;
            best_result = r;
            best_kind = k;
        }
    }

    // Fixed-point loop combining Phase 2 (chunk & single-step deletion) and
    // Phase 3 (concurrent burst reduction), since reducing a commuting burst
    // like `[Approve(t1), Approve(t2)] -> Approve(t1)` can unlock deletion of
    // earlier setup steps like `OpenAndDebit(t2)`.
    while remaining > 0 {
        let mut outer_progress = false;

        // Phase 2: Chunk & single-step deletion (preserving model validity via re-grounding).
        while remaining > 0 && best_trace.events.len() > 1 {
            let mut made_progress = false;

            // Try removing first half / second half when trace has >= 4 events.
            if best_trace.events.len() >= 4 {
                let plans = best_trace.event_plans();
                let mid = plans.len() / 2;
                for chunk_plan in [plans[mid..].to_vec(), plans[..mid].to_vec()] {
                    if remaining == 0 {
                        break;
                    }
                    if let Some((t, r, k)) =
                        try_plan(best_trace.init_index, chunk_plan, &mut remaining)?
                    {
                        best_trace = t;
                        best_result = r;
                        best_kind = k;
                        made_progress = true;
                        outer_progress = true;
                        break;
                    }
                }
                if made_progress {
                    continue;
                }
            }

            // Try removing each individual event.
            let len = best_trace.events.len();
            let plans = best_trace.event_plans();
            for remove_idx in 0..len {
                if remaining == 0 {
                    break;
                }
                let mut candidate_plan = Vec::with_capacity(len - 1);
                for (i, ev) in plans.iter().enumerate() {
                    if i != remove_idx {
                        candidate_plan.push(ev.clone());
                    }
                }
                if let Some((t, r, k)) =
                    try_plan(best_trace.init_index, candidate_plan, &mut remaining)?
                {
                    best_trace = t;
                    best_result = r;
                    best_kind = k;
                    made_progress = true;
                    outer_progress = true;
                    break;
                }
            }

            if !made_progress {
                break;
            }
        }

        // Phase 3: Shrink concurrent burst sizes (size >= 3 -> size - 1, then size 2 -> sequential).
        while remaining > 0 {
            let mut made_progress = false;
            let plans = best_trace.event_plans();

            for (ev_idx, ev_plan) in plans.iter().enumerate() {
                if remaining == 0 {
                    break;
                }
                let EventPlan::ConcurrentBurst {
                    act_indices,
                    commuting,
                } = ev_plan
                else {
                    continue;
                };

                if act_indices.len() >= 3 {
                    // Sub-phase 3a: drop one request from a burst of size >= 3.
                    for drop_pos in 0..act_indices.len() {
                        if remaining == 0 {
                            break;
                        }
                        let mut smaller = act_indices.clone();
                        smaller.remove(drop_pos);
                        let mut candidate_plan = plans.clone();
                        candidate_plan[ev_idx] = EventPlan::ConcurrentBurst {
                            act_indices: smaller,
                            commuting: *commuting,
                        };
                        if let Some((t, r, k)) =
                            try_plan(best_trace.init_index, candidate_plan, &mut remaining)?
                        {
                            best_trace = t;
                            best_result = r;
                            best_kind = k;
                            made_progress = true;
                            outer_progress = true;
                            break;
                        }
                    }
                } else if act_indices.len() == 2 {
                    // Sub-phase 3b: try replacing a 2-way burst with a single sequential step.
                    // Genuine race bugs will pass sequentially and keep the minimal 2-way pair!
                    let mut tried_acts: BTreeSet<usize> = BTreeSet::new();
                    for &single_act in act_indices {
                        if !tried_acts.insert(single_act) || remaining == 0 {
                            continue;
                        }
                        let mut candidate_plan = plans.clone();
                        candidate_plan[ev_idx] = EventPlan::Sequential {
                            act_idx: single_act,
                        };
                        if let Some((t, r, k)) =
                            try_plan(best_trace.init_index, candidate_plan, &mut remaining)?
                        {
                            best_trace = t;
                            best_result = r;
                            best_kind = k;
                            made_progress = true;
                            outer_progress = true;
                            break;
                        }
                    }
                }

                if made_progress {
                    break;
                }
            }

            if !made_progress {
                break;
            }
        }

        if !outer_progress {
            break;
        }
    }

    Ok(ShrinkOutcome {
        trace: best_trace,
        result: best_result,
        failure_kind: best_kind,
    })
}
