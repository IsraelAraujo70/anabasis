//! Sound local CFG and action reductions for model checking (`docs/model.md`).
//!
//! Two tiers:
//! - Exact pruning ([`prune_impossible_steps`]): removes actions whose
//!   post-outcome branch guard contradicts the value the step's statement just
//!   wrote to a local field. Safe for both `check` and `conform`.
//! - Check-only reductions ([`reduce_proc`], [`all_txs_single_step`]):
//!   tighten `known` resets when no future write can observe a stale status,
//!   bypass unobserved non-narrowing reads whose guard is dominated by every
//!   reachable continuation, merge bisimilar PCs, redirect idle-subsumed PCs
//!   back to `idle`, drop pure `idle -> idle` miss stutters, and drop
//!   transaction variables when every transaction finishes in one atomic step.

use std::collections::{BTreeMap, BTreeSet};

use super::graph::kleene;
use super::proc::RawStep;
use super::{
    Action, FieldKind, KNOWN, Micro, NExpr, NO_ROW, Outcome, PCond, PRESENT, Proc, Stmt, StmtKind,
    Vals,
};
use crate::ir::CmpOp;

/// Drops steps whose `Micro::Branch` guard is statically unsatisfiable given
/// the value that `Micro::Run` just assigned to its local field in the same
/// step, then drops any step from a PC that is no longer reachable from `idle`.
pub(super) fn prune_impossible_steps(stmts: &[Stmt], states: &[String], steps: &mut Vec<RawStep>) {
    steps.retain(|(_, _, micro, _)| !step_is_impossible(stmts, states, micro));
    let mut reachable = BTreeSet::new();
    let mut queue: Vec<usize> = steps
        .iter()
        .filter(|(from, ..)| from.is_none())
        .filter_map(|(_, _, _, to)| *to)
        .collect();
    while let Some(u) = queue.pop() {
        if !reachable.insert(u) {
            continue;
        }
        for (from, _, _, to) in steps.iter() {
            if *from == Some(u)
                && let Some(v) = *to
                && !reachable.contains(&v)
            {
                queue.push(v);
            }
        }
    }
    steps.retain(|(from, ..)| from.is_none_or(|u| reachable.contains(&u)));
}

fn step_is_impossible(stmts: &[Stmt], states: &[String], micro: &[Micro]) -> bool {
    let mut post_field: Option<(&str, Vec<&str>)> = None;
    for m in micro {
        match m {
            Micro::Run { stmt, outcome } => {
                post_field = post_outcome_domain(&stmts[*stmt], *outcome, states);
            }
            Micro::IterStart { resets, .. } => {
                if let Some((f, _)) = &post_field
                    && resets.iter().any(|r| r == f)
                {
                    post_field = None;
                }
            }
            Micro::Branch { cond, value, .. } => {
                if let Some((f, vals)) = &post_field
                    && !vals.is_empty()
                    && vals
                        .iter()
                        .all(|v| kleene(cond, &BTreeMap::from([(*f, *v)])) == Some(!*value))
                {
                    return true;
                }
            }
            _ => {}
        }
    }
    false
}

/// Exact set of values `field` can hold immediately after `stmt` finishes with
/// `outcome`, or `None` if the value is unknown / unconstrained.
fn post_outcome_domain<'a>(
    stmt: &'a Stmt,
    outcome: Outcome,
    states: &'a [String],
) -> Option<(&'a str, Vec<&'a str>)> {
    match (&stmt.kind, outcome) {
        (
            StmtKind::Read {
                field: Some(f),
                filter,
                rewritten: false,
                ..
            },
            Outcome::Hit,
        )
        | (
            StmtKind::ReadMany {
                field: Some(f),
                filter,
                ..
            },
            Outcome::Hit,
        ) => Some((f.as_str(), filter.iter().map(String::as_str).collect())),
        (
            StmtKind::Read {
                field: Some(f),
                rewritten: false,
                ..
            },
            Outcome::Miss,
        )
        | (StmtKind::ReadMany { field: Some(f), .. }, Outcome::Miss)
        | (StmtKind::Claim { field: Some(f) }, Outcome::Miss) => Some((f.as_str(), vec![NO_ROW])),
        (
            StmtKind::Write {
                field: Some(f),
                filter,
                to,
                bulk: false,
                rewritten: false,
                ..
            },
            Outcome::Hit,
        ) => {
            let vals = match to {
                Vals::One(s) => vec![s.as_str()],
                Vals::Set(vs) => vs.iter().map(String::as_str).collect(),
                Vals::Keep => filter.iter().map(String::as_str).collect(),
                Vals::Any => states.iter().map(String::as_str).collect(),
            };
            Some((f.as_str(), vals))
        }
        (
            StmtKind::Write {
                field: Some(f),
                bulk: false,
                rewritten: false,
                ..
            },
            Outcome::Miss,
        ) => Some((f.as_str(), vec![NO_ROW])),
        (StmtKind::Claim { field: Some(f) }, Outcome::Hit) => Some((f.as_str(), vec![PRESENT])),
        _ => None,
    }
}

/// Model-level flags that gate check-only process reductions.
#[derive(Debug, Clone, Copy)]
pub(super) struct ReduceOpts {
    pub(super) promise: bool,
    pub(super) has_lease: bool,
    pub(super) decimal: bool,
    /// Single-row, no parent/lease/counters/providers/rewritten-related writes:
    /// holding `rowLock = me` freezes every shared variable a non-key-locking
    /// continuation reads.
    pub(super) can_merge_locked: bool,
}

/// Applies sound check-only CFG and action reductions to `proc` to fixpoint.
pub(super) fn reduce_proc(proc: &mut Proc, states: &[String], opts: ReduceOpts) {
    if proc.actions.is_empty() {
        return;
    }
    if drop_read_only_proc(proc, opts.has_lease) {
        return;
    }
    let all_states: BTreeSet<String> = states.iter().cloned().collect();
    for _ in 0..16 {
        let mut changed = false;
        if !opts.promise {
            changed |= tighten_known_resets(proc, &all_states);
        }
        changed |= bypass_unobserved_reads(proc, states, opts.decimal);
        if opts.can_merge_locked {
            changed |= merge_row_locked_steps(proc);
        }
        changed |= merge_bisimilar_pcs(proc);
        if !opts.has_lease {
            changed |= collapse_idle_subsumed(proc);
        }
        if !changed {
            break;
        }
    }
    drop_idle_stutters(proc);
    if !drop_read_only_proc(proc, opts.has_lease) {
        prune_unused_fields(proc, opts.promise, states.len());
    }
    for (i, a) in proc.actions.iter_mut().enumerate() {
        a.id = i + 1;
    }
}

/// Clears actions and local fields of a process that can never mutate shared
/// state or raise events (only `Read`/`ReadMany`/`LockRow`/`LockKey`/`LockVal`,
/// non-atomic, no lease/delta/pend). Acquiring locks without ever writing only
/// restricts other runs and can never enable a new violation; every trace
/// without it is already a trace where it stayed idle. Keeps the `Proc` shell
/// in `model.procs` so slice bookkeeping (`kept`) is unchanged while the
/// process becomes stateless (`pN` and its symmetry permutations are omitted).
fn drop_read_only_proc(proc: &mut Proc, has_lease: bool) -> bool {
    if has_lease || proc.actions.is_empty() {
        return false;
    }
    if proc
        .fields
        .iter()
        .any(|f| matches!(f.kind, FieldKind::Took | FieldKind::Delta | FieldKind::Pend))
    {
        return false;
    }
    let pure_read_or_lock_only = proc.actions.iter().all(|a| {
        !a.micro.iter().any(|m| matches!(m, Micro::Pause))
            && a.micro.iter().all(|m| match m {
                Micro::Run { stmt, .. } => {
                    let s = &proc.stmts[*stmt];
                    !s.atomic
                        && matches!(
                            s.kind,
                            StmtKind::Read { .. }
                                | StmtKind::ReadMany { .. }
                                | StmtKind::LockRow { .. }
                                | StmtKind::LockKey { .. }
                                | StmtKind::LockVal { .. }
                        )
                }
                _ => true,
            })
    });
    if !pure_read_or_lock_only {
        return false;
    }
    proc.actions.clear();
    proc.fields.clear();
    true
}

/// Whether `action` leaves a transaction open at its destination PC.
pub(super) fn leaves_tx_open(stmts: &[Stmt], action: &Action) -> bool {
    let mut open = false;
    let mut paused = false;
    for m in &action.micro {
        match m {
            Micro::Run { stmt, .. } if stmts[*stmt].in_tx => open = true,
            Micro::TxEnd { .. } => open = false,
            Micro::Pause => paused = true,
            _ => {}
        }
    }
    open || paused
}

/// Outcome of the final `Micro::Run` in `action` (matching `action.stmt`).
fn action_outcome(action: &Action) -> Option<Outcome> {
    action.micro.iter().rev().find_map(|m| match m {
        Micro::Run { outcome, .. } => Some(*outcome),
        _ => None,
    })
}

/// First `(stmt, outcome)` executed by `action`.
fn first_run(action: &Action) -> Option<(usize, Outcome)> {
    action.micro.iter().find_map(|m| match m {
        Micro::Run { stmt, outcome } => Some((*stmt, *outcome)),
        _ => None,
    })
}

