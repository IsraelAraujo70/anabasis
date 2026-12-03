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
    Action, FieldKind, KNOWN, Micro, NO_ROW, Outcome, PRESENT, Proc, Stmt, StmtKind, Vals,
};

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

/// Applies sound check-only CFG and action reductions to `proc` to fixpoint.
pub(super) fn reduce_proc(proc: &mut Proc, states: &[String], promise: bool, has_lease: bool) {
    if proc.actions.is_empty() {
        return;
    }
    let all_states: BTreeSet<String> = states.iter().cloned().collect();
    for _ in 0..16 {
        let mut changed = false;
        if !promise {
            changed |= tighten_known_resets(proc, &all_states);
        }
        changed |= bypass_unobserved_reads(proc, states);
        changed |= merge_bisimilar_pcs(proc);
        if !has_lease {
            changed |= collapse_idle_subsumed(proc);
        }
        if !changed {
            break;
        }
    }
    drop_idle_miss_stutters(proc);
    prune_unused_fields(proc, promise);
    for (i, a) in proc.actions.iter_mut().enumerate() {
        a.id = i + 1;
    }
}

/// Whether `action` leaves a transaction open at its destination PC.
pub(super) fn leaves_tx_open(stmts: &[Stmt], action: &Action) -> bool {
    let stmt = &stmts[action.stmt];
    (stmt.in_tx
        && !action
            .micro
            .iter()
            .any(|m| matches!(m, Micro::TxEnd { .. })))
        || action.micro.iter().any(|m| matches!(m, Micro::Pause))
}

fn action_outcome(action: &Action) -> Option<Outcome> {
    action.micro.iter().find_map(|m| match m {
        Micro::Run { outcome, .. } => Some(*outcome),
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
            let mut add = BTreeSet::new();
            let stmt = &proc.stmts[a.stmt];
            match (&stmt.kind, action_outcome(a)) {
                (StmtKind::Write { filter, .. }, Some(Outcome::Hit)) => {
                    add.extend(filter.iter().cloned());
                }
                (StmtKind::Havoc, _) => {}
                _ => {
                    if let Some(v) = a.to
                        && !a.resets.iter().any(|r| r == KNOWN)
                        && let Some(next) = needed.get(&v)
                    {
                        add.extend(next.iter().cloned());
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
            let s = &proc.stmts[a.stmt];
            if s.parent {
                return false;
            }
            if !matches!(
                s.kind,
                StmtKind::Write { .. } | StmtKind::Read { .. } | StmtKind::LockRow { .. }
            ) {
                return false;
            }
            let outcome = action_outcome(a);
            if outcome == Some(Outcome::Other) {
                return false;
            }
            if outcome == Some(Outcome::Miss) && a.to.is_some() {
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
            if !proc.stmts[a.stmt].needs_born {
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

/// Bypasses unobserved non-narrowing read steps both from `idle` (`idle -> v`)
/// and at non-idle PCs (`u -> w`), keeping exact reachability and precision.
fn bypass_unobserved_reads(proc: &mut Proc, states: &[String]) -> bool {
    let all_fields: Vec<String> = {
        let mut fs: Vec<String> = proc.fields.iter().map(|f| f.name.clone()).collect();
        fs.sort();
        fs
    };
    let mut changed = false;

    // 1. Silent read actions from `idle`: promote target's actions to `idle`.
    let miss_targets_from_idle: BTreeSet<usize> = proc
        .actions
        .iter()
        .filter(|a| {
            a.from.is_none()
                && is_silent_read(&proc.stmts, states, a)
                && action_outcome(a) == Some(Outcome::Miss)
        })
        .filter_map(|a| {
            let v = a.to?;
            miss_target_dominates_read(proc, &proc.stmts[a.stmt], v).then_some(v)
        })
        .collect();
    let mut promote_from_idle: Vec<usize> = Vec::new();
    let mut drop_indices: BTreeSet<usize> = BTreeSet::new();
    for (idx, a) in proc.actions.iter().enumerate() {
        if a.from.is_some() || !is_silent_read(&proc.stmts, states, a) {
            continue;
        }
        match a.to {
            None => {
                drop_indices.insert(idx);
            }
            Some(v) => {
                // `from == None` starts from `Idle` and `a` only wrote its dead
                // read field, so every field at `v` is at its idle default.
                let ok = (action_outcome(a) == Some(Outcome::Miss)
                    && miss_target_dominates_read(proc, &proc.stmts[a.stmt], v))
                    || miss_targets_from_idle.contains(&v)
                    || hit_target_dominates_read(proc, states, &proc.stmts[a.stmt], v);
                if ok {
                    drop_indices.insert(idx);
                    promote_from_idle.push(v);
                }
            }
        }
    }
    if !drop_indices.is_empty() {
        let mut added = Vec::new();
        for v in promote_from_idle {
            for b in &proc.actions {
                if b.from == Some(v) {
                    let mut copy = b.clone();
                    copy.from = None;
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

/// Removes pure `idle -> idle` `Outcome::Miss` stutter actions, which neither
/// modify any shared variable nor raise any event.
fn drop_idle_miss_stutters(proc: &mut Proc) {
    let all_miss = proc
        .actions
        .iter()
        .all(|a| is_idle_miss_stutter(&proc.stmts, a));
    if all_miss {
        return;
    }
    proc.actions
        .retain(|a| !is_idle_miss_stutter(&proc.stmts, a));
}

fn is_idle_miss_stutter(stmts: &[Stmt], a: &Action) -> bool {
    a.from.is_none()
        && a.to.is_none()
        && !leaves_tx_open(stmts, a)
        && action_outcome(a) == Some(Outcome::Miss)
        && !matches!(stmts[a.stmt].kind, StmtKind::Commit { .. })
}

/// Drops local fields no remaining action reads, including `known` when no
/// remaining `Write Hit` can ever observe `l.known != States`.
fn prune_unused_fields(proc: &mut Proc, promise: bool) {
    let mut used = BTreeSet::new();
    for a in &proc.actions {
        let s = &proc.stmts[a.stmt];
        s.used_fields(&mut used);
        for m in &a.micro {
            match m {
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
            action_outcome(a) == Some(Outcome::Hit)
                && matches!(proc.stmts[a.stmt].kind, StmtKind::Write { .. })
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
            let s = &p.stmts[a.stmt];
            if !s.in_tx {
                return !a
                    .micro
                    .iter()
                    .any(|m| matches!(m, Micro::TxEnd { .. } | Micro::Pause));
            }
            if leaves_tx_open(&p.stmts, a) {
                return false;
            }
            if matches!(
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
            ) {
                return false;
            }
            let rolls_back_write = matches!(
                (&s.kind, action_outcome(a)),
                (
                    StmtKind::Write { .. } | StmtKind::Create { .. },
                    Some(Outcome::Hit)
                ) | (StmtKind::Havoc, _)
            ) && a
                .micro
                .iter()
                .any(|m| matches!(m, Micro::TxEnd { commit: false, .. }));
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
            !bypass_unobserved_reads(&mut proc, &["A".into()]),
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
            !bypass_unobserved_reads(&mut proc, &["A".into(), "B".into()]),
            "Hit silent read must not bypass into an absent-only rewritten Read Miss"
        );
        assert_eq!(proc.actions.len(), 3);
    }
}