/// Normalizes a micro-step sequence so two actions referencing identical
/// statements at different indices in `proc.stmts` compare equal.
#[derive(Debug, Clone, PartialEq, Eq)]
enum NormMicro<'a> {
    Other(&'a Micro),
    Run(&'a Stmt, Outcome),
}

fn norm_micro<'a>(stmts: &'a [Stmt], micro: &'a [Micro]) -> Vec<NormMicro<'a>> {
    micro
        .iter()
        .map(|m| match m {
            Micro::Run { stmt, outcome } => NormMicro::Run(&stmts[*stmt], *outcome),
            other => NormMicro::Other(other),
        })
        .collect()
}

fn actions_equiv(
    stmts: &[Stmt],
    a: &Action,
    b: &Action,
    map_to_a: Option<usize>,
    map_to_b: Option<usize>,
) -> bool {
    map_to_a == map_to_b
        && stmts[a.stmt] == stmts[b.stmt]
        && a.resets == b.resets
        && norm_micro(stmts, &a.micro) == norm_micro(stmts, &b.micro)
}

fn dedup_actions(proc: &mut Proc) -> bool {
    let before = proc.actions.len();
    let mut kept: Vec<Action> = Vec::with_capacity(before);
    for a in proc.actions.drain(..) {
        let dup = kept
            .iter()
            .any(|b| b.from == a.from && actions_equiv(&proc.stmts, b, &a, b.to, a.to));
        if !dup {
            kept.push(a);
        }
    }
    proc.actions = kept;
    proc.actions.len() < before
}

fn drop_unreachable_pcs(proc: &mut Proc) -> bool {
    let before = proc.actions.len();
    let mut reachable = BTreeSet::new();
    let mut queue: Vec<usize> = proc
        .actions
        .iter()
        .filter(|a| a.from.is_none())
        .filter_map(|a| a.to)
        .collect();
    while let Some(u) = queue.pop() {
        if !reachable.insert(u) {
            continue;
        }
        for a in &proc.actions {
            if a.from == Some(u)
                && let Some(v) = a.to
                && !reachable.contains(&v)
            {
                queue.push(v);
            }
        }
    }
    proc.actions
        .retain(|a| a.from.is_none_or(|u| reachable.contains(&u)));
    proc.actions.len() < before
}

/// Resets `known` on edges entering PC `v` whenever every status any reachable
/// `Write` from `v` (before `known` is overwritten) can match is already
/// guaranteed to be in `l.known` at the end of the edge.
fn tighten_known_resets(proc: &mut Proc, all_states: &BTreeSet<String>) -> bool {
    if !proc.fields.iter().any(|f| f.name == KNOWN) {
        return false;
    }
    // Backward: statuses any write reachable from PC `u` can test against `known`
    // before `known` is overwritten by a write hit or havoc.
    let mut needed: BTreeMap<usize, BTreeSet<String>> = BTreeMap::new();
    for a in &proc.actions {
        if let Some(u) = a.from {
            needed.entry(u).or_default();
        }
        if let Some(v) = a.to {
            needed.entry(v).or_default();
        }
    }
    loop {
        let mut changed = false;
        for a in &proc.actions {
            let Some(u) = a.from else { continue };
            let mut add: BTreeSet<String> = if let Some(v) = a.to
                && !a.resets.iter().any(|r| r == KNOWN)
                && let Some(next) = needed.get(&v)
            {
                next.clone()
            } else {
                BTreeSet::new()
            };
            for m in a.micro.iter().rev() {
                if let Micro::Run { stmt, outcome } = m {
                    match (&proc.stmts[*stmt].kind, outcome) {
                        (StmtKind::Write { filter, .. }, Outcome::Hit) => {
                            add = filter.iter().cloned().collect();
                        }
                        (StmtKind::Havoc, _) => {
                            add.clear();
                        }
                        _ => {}
                    }
                }
            }
            let cur = needed.entry(u).or_default();
            let prev_len = cur.len();
            cur.extend(add);
            if cur.len() != prev_len {
                changed = true;
            }
        }
        if !changed {
            break;
        }
    }

    // Forward: greatest lower bound on `l.known` at entry to each PC `u`.
    let mut entry_known: BTreeMap<usize, BTreeSet<String>> = BTreeMap::new();
    let compute_after = |a: &Action, start: &BTreeSet<String>| -> BTreeSet<String> {
        let mut k = start.clone();
        for m in &a.micro {
            match m {
                Micro::Run { stmt, outcome } => match (&proc.stmts[*stmt].kind, outcome) {
                    (StmtKind::Write { to, .. }, Outcome::Hit) => {
                        k = match to {
                            Vals::One(s) => BTreeSet::from([s.clone()]),
                            Vals::Set(vs) => vs.iter().cloned().collect(),
                            Vals::Any | Vals::Keep => all_states.clone(),
                        };
                    }
                    (
                        StmtKind::Read {
                            filter,
                            throws: true,
                            ..
                        },
                        Outcome::Hit,
                    ) => {
                        k.retain(|s| filter.contains(s));
                    }
                    (StmtKind::Havoc, _) => {
                        k = all_states.clone();
                    }
                    _ => {}
                },
                Micro::Branch { narrows, .. } => {
                    for (_, allowed) in narrows {
                        k.retain(|s| allowed.contains(s));
                    }
                }
                Micro::IterStart {
                    element: Some((_, filter)),
                    ..
                } => {
                    k.retain(|s| filter.contains(s));
                }
                _ => {}
            }
        }
        if a.resets.iter().any(|r| r == KNOWN) {
            all_states.clone()
        } else {
            k
        }
    };
    loop {
        let mut changed = false;
        for a in &proc.actions {
            let Some(v) = a.to else { continue };
            let start = match a.from {
                None => all_states,
                Some(u) => match entry_known.get(&u) {
                    Some(k) => k,
                    None => continue,
                },
            };
            let after = compute_after(a, start);
            match entry_known.get_mut(&v) {
                None => {
                    entry_known.insert(v, after);
                    changed = true;
                }
                Some(cur) => {
                    let prev_len = cur.len();
                    cur.retain(|s| after.contains(s));
                    if cur.len() != prev_len {
                        changed = true;
                    }
                }
            }
        }
        if !changed {
            break;
        }
    }

    let mut changed = false;
    for a in &mut proc.actions {
        let Some(v) = a.to else { continue };
        if a.resets.iter().any(|r| r == KNOWN) {
            continue;
        }
        let start = match a.from {
            None => all_states,
            Some(u) => match entry_known.get(&u) {
                Some(k) => k,
                None => continue,
            },
        };
        let after = compute_after(a, start);
        let need = needed.get(&v).map_or(&EMPTY_SET, |s| s);
        if need.is_subset(&after) {
            a.resets.push(KNOWN.to_owned());
            a.resets.sort();
            a.resets.dedup();
            changed = true;
        }
    }
    changed
}

static EMPTY_SET: BTreeSet<String> = BTreeSet::new();

/// Whether `action` is a pure silent read: an outside-tx, non-atomic,
/// non-throwing, non-exact, full-status read on the tracked row whose bound
/// field is dead at `to`, with no narrowing and no non-branching side effects.
fn is_silent_read(stmts: &[Stmt], states: &[String], action: &Action) -> bool {
    let stmt = &stmts[action.stmt];
    if stmt.in_tx || stmt.atomic || stmt.parent {
        return false;
    }
    let StmtKind::Read {
        field,
        nums,
        filter,
        throws: false,
        slot: None,
        pick: false,
        matches,
        exact: false,
        other: false,
        rewritten: false,
    } = &stmt.kind
    else {
        return false;
    };
    if !nums.is_empty() || !matches.is_empty() || filter.len() != states.len() {
        return false;
    }
    if let Some(f) = field
        && action.to.is_some()
        && !action.resets.iter().any(|r| r == f)
    {
        return false;
    }
    let outcome = action_outcome(action);
    action.micro.iter().all(|m| match m {
        Micro::Run { stmt: s, outcome } => {
            *s == action.stmt && matches!(outcome, Outcome::Hit | Outcome::Miss)
        }
        Micro::Branch {
            cond,
            value,
            narrows,
            ..
        } => {
            if !narrows.is_empty() {
                return false;
            }
            let mut simple = true;
            cond.visit(&mut |leaf| {
                if !matches!(
                    leaf,
                    super::PCond::Opaque | super::PCond::Status { .. } | super::PCond::Matched(_)
                ) {
                    simple = false;
                }
            });
            if !simple {
                return false;
            }
            let mut fs = BTreeSet::new();
            cond.fields(&mut fs);
            let fields_ok = match field {
                Some(f) => fs.iter().all(|x| x == f),
                None => fs.is_empty(),
            };
            if !fields_ok {
                return false;
            }
            // Also verify via Kleene evaluation that the branch cannot reject
            // any value in the read's post-outcome domain (essential for user
            // promises, where `narrows` is always empty).
            if let Some(f) = field {
                match outcome {
                    Some(Outcome::Hit) => states.iter().all(|s| {
                        kleene(cond, &BTreeMap::from([(f.as_str(), s.as_str())])) != Some(!*value)
                    }),
                    Some(Outcome::Miss) => {
                        kleene(cond, &BTreeMap::from([(f.as_str(), NO_ROW)])) != Some(!*value)
                    }
                    _ => false,
                }
            } else {
                true
            }
        }
        Micro::Throw => true,
        _ => false,
    })
}

/// Precision guard for bypassing a `Hit` silent read `read_stmt` leading to
/// `target`: every statement reachable from `target` must be on the tracked
/// row, require the row to exist (`Write`/`Read`/`LockRow`), avoid `Other` or
/// absent-only `Miss` outcomes into a non-idle continuation, and dominate
/// `read_stmt`'s `needs_born` / `needs_set` guards.
fn hit_target_dominates_read(
    proc: &Proc,
    states: &[String],
    read_stmt: &Stmt,
    target: usize,
) -> bool {
    let mut visited = BTreeSet::new();
    let mut queue = vec![target];
    while let Some(u) = queue.pop() {
        if !visited.insert(u) {
            continue;
        }
        let mut any_out = false;
        for a in &proc.actions {
            if a.from != Some(u) {
                continue;
            }
            any_out = true;
            let Some((first_stmt, outcome)) = first_run(a) else {
                return false;
            };
            let s = &proc.stmts[first_stmt];
            if s.parent {
                return false;
            }
            if !matches!(
                s.kind,
                StmtKind::Write { .. } | StmtKind::Read { .. } | StmtKind::LockRow { .. }
            ) {
                return false;
            }
            if outcome == Outcome::Other {
                return false;
            }
            if outcome == Outcome::Miss && a.to.is_some() {
                let absent_only_miss = match &s.kind {
                    StmtKind::LockRow { .. } => true,
                    StmtKind::Read {
                        rewritten: true, ..
                    }
                    | StmtKind::Read { exact: true, .. } => true,
                    StmtKind::Read {
                        filter, matches, ..
                    } => filter.len() == states.len() && matches.is_empty(),
                    StmtKind::Write {
                        filter,
                        matches,
                        bulk: false,
                        ..
                    } => filter.len() == states.len() && matches.is_empty(),
                    _ => false,
                };
                if absent_only_miss {
                    return false;
                }
            }
            if read_stmt.needs_born && !s.needs_born {
                return false;
            }
            if read_stmt.needs_set.is_some() && s.needs_set != read_stmt.needs_set {
                return false;
            }
            if let Some(v) = a.to
                && !visited.contains(&v)
            {
                queue.push(v);
            }
        }
        if !any_out {
            return false;
        }
    }
    true
}

/// Precision guard for bypassing a `Miss` silent read `read_stmt` leading to
/// `target`: when `read_stmt.needs_born` is true, `Miss` is still guarded by
/// `born` in TLA+, so every statement reachable from `target` must also carry
/// `needs_born`.
fn miss_target_dominates_read(proc: &Proc, read_stmt: &Stmt, target: usize) -> bool {
    if !read_stmt.needs_born {
        return true;
    }
    let mut visited = BTreeSet::new();
    let mut queue = vec![target];
    while let Some(u) = queue.pop() {
        if !visited.insert(u) {
            continue;
        }
        let mut any_out = false;
        for a in &proc.actions {
            if a.from != Some(u) {
                continue;
            }
            any_out = true;
            let Some((first_stmt, _)) = first_run(a) else {
                return false;
            };
            if !proc.stmts[first_stmt].needs_born {
                return false;
            }
            if let Some(v) = a.to
                && !visited.contains(&v)
            {
                queue.push(v);
            }
        }
        if !any_out {
            return false;
        }
    }
    true
}

/// Extracted precondition of a lock-free `Read` from `idle` (`from == None`).
struct IdleReadInfo {
    outcome: Outcome,
    /// Leading `Micro::Choose` and pure input/opaque `Micro::Branch` steps
    /// carried onto any promoted continuation from `action.to`.
    pre: Vec<Micro>,
    pre_inputs: BTreeSet<String>,
    /// Statuses allowed by the read's `filter` and post-read status branches.
    allowed_statuses: BTreeSet<String>,
    /// Numeric/ref comparisons required by the read's `matches` and post-read
    /// comparison branches.
    req_cmps: Vec<(usize, CmpOp, NExpr)>,
    /// Slot constraint when the read targets a pre-chosen slot (`!pick`).
    required_slot: Option<String>,
}

fn flip_cmp(op: CmpOp) -> CmpOp {
    match op {
        CmpOp::Eq => CmpOp::Ne,
        CmpOp::Ne => CmpOp::Eq,
        CmpOp::Lt => CmpOp::Ge,
        CmpOp::Le => CmpOp::Gt,
        CmpOp::Gt => CmpOp::Le,
        CmpOp::Ge => CmpOp::Lt,
    }
}

fn swap_cmp(op: CmpOp) -> CmpOp {
    match op {
        CmpOp::Eq => CmpOp::Eq,
        CmpOp::Ne => CmpOp::Ne,
        CmpOp::Lt => CmpOp::Gt,
        CmpOp::Le => CmpOp::Ge,
        CmpOp::Gt => CmpOp::Lt,
        CmpOp::Ge => CmpOp::Le,
    }
}

fn eval_lit_cmp(a: i64, op: CmpOp, b: i64) -> bool {
    match op {
        CmpOp::Eq => a == b,
        CmpOp::Ne => a != b,
        CmpOp::Lt => a < b,
        CmpOp::Le => a <= b,
        CmpOp::Gt => a > b,
        CmpOp::Ge => a >= b,
    }
}

/// Whether `x <b_op> <b_rhs>` logically implies `x <req_op> <req_rhs>` over
/// integers (or identical expressions under SQL semantics when `decimal`).
fn cmp_implied_by(
    b_op: CmpOp,
    b_rhs: &NExpr,
    req_op: CmpOp,
    req_rhs: &NExpr,
    decimal: bool,
) -> bool {
    if b_rhs == req_rhs {
        if decimal {
            return b_op == req_op;
        }
        return b_op == req_op
            || (b_op == CmpOp::Eq && matches!(req_op, CmpOp::Le | CmpOp::Ge))
            || (b_op == CmpOp::Lt && matches!(req_op, CmpOp::Le | CmpOp::Ne))
            || (b_op == CmpOp::Gt && matches!(req_op, CmpOp::Ge | CmpOp::Ne));
    }
    if decimal {
        return false;
    }
    let (NExpr::Lit(bk), NExpr::Lit(rk)) = (b_rhs, req_rhs) else {
        return false;
    };
    match (b_op, req_op) {
        (CmpOp::Eq, _) => eval_lit_cmp(*bk, req_op, *rk),
        (CmpOp::Lt, CmpOp::Lt | CmpOp::Ne) => bk <= rk,
        (CmpOp::Lt, CmpOp::Le) => bk.checked_sub(1).is_some_and(|m| m <= *rk),
        (CmpOp::Le, CmpOp::Le) => bk <= rk,
        (CmpOp::Le, CmpOp::Lt | CmpOp::Ne) => bk < rk,
        (CmpOp::Gt, CmpOp::Gt | CmpOp::Ne) => bk >= rk,
        (CmpOp::Gt, CmpOp::Ge) => bk.checked_add(1).is_some_and(|m| m >= *rk),
        (CmpOp::Ge, CmpOp::Ge) => bk >= rk,
        (CmpOp::Ge, CmpOp::Gt | CmpOp::Ne) => bk > rk,
        _ => false,
    }
}

fn is_pure_status_cond(cond: &PCond, read_field: &str) -> bool {
    let mut ok = true;
    cond.visit(&mut |leaf| match leaf {
        PCond::Opaque => {}
        PCond::Status { field, .. } | PCond::Matched(field) if field == read_field => {}
        _ => ok = false,
    });
    ok
}

fn is_simple_rhs(e: &NExpr, pre_inputs: &BTreeSet<String>) -> bool {
    match e {
        NExpr::Lit(_) => true,
        NExpr::Input(f) => pre_inputs.contains(f),
        _ => false,
    }
}

#[allow(clippy::too_many_arguments)]
fn extract_hit_constraints(
    cond: &PCond,
    value: bool,
    read_field: Option<&str>,
    nums: &[(usize, String)],
    pre_inputs: &BTreeSet<String>,
    decimal: bool,
    allowed_statuses: &mut BTreeSet<String>,
    req_cmps: &mut Vec<(usize, CmpOp, NExpr)>,
) -> bool {
    if let Some(rf) = read_field
        && is_pure_status_cond(cond, rf)
    {
        allowed_statuses
            .retain(|s| kleene(cond, &BTreeMap::from([(rf, s.as_str())])) != Some(!value));
        return true;
    }
    match cond {
        PCond::Opaque => true,
        PCond::Not(inner) => extract_hit_constraints(
            inner,
            !value,
            read_field,
            nums,
            pre_inputs,
            decimal,
            allowed_statuses,
            req_cmps,
        ),
        PCond::And(cs) if value => cs.iter().all(|c| {
            extract_hit_constraints(
                c,
                true,
                read_field,
                nums,
                pre_inputs,
                decimal,
                allowed_statuses,
                req_cmps,
            )
        }),
        PCond::Or(cs) if !value => cs.iter().all(|c| {
            extract_hit_constraints(
                c,
                false,
                read_field,
                nums,
                pre_inputs,
                decimal,
                allowed_statuses,
                req_cmps,
            )
        }),
        PCond::Cmp { left, op, right } => {
            if decimal {
                return false;
            }
            let Some(rf) = read_field else {
                return false;
            };
            let eff_op = if value { *op } else { flip_cmp(*op) };
            match (left, right) {
                (NExpr::BindNum { hit, value: nf }, rhs)
                    if hit == rf && is_simple_rhs(rhs, pre_inputs) =>
                {
                    let Some((idx, _)) = nums.iter().find(|(_, f)| f == nf) else {
                        return false;
                    };
                    req_cmps.push((*idx, eff_op, rhs.clone()));
                    true
                }
                (lhs, NExpr::BindNum { hit, value: nf })
                    if hit == rf && is_simple_rhs(lhs, pre_inputs) =>
                {
                    let Some((idx, _)) = nums.iter().find(|(_, f)| f == nf) else {
                        return false;
                    };
                    req_cmps.push((*idx, swap_cmp(eff_op), lhs.clone()));
                    true
                }
                _ => false,
            }
        }
        _ => false,
    }
}

/// Analyzes an `idle -> v` lock-free `Read` action whose bound fields (and any
/// narrowed `known`) are dead at `v`, extracting the exact status/comparison
/// constraints it imposes and any pure input prefix `pre` to carry forward.
fn analyze_idle_read(
    proc: &Proc,
    states: &[String],
    decimal: bool,
    action: &Action,
) -> Option<IdleReadInfo> {
    if action.from.is_some() {
        return None;
    }
    let runs: Vec<(usize, Outcome)> = action
        .micro
        .iter()
        .filter_map(|m| match m {
            Micro::Run { stmt, outcome } => Some((*stmt, *outcome)),
            _ => None,
        })
        .collect();
    if runs.len() != 1 {
        return None;
    }
    let (stmt_idx, outcome) = runs[0];
    if stmt_idx != action.stmt || !matches!(outcome, Outcome::Hit | Outcome::Miss) {
        return None;
    }
    let stmt = &proc.stmts[stmt_idx];
    if stmt.atomic || stmt.parent {
        return None;
    }
    let StmtKind::Read {
        field,
        nums,
        filter,
        throws,
        slot,
        pick,
        matches,
        exact: false,
        other: false,
        rewritten: false,
    } = &stmt.kind
    else {
        return None;
    };
    if action.to.is_some() {
        if let Some(f) = field
            && !action.resets.iter().any(|r| r == f)
        {
            return None;
        }
        for (_, nf) in nums {
            if !action.resets.iter().any(|r| r == nf) {
                return None;
            }
        }
        if *pick
            && let Some(sf) = slot
            && !action.resets.iter().any(|r| r == sf)
        {
            return None;
        }
        let narrows_known = (*throws && filter.len() < states.len())
            || action
                .micro
                .iter()
                .any(|m| matches!(m, Micro::Branch { narrows, .. } if !narrows.is_empty()));
        if narrows_known
            && proc.fields.iter().any(|f| f.name == KNOWN)
            && !action.resets.iter().any(|r| r == KNOWN)
        {
            return None;
        }
    }

    let mut pre = Vec::new();
    let mut pre_inputs = BTreeSet::new();
    for m in &action.micro {
        match m {
            Micro::Choose { fields } => {
                pre_inputs.extend(fields.iter().cloned());
                pre.push(m.clone());
            }
            Micro::Run { .. } | Micro::Branch { .. } | Micro::Throw => {}
            Micro::TxEnd { .. } if action.to.is_none() => {}
            _ => return None,
        }
    }

    let required_slot = if !*pick {
        if let Some(sf) = slot {
            if !pre_inputs.contains(sf) {
                return None;
            }
            Some(sf.clone())
        } else {
            None
        }
    } else {
        None
    };

    let mut allowed_statuses: BTreeSet<String> = filter.iter().cloned().collect();
    let mut req_cmps: Vec<(usize, CmpOp, NExpr)> = Vec::new();
    if outcome == Outcome::Hit {
        if decimal && !matches.is_empty() {
            return None;
        }
        for (idx, op, rhs) in matches {
            if !is_simple_rhs(rhs, &pre_inputs) {
                return None;
            }
            req_cmps.push((*idx, *op, rhs.clone()));
        }
    } else if !matches.is_empty() || filter.len() != states.len() {
        return None;
    }

    for m in &action.micro {
        let Micro::Branch {
            cond,
            value,
            narrows,
            ..
        } = m
        else {
            continue;
        };
        let mut fs = BTreeSet::new();
        cond.fields(&mut fs);
        let mut has_special = false;
        cond.visit(&mut |leaf| {
            if matches!(leaf, PCond::Elapsed { .. } | PCond::Outcome { .. }) {
                has_special = true;
            }
        });
        if has_special {
            return None;
        }
        // A branch that only references pre-chosen inputs (or fieldless
        // constant comparisons like `1 = 2`) carries into `pre` without
        // constraining the read row; only a bare `Opaque` guard can be omitted.
        if narrows.is_empty() && fs.iter().all(|f| pre_inputs.contains(f)) {
            if !matches!(cond, PCond::Opaque) {
                pre.push(m.clone());
            }
            continue;
        }
        match outcome {
            Outcome::Hit => {
                if !extract_hit_constraints(
                    cond,
                    *value,
                    field.as_deref(),
                    nums,
                    &pre_inputs,
                    decimal,
                    &mut allowed_statuses,
                    &mut req_cmps,
                ) {
                    return None;
                }
            }
            Outcome::Miss => {
                if !narrows.is_empty() {
                    return None;
                }
                let rf = field.as_deref()?;
                if !is_pure_status_cond(cond, rf) {
                    return None;
                }
                if kleene(cond, &BTreeMap::from([(rf, NO_ROW)])) == Some(!*value) {
                    return None;
                }
            }
            _ => return None,
        }
    }

    // Guarded idle read bypass targets lock-free reads opening a transaction
    // (`stmt.in_tx`), where bypassing also enables single-step transaction
    // folding; unguarded silent reads continue to bypass outside transactions.
    if !stmt.in_tx
        && action.to.is_some()
        && (allowed_statuses.len() < states.len() || !req_cmps.is_empty())
    {
        return None;
    }

    Some(IdleReadInfo {
        outcome,
        pre,
        pre_inputs,
        allowed_statuses,
        req_cmps,
        required_slot,
    })
}

/// Precision guard for bypassing a guarded lock-free `idle -> target` `Read Hit`:
/// every non-stutter immediate outgoing action `b` from `target` must impose at
/// least the existence, status, comparison, slot, `needs_born`, and `needs_set`
/// guards of `read_stmt` + `info` on its first `Micro::Run`, so whenever
/// `(pre; b)` is enabled in state `s`, the original read was also enabled in `s`.
fn hit_target_dominates_idle_read(
    proc: &Proc,
    states: &[String],
    decimal: bool,
    read_stmt: &Stmt,
    info: &IdleReadInfo,
    target: usize,
) -> bool {
    let outs: Vec<&Action> = proc
        .actions
        .iter()
        .filter(|a| a.from == Some(target))
        .collect();
    if outs.is_empty() {
        return true;
    }
    let all_states_allowed = info.allowed_statuses.len() == states.len();
    for b in outs {
        // Check `pre` does not conflict with `b`'s own `Choose` fields.
        if b.micro.iter().any(|m| match m {
            Micro::Choose { fields } => fields.iter().any(|f| info.pre_inputs.contains(f)),
            _ => false,
        }) {
            return false;
        }
        // Promoting a pure `target -> idle` stutter produces an `idle -> idle`
        // stutter, which changes nothing and raises no events.
        if b.to.is_none() && is_pure_stutter_to_idle(&proc.stmts, b) {
            continue;
        }
        let Some((b_stmt_idx, b_outcome)) = first_run(b) else {
            return false;
        };
        let bs = &proc.stmts[b_stmt_idx];
        if bs.parent {
            return false;
        }
        if read_stmt.needs_born && !bs.needs_born {
            return false;
        }
        if read_stmt.needs_set.is_some() && bs.needs_set != read_stmt.needs_set {
            return false;
        }
        match (&bs.kind, b_outcome) {
            (
                StmtKind::Write {
                    filter,
                    matches,
                    bulk: false,
                    rewritten: false,
                    slot,
                    ..
                },
                Outcome::Hit,
            ) => {
                if let Some(req_slot) = &info.required_slot
                    && slot.as_ref() != Some(req_slot)
                {
                    return false;
                }
                if !filter.iter().all(|s| info.allowed_statuses.contains(s)) {
                    return false;
                }
                for (req_idx, req_op, req_rhs) in &info.req_cmps {
                    let implied = matches.iter().any(|(b_idx, b_op, b_rhs)| {
                        b_idx == req_idx && cmp_implied_by(*b_op, b_rhs, *req_op, req_rhs, decimal)
                    });
                    if !implied {
                        return false;
                    }
                }
            }
            (
                StmtKind::Read {
                    filter,
                    matches,
                    rewritten: false,
                    exact: false,
                    other: false,
                    slot,
                    pick,
                    ..
                },
                Outcome::Hit,
            ) => {
                if let Some(req_slot) = &info.required_slot
                    && (*pick || slot.as_ref() != Some(req_slot))
                {
                    return false;
                }
                if !filter.iter().all(|s| info.allowed_statuses.contains(s)) {
                    return false;
                }
                for (req_idx, req_op, req_rhs) in &info.req_cmps {
                    let implied = matches.iter().any(|(b_idx, b_op, b_rhs)| {
                        b_idx == req_idx && cmp_implied_by(*b_op, b_rhs, *req_op, req_rhs, decimal)
                    });
                    if !implied {
                        return false;
                    }
                }
            }
            (StmtKind::LockRow { slot, .. }, Outcome::Locked) => {
                if !all_states_allowed || !info.req_cmps.is_empty() {
                    return false;
                }
                if let Some(req_slot) = &info.required_slot
                    && slot.as_ref() != Some(req_slot)
                {
                    return false;
                }
            }
            _ => return false,
        }
    }
    true
}

/// Bypasses unobserved read steps both from `idle` (`idle -> v`, including
/// guarded/in-tx lock-free reads dominated by every non-stutter continuation)
/// and at non-idle PCs (`u -> w`), keeping exact reachability and precision.
fn bypass_unobserved_reads(proc: &mut Proc, states: &[String], decimal: bool) -> bool {
    let all_fields: Vec<String> = {
        let mut fs: Vec<String> = proc.fields.iter().map(|f| f.name.clone()).collect();
        fs.sort();
        fs
    };
    let mut changed = false;

    // 1. Lock-free read actions from `idle`: promote target's actions to `idle`.
    let analyzed: Vec<Option<IdleReadInfo>> = proc
        .actions
        .iter()
        .map(|a| analyze_idle_read(proc, states, decimal, a))
        .collect();
    let miss_targets_from_idle: BTreeSet<usize> = proc
        .actions
        .iter()
        .zip(&analyzed)
        .filter_map(|(a, info)| {
            let info = info.as_ref()?;
            if info.outcome != Outcome::Miss || !info.pre.is_empty() {
                return None;
            }
            let v = a.to?;
            miss_target_dominates_read(proc, &proc.stmts[a.stmt], v).then_some(v)
        })
        .collect();
    let mut promote_from_idle: Vec<(usize, Vec<Micro>)> = Vec::new();
    let mut drop_indices: BTreeSet<usize> = BTreeSet::new();
    for (idx, (a, info)) in proc.actions.iter().zip(&analyzed).enumerate() {
        let Some(info) = info else {
            continue;
        };
        match a.to {
            None => {
                drop_indices.insert(idx);
            }
            Some(v) => {
                let ok = match info.outcome {
                    Outcome::Miss => {
                        (!proc.stmts[a.stmt].needs_born || info.required_slot.is_none())
                            && miss_target_dominates_read(proc, &proc.stmts[a.stmt], v)
                            && proc.actions.iter().filter(|b| b.from == Some(v)).all(|b| {
                                !b.micro.iter().any(|m| match m {
                                    Micro::Choose { fields } => {
                                        fields.iter().any(|f| info.pre_inputs.contains(f))
                                    }
                                    _ => false,
                                })
                            })
                    }
                    Outcome::Hit => {
                        (info.pre.is_empty() && miss_targets_from_idle.contains(&v))
                            || hit_target_dominates_idle_read(
                                proc,
                                states,
                                decimal,
                                &proc.stmts[a.stmt],
                                info,
                                v,
                            )
                            || (info.pre.is_empty()
                                && info.allowed_statuses.len() == states.len()
                                && info.req_cmps.is_empty()
                                && info.required_slot.is_none()
                                && hit_target_dominates_read(proc, states, &proc.stmts[a.stmt], v))
                    }
                    _ => false,
                };
                if ok {
                    drop_indices.insert(idx);
                    promote_from_idle.push((v, info.pre.clone()));
                }
            }
        }
    }
    if !drop_indices.is_empty() {
        let mut added = Vec::new();
        for (v, pre) in promote_from_idle {
            for b in &proc.actions {
                if b.from == Some(v) {
                    let mut copy = b.clone();
                    copy.from = None;
                    if !pre.is_empty() {
                        let mut micro = pre.clone();
                        micro.extend(copy.micro);
                        copy.micro = micro;
                    }
                    added.push(copy);
                }
            }
        }
        let mut next = Vec::with_capacity(proc.actions.len() + added.len());
        for (idx, a) in proc.actions.drain(..).enumerate() {
            if !drop_indices.contains(&idx) {
                next.push(a);
            }
        }
        next.extend(added);
        proc.actions = next;
        dedup_actions(proc);
        drop_unreachable_pcs(proc);
        changed = true;
    }

    // 2. Non-idle PCs whose every outgoing action is a silent read.
    let non_idle_pcs: BTreeSet<usize> = proc.actions.iter().filter_map(|a| a.from).collect();
    for u in non_idle_pcs {
        let outs: Vec<&Action> = proc.actions.iter().filter(|a| a.from == Some(u)).collect();
        if outs.is_empty()
            || !outs
                .iter()
                .all(|a| is_silent_read(&proc.stmts, states, a) && a.to != Some(u))
        {
            continue;
        }
        // Only bypass `u` when no incoming edge leaves a transaction open at `u`.
        if proc
            .actions
            .iter()
            .any(|inc| inc.to == Some(u) && leaves_tx_open(&proc.stmts, inc))
        {
            continue;
        }
        let miss_targets: BTreeSet<usize> = outs
            .iter()
            .filter(|a| action_outcome(a) == Some(Outcome::Miss))
            .filter_map(|a| {
                let v = a.to?;
                miss_target_dominates_read(proc, &proc.stmts[a.stmt], v).then_some(v)
            })
            .collect();
        let all_ok = outs.iter().all(|a| match a.to {
            None => true,
            Some(v) => {
                (action_outcome(a) == Some(Outcome::Miss)
                    && miss_target_dominates_read(proc, &proc.stmts[a.stmt], v))
                    || miss_targets.contains(&v)
                    || hit_target_dominates_read(proc, states, &proc.stmts[a.stmt], v)
            }
        });
        if !all_ok {
            continue;
        }
        let continuations: Vec<(Option<usize>, Vec<String>)> =
            outs.iter().map(|a| (a.to, a.resets.clone())).collect();
        let mut next = Vec::with_capacity(proc.actions.len());
        for a in proc.actions.drain(..) {
            if a.from == Some(u) {
                continue;
            }
            if a.to == Some(u) {
                for (target, out_resets) in &continuations {
                    let mut copy = a.clone();
                    copy.to = *target;
                    if target.is_none() {
                        copy.resets = all_fields.clone();
                    } else {
                        copy.resets.extend(out_resets.iter().cloned());
                        copy.resets.sort();
                        copy.resets.dedup();
                    }
                    next.push(copy);
                }
            } else {
                next.push(a);
            }
        }
        proc.actions = next;
        dedup_actions(proc);
        drop_unreachable_pcs(proc);
        changed = true;
        break;
    }

    changed
}

/// Local fields whose entry value at `action.from` is read by `action` before
/// `action` itself overwrites them.
fn action_reads_before_write(stmts: &[Stmt], action: &Action) -> BTreeSet<String> {
    let mut reads = BTreeSet::new();
    let mut overwritten = BTreeSet::new();
    for m in &action.micro {
        match m {
            Micro::Choose { fields } => {
                overwritten.extend(fields.iter().cloned());
            }
            Micro::Hear { field, from } => {
                if matches!(from, super::Heard::Delivered)
                    && !overwritten.contains(super::DELIVERED)
                {
                    reads.insert(super::DELIVERED.to_owned());
                }
                overwritten.insert(field.clone());
            }
            Micro::Branch { cond, .. } => {
                let mut fs = BTreeSet::new();
                cond.fields(&mut fs);
                for f in fs {
                    if !overwritten.contains(&f) {
                        reads.insert(f);
                    }
                }
            }
            Micro::IterStart {
                resets,
                choose,
                element,
            } => {
                overwritten.extend(resets.iter().cloned());
                overwritten.extend(choose.iter().cloned());
                if let Some((f, _)) = element
                    && !overwritten.contains(f)
                {
                    reads.insert(f.clone());
                }
            }
            Micro::Run { stmt, outcome } => {
                let mut fs = BTreeSet::new();
                stmts[*stmt].used_fields(&mut fs);
                for f in fs {
                    if !overwritten.contains(&f) {
                        reads.insert(f);
                    }
                }
                match &stmts[*stmt].kind {
                    StmtKind::Read {
                        field,
                        nums,
                        slot,
                        pick,
                        ..
                    } => {
                        if let Some(f) = field {
                            overwritten.insert(f.clone());
                        }
                        if *outcome == Outcome::Hit {
                            for (_, nf) in nums {
                                overwritten.insert(nf.clone());
                            }
                            if *pick && let Some(sf) = slot {
                                overwritten.insert(sf.clone());
                            }
                        }
                    }
                    StmtKind::ReadMany { field, .. }
                    | StmtKind::Write { field, .. }
                    | StmtKind::Claim { field } => {
                        if let Some(f) = field {
                            overwritten.insert(f.clone());
                        }
                    }
                    _ => {}
                }
            }
            _ => {}
        }
    }
    reads
}

/// Fields read by `action` (across all `Micro::Run` statements and branches).
fn action_read_fields(stmts: &[Stmt], action: &Action) -> BTreeSet<String> {
    let mut used = BTreeSet::new();
    for m in &action.micro {
        match m {
            Micro::Run { stmt, .. } => stmts[*stmt].used_fields(&mut used),
            Micro::Branch { cond, .. } => cond.fields(&mut used),
            Micro::IterStart {
                element: Some((f, _)),
                ..
            } => {
                used.insert(f.clone());
            }
            Micro::Hear {
                from: super::Heard::Delivered,
                ..
            } => {
                used.insert(super::DELIVERED.to_owned());
            }
            _ => {}
        }
    }
    used
}

/// Fields written (or narrowed) by `action`.
fn action_written_fields(stmts: &[Stmt], action: &Action) -> BTreeSet<String> {
    let mut written = BTreeSet::new();
    for m in &action.micro {
        match m {
            Micro::Choose { fields } => written.extend(fields.iter().cloned()),
            Micro::Hear { field, .. } => {
                written.insert(field.clone());
            }
            Micro::IterStart {
                resets,
                choose,
                element,
            } => {
                written.extend(resets.iter().cloned());
                written.extend(choose.iter().cloned());
                if element.is_some() {
                    written.insert(KNOWN.to_owned());
                }
            }
            Micro::Branch { narrows, .. } if !narrows.is_empty() => {
                written.insert(KNOWN.to_owned());
            }
            Micro::Run { stmt, outcome } => match &stmts[*stmt].kind {
                StmtKind::Read {
                    field,
                    nums,
                    slot,
                    pick,
                    throws,
                    ..
                } => {
                    if let Some(f) = field {
                        written.insert(f.clone());
                    }
                    if *outcome == Outcome::Hit {
                        for (_, nf) in nums {
                            written.insert(nf.clone());
                        }
                        if *pick && let Some(sf) = slot {
                            written.insert(sf.clone());
                        }
                        if *throws {
                            written.insert(KNOWN.to_owned());
                        }
                    }
                }
                StmtKind::ReadMany { field, .. } | StmtKind::Claim { field } => {
                    if let Some(f) = field {
                        written.insert(f.clone());
                    }
                }
                StmtKind::Write { field, .. } => {
                    if let Some(f) = field {
                        written.insert(f.clone());
                    }
                    if *outcome == Outcome::Hit {
                        written.insert(KNOWN.to_owned());
                    }
                }
                StmtKind::Havoc => {
                    written.insert(KNOWN.to_owned());
                }
                _ => {}
            },
            _ => {}
        }
    }
    written
}

/// Whether `inc` is a non-mutating row-locking prefix (`from -> u`) that holds
/// `rowLock = me` at `u` without mutating any other shared variable or raising
/// any event.
fn is_row_locking_prefix(stmts: &[Stmt], inc: &Action) -> bool {
    if !leaves_tx_open(stmts, inc) {
        return false;
    }
    let mut locked_row = false;
    for m in &inc.micro {
        match m {
            Micro::Run { stmt, outcome } => {
                let s = &stmts[*stmt];
                if !s.in_tx || s.atomic || s.parent {
                    return false;
                }
                match (&s.kind, outcome) {
                    (StmtKind::LockRow { .. }, Outcome::Locked) => locked_row = true,
                    (
                        StmtKind::Read {
                            rewritten: false, ..
                        },
                        Outcome::Hit | Outcome::Miss,
                    )
                    | (StmtKind::ReadMany { .. }, Outcome::Hit | Outcome::Miss) => {}
                    _ => return false,
                }
            }
            Micro::Choose { .. } | Micro::Branch { .. } | Micro::Throw => {}
            _ => return false,
        }
    }
    locked_row
}

/// Whether `out` (`u -> to`) can soundly merge onto a row-locking prefix ending
/// at `u` in a single-row model without advisory/value-lock interference.
fn is_mergeable_locked_continuation(stmts: &[Stmt], out: &Action, u: usize) -> bool {
    if out.to == Some(u) {
        return false;
    }
    let mut has_run = false;
    for m in &out.micro {
        match m {
            Micro::Run { stmt, .. } => {
                has_run = true;
                let s = &stmts[*stmt];
                if !s.in_tx || s.atomic || s.parent {
                    return false;
                }
                if !matches!(
                    s.kind,
                    StmtKind::Read {
                        rewritten: false,
                        ..
                    } | StmtKind::ReadMany { .. }
                        | StmtKind::Write {
                            rewritten: false,
                            ..
                        }
                        | StmtKind::LockRow { .. }
                ) {
                    return false;
                }
            }
            Micro::Choose { .. } | Micro::Branch { .. } | Micro::TxEnd { .. } | Micro::Throw => {}
            _ => return false,
        }
    }
    has_run
}

/// Merges non-mutating row-locking transaction prefixes (`LockRow(Locked)` plus
/// any locked `Read`/`ReadMany`) with every outgoing continuation from `u` when
/// `can_merge_locked` holds (`docs/model.md`, "Row-locked transaction prefix
/// merging").
fn merge_row_locked_steps(proc: &mut Proc) -> bool {
    const MAX_PRODUCT: usize = 16;
    let pcs: BTreeSet<usize> = proc.actions.iter().filter_map(|a| a.to).collect();
    for u in pcs {
        let outs: Vec<Action> = proc
            .actions
            .iter()
            .filter(|a| a.from == Some(u))
            .cloned()
            .collect();
        if outs.is_empty()
            || !outs
                .iter()
                .all(|out| is_mergeable_locked_continuation(&proc.stmts, out, u))
        {
            continue;
        }
        let out_reads: Vec<BTreeSet<String>> = outs
            .iter()
            .map(|out| action_reads_before_write(&proc.stmts, out))
            .collect();
        let out_writes: Vec<BTreeSet<String>> = outs
            .iter()
            .map(|out| action_written_fields(&proc.stmts, out))
            .collect();
        let mergeable_idx: BTreeSet<usize> = proc
            .actions
            .iter()
            .enumerate()
            .filter_map(|(i, inc)| {
                if inc.to != Some(u)
                    || inc.from == Some(u)
                    || !is_row_locking_prefix(&proc.stmts, inc)
                {
                    return None;
                }
                let inc_narrows_known = inc.micro.iter().any(|m| match m {
                    Micro::Branch { narrows, .. } => !narrows.is_empty(),
                    Micro::Run { stmt, outcome } => {
                        *outcome == Outcome::Hit
                            && matches!(proc.stmts[*stmt].kind, StmtKind::Read { throws: true, .. })
                    }
                    _ => false,
                });
                let inc_writes = action_written_fields(&proc.stmts, inc);
                let resets_ok = outs.iter().zip(&out_reads).all(|(_, reads)| {
                    inc.resets.iter().all(|r| {
                        if r == KNOWN {
                            !inc_narrows_known
                        } else {
                            !reads.contains(r) || (inc.from.is_none() && !inc_writes.contains(r))
                        }
                    })
                });
                resets_ok.then_some(i)
            })
            .collect();
        if mergeable_idx.is_empty() || mergeable_idx.len() * outs.len() > MAX_PRODUCT {
            continue;
        }
        let mut next = Vec::with_capacity(proc.actions.len() + mergeable_idx.len() * outs.len());
        for (i, a) in proc.actions.drain(..).enumerate() {
            if !mergeable_idx.contains(&i) {
                next.push(a);
                continue;
            }
            for (out, written_by_out) in outs.iter().zip(&out_writes) {
                let mut micro = a.micro.clone();
                micro.extend(out.micro.iter().cloned());
                let resets = if out.to.is_none() {
                    Vec::new()
                } else {
                    let mut rs: Vec<String> = a
                        .resets
                        .iter()
                        .filter(|r| !written_by_out.contains(*r))
                        .cloned()
                        .chain(out.resets.iter().cloned())
                        .collect();
                    rs.sort();
                    rs.dedup();
                    rs
                };
                next.push(Action {
                    id: 0,
                    from: a.from,
                    stmt: out.stmt,
                    micro,
                    to: out.to,
                    resets,
                });
            }
        }
        proc.actions = next;
        dedup_actions(proc);
        drop_unreachable_pcs(proc);
        return true;
    }
    false
}

/// Partition refinement (exact strong bisimulation) merging non-idle PCs that
/// have identical outgoing `(stmt, micro, target_class, resets)` sets.
fn merge_bisimilar_pcs(proc: &mut Proc) -> bool {
    let pcs: Vec<usize> = proc
        .actions
        .iter()
        .flat_map(|a| [a.from, a.to])
        .flatten()
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    if pcs.len() < 2 {
        return false;
    }
    let mut class: BTreeMap<usize, usize> = pcs.iter().map(|&u| (u, 0)).collect();
    loop {
        let mut reps: Vec<usize> = Vec::new();
        let mut next_class: BTreeMap<usize, usize> = BTreeMap::new();
        for &u in &pcs {
            let u_outs: Vec<&Action> = proc.actions.iter().filter(|a| a.from == Some(u)).collect();
            let found = reps.iter().position(|&rep| {
                if class[&rep] != class[&u] {
                    return false;
                }
                let r_outs: Vec<&Action> = proc
                    .actions
                    .iter()
                    .filter(|a| a.from == Some(rep))
                    .collect();
                u_outs.len() == r_outs.len()
                    && u_outs.iter().all(|ua| {
                        r_outs.iter().any(|ra| {
                            actions_equiv(
                                &proc.stmts,
                                ua,
                                ra,
                                ua.to.and_then(|t| class.get(&t).copied()),
                                ra.to.and_then(|t| class.get(&t).copied()),
                            )
                        })
                    })
                    && r_outs.iter().all(|ra| {
                        u_outs.iter().any(|ua| {
                            actions_equiv(
                                &proc.stmts,
                                ua,
                                ra,
                                ua.to.and_then(|t| class.get(&t).copied()),
                                ra.to.and_then(|t| class.get(&t).copied()),
                            )
                        })
                    })
            });
            let cid = match found {
                Some(i) => i,
                None => {
                    reps.push(u);
                    reps.len() - 1
                }
            };
            next_class.insert(u, cid);
        }
        let changed = next_class.values().collect::<BTreeSet<_>>().len()
            != class.values().collect::<BTreeSet<_>>().len();
        class = next_class;
        if !changed {
            break;
        }
    }
    let mut rep_for: BTreeMap<usize, usize> = BTreeMap::new();
    for (&u, &c) in &class {
        rep_for.entry(c).or_insert(u);
    }
    if rep_for.len() == pcs.len() {
        return false;
    }
    for a in &mut proc.actions {
        if let Some(u) = a.from {
            a.from = Some(rep_for[&class[&u]]);
        }
        if let Some(v) = a.to
            && let Some(&c) = class.get(&v)
        {
            a.to = Some(rep_for[&c]);
        }
    }
    dedup_actions(proc);
    true
}

/// Redirects incoming edges that reset every local field into an idle-subsumed
/// PC `n` directly to `idle` (`None`), and drops `n` when unreachable.
///
/// A non-idle PC `n` is idle-subsumed when no incoming edge leaves a
/// transaction open, no outgoing action is a `Commit`, and every outgoing
/// action from `n` already exists with identical semantics from `idle`.
fn collapse_idle_subsumed(proc: &mut Proc) -> bool {
    let field_names: BTreeSet<&str> = proc.fields.iter().map(|f| f.name.as_str()).collect();
    let idle_outs: Vec<&Action> = proc.actions.iter().filter(|a| a.from.is_none()).collect();
    if idle_outs.is_empty() {
        return false;
    }
    let pcs: BTreeSet<usize> = proc.actions.iter().filter_map(|a| a.from).collect();
    let mut subsumed = BTreeSet::new();
    for n in pcs {
        if proc
            .actions
            .iter()
            .any(|inc| inc.to == Some(n) && leaves_tx_open(&proc.stmts, inc))
        {
            continue;
        }
        let n_outs: Vec<&Action> = proc.actions.iter().filter(|a| a.from == Some(n)).collect();
        if n_outs.is_empty() {
            continue;
        }
        if n_outs
            .iter()
            .any(|a| matches!(proc.stmts[a.stmt].kind, StmtKind::Commit { .. }))
        {
            continue;
        }
        let all_in_idle = n_outs.iter().all(|na| {
            let mapped_to = if na.to == Some(n) { None } else { na.to };
            idle_outs
                .iter()
                .any(|ia| actions_equiv(&proc.stmts, na, ia, mapped_to, ia.to))
        });
        if all_in_idle {
            subsumed.insert(n);
        }
    }
    if subsumed.is_empty() {
        return false;
    }
    let mut changed = false;
    for a in &mut proc.actions {
        if let Some(n) = a.to
            && subsumed.contains(&n)
            && field_names.iter().all(|f| a.resets.iter().any(|r| r == f))
        {
            a.to = None;
            changed = true;
        }
    }
    if changed {
        dedup_actions(proc);
        drop_unreachable_pcs(proc);
    }
    changed
}

/// Whether `a` ending at `idle` (`a.to.is_none()`) neither mutates any shared
/// variable nor raises any event when executed from an idle/lock-free state.
fn is_pure_stutter_to_idle(stmts: &[Stmt], a: &Action) -> bool {
    a.to.is_none()
        && !leaves_tx_open(stmts, a)
        && !a
            .micro
            .iter()
            .any(|m| matches!(m, Micro::Pause | Micro::Hear { .. }))
        && a.micro.iter().all(|m| match m {
            Micro::Branch { cond, .. } => {
                let mut has_elapsed = false;
                cond.visit(&mut |leaf| {
                    if matches!(leaf, PCond::Elapsed { .. }) {
                        has_elapsed = true;
                    }
                });
                !has_elapsed
            }
            Micro::Run { stmt, outcome } => {
                let s = &stmts[*stmt];
                !s.atomic
                    && matches!(
                        (&s.kind, outcome),
                        (
                            StmtKind::Read { .. }
                                | StmtKind::ReadMany { .. }
                                | StmtKind::LockRow { .. }
                                | StmtKind::LockKey { .. }
                                | StmtKind::LockVal { .. },
                            _
                        ) | (
                            StmtKind::Write { .. }
                                | StmtKind::Create { .. }
                                | StmtKind::Claim { .. },
                            Outcome::Miss
                        )
                    )
            }
            _ => true,
        })
}

/// Removes pure `idle -> idle` non-mutating stutter actions, which neither
/// modify any shared variable nor raise any event.
fn drop_idle_stutters(proc: &mut Proc) {
    let has_tx_local = proc
        .fields
        .iter()
        .any(|f| matches!(f.kind, FieldKind::Delta | FieldKind::Pend));
    let is_stutter = |a: &Action| {
        a.from.is_none()
            && is_pure_stutter_to_idle(&proc.stmts, a)
            && !(has_tx_local
                && a.micro
                    .iter()
                    .any(|m| matches!(m, Micro::TxEnd { commit: true, .. })))
    };
    let all_stutter = proc.actions.iter().all(is_stutter);
    if all_stutter {
        return;
    }
    proc.actions.retain(|a| !is_stutter(a));
}

/// Drops local fields no remaining action reads, including `known` when no
/// remaining `Write Hit` can ever observe `l.known != States`.
fn prune_unused_fields(proc: &mut Proc, promise: bool, states_len: usize) {
    let mut used = BTreeSet::new();
    for a in &proc.actions {
        used.extend(action_read_fields(&proc.stmts, a));
    }
    // Keep `took`, `dlt_*`, `pend*` if they were in `proc.fields`.
    for f in &proc.fields {
        if matches!(f.kind, FieldKind::Took | FieldKind::Delta | FieldKind::Pend) {
            used.insert(f.name.clone());
        }
    }
    // Keep `known` only when some remaining `Write Hit` may observe `known != States`.
    if !promise && proc.fields.iter().any(|f| f.name == KNOWN) {
        let non_default_known_carried = proc
            .actions
            .iter()
            .any(|a| a.to.is_some() && !a.resets.iter().any(|r| r == KNOWN));
        let narrowed_before_write = proc.actions.iter().any(|a| {
            let mut narrowed = false;
            for m in &a.micro {
                match m {
                    Micro::Branch { narrows, .. } if !narrows.is_empty() => narrowed = true,
                    Micro::IterStart {
                        element: Some(_), ..
                    } => narrowed = true,
                    Micro::Run { stmt, outcome }
                        if *outcome == Outcome::Hit
                            && matches!(
                                &proc.stmts[*stmt].kind,
                                StmtKind::Read {
                                    throws: true,
                                    filter,
                                    ..
                                } if filter.len() < states_len
                            ) =>
                    {
                        narrowed = true;
                    }
                    Micro::Run { stmt, outcome }
                        if *outcome == Outcome::Hit
                            && matches!(proc.stmts[*stmt].kind, StmtKind::Write { .. }) =>
                    {
                        return narrowed;
                    }
                    _ => {}
                }
            }
            false
        });
        let has_write_hit = proc.actions.iter().any(|a| {
            a.micro.iter().any(|m| {
                matches!(
                    m,
                    Micro::Run {
                        stmt,
                        outcome: Outcome::Hit
                    } if matches!(proc.stmts[*stmt].kind, StmtKind::Write { .. })
                )
            })
        });
        if has_write_hit && (non_default_known_carried || narrowed_before_write) {
            used.insert(KNOWN.to_owned());
        }
    }

    proc.fields.retain(|f| used.contains(&f.name));
    for a in &mut proc.actions {
        a.resets.retain(|r| used.contains(r));
        for m in &mut a.micro {
            match m {
                Micro::Choose { fields } => fields.retain(|f| used.contains(f)),
                Micro::IterStart { resets, choose, .. } => {
                    resets.retain(|f| used.contains(f));
                    choose.retain(|f| used.contains(f));
                }
                _ => {}
            }
        }
        a.micro.retain(|m| match m {
            Micro::Choose { fields } => !fields.is_empty(),
            Micro::Hear {
                from: super::Heard::Delivered,
                ..
            } => true,
            Micro::Hear { field, .. } => used.contains(field),
            _ => true,
        });
    }
    for s in &mut proc.stmts {
        if let StmtKind::Read { field, .. }
        | StmtKind::ReadMany { field, .. }
        | StmtKind::Write { field, .. }
        | StmtKind::Claim { field } = &mut s.kind
            && field.as_ref().is_some_and(|f| !used.contains(f))
        {
            *field = None;
        }
        if let StmtKind::Read {
            nums, slot, pick, ..
        } = &mut s.kind
        {
            nums.retain(|(_, f)| used.contains(f));
            if *pick && slot.as_ref().is_some_and(|f| !used.contains(f)) {
                *slot = None;
                *pick = false;
            }
        }
    }
}

/// Whether every transaction in `procs` completes in a single step without
/// holding locks across steps, without pending counters/messages/claims/deltas
/// or pauses, and without rolling back a write/create/havoc in the same step.
/// When true, `rowLock = NONE` and `committed = status` hold at every state
/// boundary, so transaction state variables can be omitted while keeping
/// `stmt.in_tx` and `Micro::TxEnd` intact for trace formatting.
pub(super) fn all_txs_single_step(procs: &[Proc]) -> bool {
    procs.iter().all(|p| {
        p.actions.iter().all(|a| {
            let runs: Vec<(&Stmt, Outcome)> = a
                .micro
                .iter()
                .filter_map(|m| match m {
                    Micro::Run { stmt, outcome } => Some((&p.stmts[*stmt], *outcome)),
                    _ => None,
                })
                .collect();
            let any_in_tx = runs.iter().any(|(s, _)| s.in_tx);
            if !any_in_tx {
                return !a
                    .micro
                    .iter()
                    .any(|m| matches!(m, Micro::TxEnd { .. } | Micro::Pause));
            }
            if !runs.iter().all(|(s, _)| s.in_tx) || leaves_tx_open(&p.stmts, a) {
                return false;
            }
            if runs.iter().any(|(s, _)| {
                matches!(
                    s.kind,
                    StmtKind::Commit { .. }
                        | StmtKind::Child { .. }
                        | StmtKind::Message
                        | StmtKind::Claim { .. }
                        | StmtKind::Write {
                            rewritten: true,
                            ..
                        }
                        | StmtKind::Read {
                            rewritten: true,
                            ..
                        }
                )
            }) {
                return false;
            }
            let rolls_back = a
                .micro
                .iter()
                .any(|m| matches!(m, Micro::TxEnd { commit: false, .. }));
            let rolls_back_write = rolls_back
                && runs.iter().any(|(s, outcome)| {
                    matches!(
                        (&s.kind, outcome),
                        (
                            StmtKind::Write { .. } | StmtKind::Create { .. },
                            Outcome::Hit
                        ) | (StmtKind::Havoc, _)
                    )
                });
            !rolls_back_write
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ir::Loc;

    fn dummy_loc(line: u32) -> Loc {
        Loc {
            file: "test.ts".into(),
            line,
            column: 1,
        }
    }

    #[test]
    fn merge_bisimilar_pcs_does_not_conflate_sink_pc_with_idle() {
        let write_stmt = Stmt {
            kind: StmtKind::Write {
                field: None,
                filter: vec!["A".into()],
                to: Vals::One("B".into()),
                set: vec![],
                sets: vec![],
                bulk: false,
                throws: false,
                slot: None,
                rewritten: false,
                matches: vec![],
                same_as: None,
                stamp: None,
            },
            at: dummy_loc(1),
            via: vec![],
            in_tx: false,
            atomic: false,
            needs_born: false,
            needs_set: None,
            parent: false,
            in_loop: false,
            places: vec![],
        };
        let mut proc = Proc {
            pid: 1,
            id: "P".into(),
            fields: vec![],
            stmts: vec![write_stmt],
            actions: vec![
                // idle -> 1 and idle -> 2
                Action {
                    id: 1,
                    from: None,
                    stmt: 0,
                    micro: vec![Micro::Run {
                        stmt: 0,
                        outcome: Outcome::Hit,
                    }],
                    to: Some(1),
                    resets: vec![],
                },
                Action {
                    id: 2,
                    from: None,
                    stmt: 0,
                    micro: vec![Micro::Run {
                        stmt: 0,
                        outcome: Outcome::Miss,
                    }],
                    to: Some(2),
                    resets: vec![],
                },
                // PC 1 transitions to `idle` (`None`)
                Action {
                    id: 3,
                    from: Some(1),
                    stmt: 0,
                    micro: vec![Micro::Run {
                        stmt: 0,
                        outcome: Outcome::Hit,
                    }],
                    to: None,
                    resets: vec![],
                },
                // PC 2 transitions to sink PC 99 (no outgoing actions)
                Action {
                    id: 4,
                    from: Some(2),
                    stmt: 0,
                    micro: vec![Micro::Run {
                        stmt: 0,
                        outcome: Outcome::Hit,
                    }],
                    to: Some(99),
                    resets: vec![],
                },
            ],
        };
        assert!(
            !merge_bisimilar_pcs(&mut proc),
            "PC transitioning to idle must never merge with PC transitioning to a sink PC"
        );
    }

    #[test]
    fn bypass_unobserved_reads_keeps_miss_when_needs_born_not_dominated() {
        let read_stmt = Stmt {
            kind: StmtKind::Read {
                field: Some("b_r".into()),
                nums: vec![],
                filter: vec!["A".into()],
                throws: false,
                slot: None,
                pick: false,
                matches: vec![],
                exact: false,
                other: false,
                rewritten: false,
            },
            at: dummy_loc(1),
            via: vec![],
            in_tx: false,
            atomic: false,
            needs_born: true,
            needs_set: None,
            parent: false,
            in_loop: false,
            places: vec![],
        };
        let event_stmt = Stmt {
            kind: StmtKind::Event {
                counter: 0,
                key: None,
            },
            at: dummy_loc(2),
            via: vec![],
            in_tx: false,
            atomic: false,
            needs_born: false,
            needs_set: None,
            parent: false,
            in_loop: false,
            places: vec![],
        };
        let mut proc = Proc {
            pid: 1,
            id: "P".into(),
            fields: vec![super::super::Field {
                name: "b_r".into(),
                kind: FieldKind::Bind,
            }],
            stmts: vec![read_stmt, event_stmt],
            actions: vec![
                Action {
                    id: 1,
                    from: None,
                    stmt: 0,
                    micro: vec![Micro::Run {
                        stmt: 0,
                        outcome: Outcome::Miss,
                    }],
                    to: Some(1),
                    resets: vec!["b_r".into()],
                },
                Action {
                    id: 2,
                    from: Some(1),
                    stmt: 1,
                    micro: vec![Micro::Run {
                        stmt: 1,
                        outcome: Outcome::Hit,
                    }],
                    to: None,
                    resets: vec![],
                },
            ],
        };
        assert!(
            !bypass_unobserved_reads(&mut proc, &["A".into()], false),
            "Miss of a needs_born read must not bypass into a target lacking needs_born"
        );
        assert_eq!(proc.actions.len(), 2);
    }

    #[test]
    fn hit_target_dominates_read_rejects_absent_only_miss_and_other() {
        let silent_read = Stmt {
            kind: StmtKind::Read {
                field: Some("b_r".into()),
                nums: vec![],
                filter: vec!["A".into(), "B".into()],
                throws: false,
                slot: None,
                pick: false,
                matches: vec![],
                exact: false,
                other: false,
                rewritten: false,
            },
            at: dummy_loc(1),
            via: vec![],
            in_tx: false,
            atomic: false,
            needs_born: false,
            needs_set: None,
            parent: false,
            in_loop: false,
            places: vec![],
        };
        let rewritten_read = Stmt {
            kind: StmtKind::Read {
                field: Some("b_agg".into()),
                nums: vec![],
                filter: vec!["A".into(), "B".into()],
                throws: false,
                slot: None,
                pick: false,
                matches: vec![],
                exact: false,
                other: false,
                rewritten: true,
            },
            at: dummy_loc(2),
            via: vec![],
            in_tx: false,
            atomic: false,
            needs_born: false,
            needs_set: None,
            parent: false,
            in_loop: false,
            places: vec![],
        };
        let write_stmt = Stmt {
            kind: StmtKind::Write {
                field: None,
                filter: vec!["A".into()],
                to: Vals::One("B".into()),
                set: vec![],
                sets: vec![],
                bulk: false,
                throws: false,
                slot: None,
                rewritten: false,
                matches: vec![],
                same_as: None,
                stamp: None,
            },
            at: dummy_loc(3),
            via: vec![],
            in_tx: false,
            atomic: false,
            needs_born: false,
            needs_set: None,
            parent: false,
            in_loop: false,
            places: vec![],
        };
        let mut proc = Proc {
            pid: 1,
            id: "P".into(),
            fields: vec![
                super::super::Field {
                    name: "b_r".into(),
                    kind: FieldKind::Bind,
                },
                super::super::Field {
                    name: "b_agg".into(),
                    kind: FieldKind::Bind,
                },
            ],
            stmts: vec![silent_read, rewritten_read, write_stmt],
            actions: vec![
                Action {
                    id: 1,
                    from: None,
                    stmt: 0,
                    micro: vec![Micro::Run {
                        stmt: 0,
                        outcome: Outcome::Hit,
                    }],
                    to: Some(1),
                    resets: vec!["b_r".into()],
                },
                Action {
                    id: 2,
                    from: Some(1),
                    stmt: 1,
                    micro: vec![Micro::Run {
                        stmt: 1,
                        outcome: Outcome::Miss,
                    }],
                    to: Some(2),
                    resets: vec!["b_agg".into()],
                },
                Action {
                    id: 3,
                    from: Some(2),
                    stmt: 2,
                    micro: vec![Micro::Run {
                        stmt: 2,
                        outcome: Outcome::Hit,
                    }],
                    to: None,
                    resets: vec![],
                },
            ],
        };
        assert!(
            !bypass_unobserved_reads(&mut proc, &["A".into(), "B".into()], false),
            "Hit silent read must not bypass into an absent-only rewritten Read Miss"
        );
        assert_eq!(proc.actions.len(), 3);
    }

    #[test]
    fn cmp_implied_by_checks_integer_and_decimal_implications() {
        let z = NExpr::Lit(0);
        let one = NExpr::Lit(1);
        let inp = NExpr::Input("i_amt".into());
        assert!(cmp_implied_by(CmpOp::Eq, &z, CmpOp::Eq, &z, false));
        assert!(cmp_implied_by(CmpOp::Eq, &z, CmpOp::Le, &z, false));
        assert!(cmp_implied_by(CmpOp::Gt, &z, CmpOp::Ge, &one, false));
        assert!(cmp_implied_by(CmpOp::Ge, &one, CmpOp::Gt, &z, false));
        assert!(!cmp_implied_by(CmpOp::Ge, &z, CmpOp::Gt, &z, false));
        assert!(cmp_implied_by(CmpOp::Ge, &inp, CmpOp::Ge, &inp, false));
        assert!(cmp_implied_by(CmpOp::Eq, &inp, CmpOp::Le, &inp, false));
        // Decimal mode only allows identical operator and expression.
        assert!(cmp_implied_by(CmpOp::Eq, &z, CmpOp::Eq, &z, true));
        assert!(!cmp_implied_by(CmpOp::Eq, &z, CmpOp::Le, &z, true));
        assert!(!cmp_implied_by(CmpOp::Ge, &one, CmpOp::Gt, &z, true));
    }

    #[test]
    fn round1_review_guards_for_decimal_elapsed_slot_and_read_miss() {
        // #1: decimal Read.matches must not be bypassed by analyze_idle_read.
        let dec_read = Stmt {
            kind: StmtKind::Read {
                field: Some("b_r".into()),
                nums: vec![],
                filter: vec!["OPEN".into()],
                throws: true,
                slot: Some("s_id".into()),
                pick: false,
                matches: vec![(0, CmpOp::Gt, NExpr::Lit(0))],
                exact: false,
                other: false,
                rewritten: false,
            },
            at: dummy_loc(1),
            via: vec![],
            in_tx: true,
            atomic: false,
            needs_born: false,
            needs_set: None,
            parent: false,
            in_loop: false,
            places: vec![],
        };
        let dec_proc = Proc {
            pid: 1,
            id: "Wallet.close".into(),
            fields: vec![
                super::super::Field {
                    name: "b_r".into(),
                    kind: FieldKind::Bind,
                },
                super::super::Field {
                    name: "s_id".into(),
                    kind: FieldKind::Slot,
                },
            ],
            stmts: vec![dec_read],
            actions: vec![Action {
                id: 1,
                from: None,
                stmt: 0,
                micro: vec![
                    Micro::Choose {
                        fields: vec!["s_id".into()],
                    },
                    Micro::Run {
                        stmt: 0,
                        outcome: Outcome::Hit,
                    },
                ],
                to: Some(1),
                resets: vec!["b_r".into()],
            }],
        };
        let states = vec!["OPEN".into(), "DONE".into()];
        assert!(
            analyze_idle_read(&dec_proc, &states, true, &dec_proc.actions[0]).is_none(),
            "decimal Read.matches must be rejected by analyze_idle_read"
        );
        assert!(
            analyze_idle_read(&dec_proc, &states, false, &dec_proc.actions[0]).is_some(),
            "non-decimal Read.matches remains eligible"
        );

        // #2: Read(Hit) + Branch(PCond::Elapsed) mutates lease clock and is not a stutter.
        let elapsed_action = Action {
            id: 1,
            from: None,
            stmt: 0,
            micro: vec![
                Micro::Run {
                    stmt: 0,
                    outcome: Outcome::Hit,
                },
                Micro::Branch {
                    cond: PCond::Elapsed {
                        hit: "b_r".into(),
                        level: "b_r_f_at".into(),
                        need: 1,
                    },
                    value: true,
                    narrows: vec![],
                    at: dummy_loc(2),
                },
            ],
            to: None,
            resets: vec![],
        };
        assert!(
            !is_pure_stutter_to_idle(&dec_proc.stmts, &elapsed_action),
            "Branch with PCond::Elapsed mutates lease time and must not be dropped as stutter"
        );

        // #3: Multi-row Read(Miss) with needs_born + required_slot must not bypass.
        let slot_miss_read = Stmt {
            kind: StmtKind::Read {
                field: Some("b_r".into()),
                nums: vec![],
                filter: vec!["OPEN".into(), "DONE".into()],
                throws: false,
                slot: Some("s1".into()),
                pick: false,
                matches: vec![],
                exact: false,
                other: false,
                rewritten: false,
            },
            at: dummy_loc(10),
            via: vec![],
            in_tx: false,
            atomic: false,
            needs_born: true,
            needs_set: None,
            parent: false,
            in_loop: false,
            places: vec![],
        };
        let other_slot_write = Stmt {
            kind: StmtKind::Write {
                field: None,
                filter: vec!["OPEN".into()],
                to: Vals::One("DONE".into()),
                set: vec![],
                sets: vec![],
                bulk: false,
                throws: false,
                slot: Some("s2".into()),
                rewritten: false,
                matches: vec![],
                same_as: None,
                stamp: None,
            },
            at: dummy_loc(11),
            via: vec![],
            in_tx: false,
            atomic: false,
            needs_born: true,
            needs_set: None,
            parent: false,
            in_loop: false,
            places: vec![],
        };
        let mut slot_proc = Proc {
            pid: 1,
            id: "P".into(),
            fields: vec![
                super::super::Field {
                    name: "b_r".into(),
                    kind: FieldKind::Bind,
                },
                super::super::Field {
                    name: "s1".into(),
                    kind: FieldKind::Slot,
                },
                super::super::Field {
                    name: "s2".into(),
                    kind: FieldKind::Slot,
                },
            ],
            stmts: vec![slot_miss_read, other_slot_write],
            actions: vec![
                Action {
                    id: 1,
                    from: None,
                    stmt: 0,
                    micro: vec![
                        Micro::Choose {
                            fields: vec!["s1".into(), "s2".into()],
                        },
                        Micro::Run {
                            stmt: 0,
                            outcome: Outcome::Miss,
                        },
                    ],
                    to: Some(1),
                    resets: vec!["b_r".into()],
                },
                Action {
                    id: 2,
                    from: Some(1),
                    stmt: 1,
                    micro: vec![Micro::Run {
                        stmt: 1,
                        outcome: Outcome::Hit,
                    }],
                    to: None,
                    resets: vec![],
                },
            ],
        };
        assert!(
            !bypass_unobserved_reads(&mut slot_proc, &states, false),
            "needs_born Read(Miss) on a specific slot must not bypass"
        );

        // #4: Read(Miss) only writes `field`, not `nums` or `pick` `slot`.
        let num_read = Stmt {
            kind: StmtKind::Read {
                field: Some("b_r".into()),
                nums: vec![(0, "n_amt".into())],
                filter: vec!["OPEN".into()],
                throws: false,
                slot: Some("s_pick".into()),
                pick: true,
                matches: vec![],
                exact: false,
                other: false,
                rewritten: false,
            },
            at: dummy_loc(20),
            via: vec![],
            in_tx: true,
            atomic: false,
            needs_born: false,
            needs_set: None,
            parent: false,
            in_loop: false,
            places: vec![],
        };
        let miss_act = Action {
            id: 1,
            from: Some(1),
            stmt: 0,
            micro: vec![Micro::Run {
                stmt: 0,
                outcome: Outcome::Miss,
            }],
            to: Some(2),
            resets: vec![],
        };
        let written = action_written_fields(&[num_read], &miss_act);
        assert!(written.contains("b_r"));
        assert!(!written.contains("n_amt"));
        assert!(!written.contains("s_pick"));
    }
}
