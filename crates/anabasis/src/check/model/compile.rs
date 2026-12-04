//! Compiling one entity or promise from the IR into a [`Model`], including
//! havoc-only process collapse and havoc subsumption.

use std::collections::{BTreeMap, BTreeSet, VecDeque};

use super::proc::{Mode, Outbox, ProcCompiler};
use super::reduce::{ReduceOpts, all_txs_single_step, reduce_proc};
use super::summaries::{
    any_op, exact_read_fields, mutated, promise_fields, refine_fields, resolve_summaries, waits,
};
use super::units::{Unit, in_units, off_grid, proc_ints, promise_ints, widen};
use super::{
    Action, Counter, FieldKind, HavocStep, Heard, IrRef, LeaseModel, Micro, Model, ModelProvider,
    Outcome, PRESENT, ParentModel, Place, Proc, PromiseModel, Stmt, StmtKind, Target,
};
use crate::check::run::{Budget, Over};
use crate::ir::{Entity, Loc, Op, PromiseKind, Provider, Rule, Term, UserPromise};

/// Canonical effect key of a statement inside a stateless havoc-only process:
/// two statements with the same key produce identical TLA+ transitions (modulo
/// their source location), so they collapse into one stateless `idle -> idle`
/// action whose `places` collects every location.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
enum HavocKey {
    Row { parent: bool },
    Count { counter: usize, parent: bool },
    Msg { parent: bool },
}

/// Equivalence class signature for havoc-only processes (`docs/model.md`,
/// "Havoc-only processes").
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
enum HavocShape {
    /// Outside-transaction, lock-free havoc-only processes, canonicalized to
    /// one stateless `idle -> idle` action per distinct `HavocKey`.
    Stateless(Vec<HavocKey>),
    /// Single-row, lock-free, single-transaction havoc-only processes with
    /// uniform isolation and commit/rollback capabilities, canonicalized to
    /// one minimal in-transaction representative.
    CanonicalInTx {
        atomic: bool,
        can_commit: bool,
        can_rollback: bool,
    },
    /// Exact canonical CFG signature for single-row stateful (in-transaction /
    /// mutex-guarded) havoc-only processes that satisfy either the common-mutex
    /// invariant or single-transaction lock-free single-holder invariance.
    StatefulExact(StatefulSig),
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
enum CanonStmtKind {
    Havoc,
    Commit { serializable: bool },
    LockRow { throws: bool },
    LockKey { key: usize },
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct CanonStmt {
    kind: CanonStmtKind,
    in_tx: bool,
    atomic: bool,
    needs_born: bool,
    needs_set: Option<usize>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum CanonOutcome {
    Hit,
    Miss,
    Locked,
    Changed,
}

impl CanonOutcome {
    fn from_outcome(o: Outcome) -> Option<Self> {
        match o {
            Outcome::Hit => Some(CanonOutcome::Hit),
            Outcome::Miss => Some(CanonOutcome::Miss),
            Outcome::Locked => Some(CanonOutcome::Locked),
            Outcome::Changed => Some(CanonOutcome::Changed),
            Outcome::Other => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
enum CanonMicro {
    Run { stmt: usize, outcome: CanonOutcome },
    TxEnd { atomic: bool, commit: bool },
    Pause,
    Throw,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct CanonAction {
    from: Option<usize>,
    stmt: usize,
    micro: Vec<CanonMicro>,
    to: Option<usize>,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct StatefulSig {
    stmts: Vec<CanonStmt>,
    actions: Vec<CanonAction>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CommonMutex {
    RowLock,
    AdvKey(usize),
}

fn is_noop_iter(m: &Micro) -> bool {
    matches!(
        m,
        Micro::IterStart {
            resets,
            choose,
            element: None,
        } if resets.is_empty() && choose.is_empty()
    )
}

fn strip_noop_iters(micro: &[Micro]) -> Vec<&Micro> {
    micro.iter().filter(|m| !is_noop_iter(m)).collect()
}

fn havoc_key(stmt: &Stmt) -> Option<HavocKey> {
    if stmt.in_tx || stmt.atomic || stmt.needs_born || stmt.needs_set.is_some() {
        return None;
    }
    match stmt.kind {
        StmtKind::Havoc => Some(HavocKey::Row {
            parent: stmt.parent,
        }),
        StmtKind::CountHavoc { counter } => Some(HavocKey::Count {
            counter,
            parent: stmt.parent,
        }),
        StmtKind::MsgHavoc => Some(HavocKey::Msg {
            parent: stmt.parent,
        }),
        _ => None,
    }
}

/// Runs equivalent havoc-only processes as one representative per equivalence
/// class, as the model's processes are built:
/// - stateless outside-transaction havoc-only processes collapse by their
///   canonical set of `(StmtKind, parent)` effects;
/// - on single-row models (`rows == 1 && parent.is_none()`), in-transaction
///   havoc-only processes collapse by uniform `(atomic, can_commit,
///   can_rollback)` shape (when lock-free) or by exact canonical CFG when
///   guarded by a common mutex (`rowLock` or a constant/single-row advisory
///   lock) or lock-free single-transaction invariance.
///
/// Each canonical event-emitting statement stands for every matching statement
/// across all collapsed processes ([`Stmt::places`]). Why that keeps every
/// behaviour is in `docs/model.md` ("Havoc-only processes"). Not for a lease's
/// model, where a havoc may take the lease for the run it is in, nor for
/// `conform`, whose traces name every process.
struct Collapse {
    /// Stateful (in-transaction / mutex-guarded) collapsing is restricted to
    /// single-row models without a parent row so two runs can never hold
    /// independent locks on distinct rows.
    stateful_ok: bool,
    /// The canonical process standing for each havoc equivalence class, by its
    /// index in the model.
    shapes: BTreeMap<HavocShape, usize>,
    /// The processes that run as another one: pid and name.
    collapsed: Vec<(usize, String)>,
}

impl Collapse {
    fn new(stateful_ok: bool) -> Self {
        Collapse {
            stateful_ok,
            shapes: BTreeMap::new(),
            collapsed: Vec::new(),
        }
    }

    fn push(&mut self, procs: &mut Vec<Proc>, proc: Proc) {
        let canonical = canonicalize_havoc_only(&proc).or_else(|| {
            if !self.stateful_ok {
                return None;
            }
            canonicalize_in_tx_havoc_only(&proc).or_else(|| canonicalize_stateful_havoc_only(&proc))
        });
        let Some((shape, canon_stmts, canon_actions)) = canonical else {
            procs.push(proc);
            return;
        };
        match self.shapes.get(&shape) {
            Some(&i) => {
                for (kept, s) in procs[i].stmts.iter_mut().zip(canon_stmts) {
                    kept.places.extend(s.places);
                }
                self.collapsed.push((proc.pid, proc.id));
            }
            None => {
                self.shapes.insert(shape, procs.len());
                procs.push(Proc {
                    pid: proc.pid,
                    id: proc.id,
                    stmts: canon_stmts,
                    fields: Vec::new(),
                    actions: canon_actions,
                });
            }
        }
    }

    /// A statement that stands for only one place stays as it was.
    fn finish(self, procs: &mut [Proc]) -> Vec<(usize, String)> {
        for proc in procs {
            for s in &mut proc.stmts {
                if s.places.len() < 2 {
                    s.places.clear();
                }
            }
        }
        self.collapsed
    }
}

/// Canonicalizes an outside-transaction, lock-free havoc-only process into one
/// `idle -> idle` statement/action per distinct `(StmtKind, parent)` effect it
/// executes, collecting every executed statement's [`Place`] into
/// `Stmt::places`; returns `None` for any other process.
fn canonicalize_havoc_only(proc: &Proc) -> Option<(HavocShape, Vec<Stmt>, Vec<Action>)> {
    if proc.actions.is_empty() {
        return None;
    }
    if !proc.fields.iter().all(|f| f.kind == FieldKind::Known) {
        return None;
    }
    if !proc.stmts.iter().all(|s| havoc_key(s).is_some()) {
        return None;
    }
    let only_runs = |a: &Action| {
        a.micro
            .iter()
            .all(|m| matches!(m, Micro::Run { .. } | Micro::Throw) || is_noop_iter(m))
    };
    let from_idle = |a: &Action| {
        let a_micro = strip_noop_iters(&a.micro);
        proc.actions.iter().any(|b| {
            b.from.is_none()
                && b.to.is_none()
                && b.stmt == a.stmt
                && strip_noop_iters(&b.micro) == a_micro
        })
    };
    if !proc.actions.iter().all(|a| only_runs(a) && from_idle(a)) {
        return None;
    }
    let ran: BTreeSet<usize> = proc.actions.iter().map(|a| a.stmt).collect();
    let mut grouped: BTreeMap<HavocKey, Vec<usize>> = BTreeMap::new();
    for i in ran {
        let key = havoc_key(&proc.stmts[i])?;
        grouped.entry(key).or_default().push(i);
    }
    let mut shape = Vec::with_capacity(grouped.len());
    let mut canon_stmts = Vec::with_capacity(grouped.len());
    let mut canon_actions = Vec::with_capacity(grouped.len());
    for (k, (key, indices)) in grouped.into_iter().enumerate() {
        let mut stmt = proc.stmts[indices[0]].clone();
        stmt.in_loop = false;
        stmt.places = indices
            .iter()
            .map(|&idx| {
                let s = &proc.stmts[idx];
                Place {
                    process: proc.id.clone(),
                    at: s.at.clone(),
                    via: s.via.clone(),
                }
            })
            .collect();
        shape.push(key);
        canon_stmts.push(stmt);
        canon_actions.push(Action {
            id: k + 1,
            from: None,
            stmt: k,
            micro: vec![Micro::Run {
                stmt: k,
                outcome: Outcome::Changed,
            }],
            to: None,
            resets: Vec::new(),
        });
    }
    Some((HavocShape::Stateless(shape), canon_stmts, canon_actions))
}

/// Canonicalizes a single-row, lock-free, single-transaction havoc-only process
/// whose `Havoc` statements all share one isolation level and identical
/// `(can_commit, can_rollback)` capabilities into a minimal 1-havoc (+ optional
/// 1-commit) representative.
fn canonicalize_in_tx_havoc_only(proc: &Proc) -> Option<(HavocShape, Vec<Stmt>, Vec<Action>)> {
    if proc.actions.is_empty() || !proc.fields.iter().all(|f| f.kind == FieldKind::Known) {
        return None;
    }
    let mut iso: Option<bool> = None;
    for s in &proc.stmts {
        if !s.in_tx || s.parent || s.needs_born || s.needs_set.is_some() {
            return None;
        }
        match s.kind {
            StmtKind::Havoc => match iso {
                None => iso = Some(s.atomic),
                Some(prev) if prev != s.atomic => return None,
                Some(_) => {}
            },
            StmtKind::Commit { serializable } => {
                if s.atomic {
                    return None;
                }
                match iso {
                    None => iso = Some(serializable),
                    Some(prev) if prev != serializable => return None,
                    Some(_) => {}
                }
            }
            _ => return None,
        }
    }
    let atomic = iso?;

    // Classify every non-idle PC by whether its outgoing actions are all Havoc
    // or all Commit.
    let mut pc_stmts: BTreeMap<usize, Vec<usize>> = BTreeMap::new();
    for a in &proc.actions {
        if let Some(from) = a.from {
            pc_stmts.entry(from).or_default().push(a.stmt);
        }
    }
    let is_havoc_pc = |pc: usize| -> bool {
        pc_stmts.get(&pc).is_some_and(|ss| {
            !ss.is_empty()
                && ss
                    .iter()
                    .all(|&i| matches!(proc.stmts[i].kind, StmtKind::Havoc))
        })
    };
    let is_commit_pc = |pc: usize| -> bool {
        pc_stmts.get(&pc).is_some_and(|ss| {
            !ss.is_empty()
                && ss
                    .iter()
                    .all(|&i| matches!(proc.stmts[i].kind, StmtKind::Commit { .. }))
        })
    };

    let mut havoc_caps: BTreeMap<usize, (bool, bool, bool, bool)> = BTreeMap::new();
    let mut commit_stmts: BTreeSet<usize> = BTreeSet::new();
    let mut any_to_commit_pc = false;

    for a in &proc.actions {
        let stripped = strip_noop_iters(&a.micro);
        match proc.stmts[a.stmt].kind {
            StmtKind::Commit { serializable } => {
                if serializable != atomic || a.to.is_some() {
                    return None;
                }
                let expected_plain = [
                    Micro::Run {
                        stmt: a.stmt,
                        outcome: Outcome::Hit,
                    },
                    Micro::TxEnd {
                        atomic,
                        commit: true,
                    },
                ];
                let expected_paused = [
                    Micro::Pause,
                    Micro::Run {
                        stmt: a.stmt,
                        outcome: Outcome::Hit,
                    },
                    Micro::TxEnd {
                        atomic,
                        commit: true,
                    },
                ];
                let matches_plain = stripped.len() == expected_plain.len()
                    && stripped.iter().zip(&expected_plain).all(|(x, y)| *x == y);
                let matches_paused = atomic
                    && a.from.is_none()
                    && stripped.len() == expected_paused.len()
                    && stripped.iter().zip(&expected_paused).all(|(x, y)| *x == y);
                if !matches_plain && !matches_paused {
                    return None;
                }
                if a.from.is_some() {
                    commit_stmts.insert(a.stmt);
                }
            }
            StmtKind::Havoc => {
                let entry = havoc_caps.entry(a.stmt).or_default();
                if a.from.is_none() {
                    entry.0 = true; // reachable from idle
                }
                let run_only = [Micro::Run {
                    stmt: a.stmt,
                    outcome: Outcome::Changed,
                }];
                let run_pause = [
                    Micro::Run {
                        stmt: a.stmt,
                        outcome: Outcome::Changed,
                    },
                    Micro::Pause,
                ];
                let run_rollback = [
                    Micro::Run {
                        stmt: a.stmt,
                        outcome: Outcome::Changed,
                    },
                    Micro::TxEnd {
                        atomic,
                        commit: false,
                    },
                    Micro::Throw,
                ];
                let eq = |slice: &[&Micro], pat: &[Micro]| {
                    slice.len() == pat.len() && slice.iter().zip(pat).all(|(x, y)| *x == y)
                };
                match a.to {
                    Some(pc) if is_havoc_pc(pc) && eq(&stripped, &run_only) => {
                        entry.1 = true; // can stay in tx
                    }
                    Some(pc)
                        if is_commit_pc(pc)
                            && ((atomic && eq(&stripped, &run_pause))
                                || (!atomic && eq(&stripped, &run_only))) =>
                    {
                        entry.2 = true; // can commit
                        any_to_commit_pc = true;
                    }
                    None if eq(&stripped, &run_rollback) => {
                        entry.3 = true; // can rollback
                    }
                    _ => return None,
                }
            }
            _ => return None,
        }
    }

    if havoc_caps.is_empty() {
        return None;
    }
    let mut uniform: Option<(bool, bool)> = None;
    for &(from_idle, can_stay, can_commit, can_rollback) in havoc_caps.values() {
        if !from_idle || !can_stay || (!can_commit && !can_rollback) {
            return None;
        }
        match uniform {
            None => uniform = Some((can_commit, can_rollback)),
            Some(prev) if prev != (can_commit, can_rollback) => return None,
            Some(_) => {}
        }
    }
    let (can_commit, can_rollback) = uniform?;
    if can_commit != any_to_commit_pc || (can_commit && commit_stmts.is_empty()) {
        return None;
    }

    let havoc_indices: Vec<usize> = havoc_caps.keys().copied().collect();
    let places_of = |indices: &[usize]| -> Vec<Place> {
        indices
            .iter()
            .map(|&idx| {
                let s = &proc.stmts[idx];
                Place {
                    process: proc.id.clone(),
                    at: s.at.clone(),
                    via: s.via.clone(),
                }
            })
            .collect()
    };

    let mut canon_stmts = Vec::new();
    let mut canon_actions = Vec::new();
    let mut next_id = 1usize;
    let mut push_action =
        |from: Option<usize>, stmt: usize, micro: Vec<Micro>, to: Option<usize>| {
            let id = next_id;
            next_id += 1;
            canon_actions.push(Action {
                id,
                from,
                stmt,
                micro,
                to,
                resets: Vec::new(),
            });
        };

    if can_commit {
        let commit_indices: Vec<usize> = commit_stmts.into_iter().collect();
        let mut commit_stmt = proc.stmts[commit_indices[0]].clone();
        commit_stmt.in_loop = false;
        commit_stmt.places = places_of(&commit_indices);
        canon_stmts.push(commit_stmt); // index 0

        let mut havoc_stmt = proc.stmts[havoc_indices[0]].clone();
        havoc_stmt.in_loop = false;
        havoc_stmt.places = places_of(&havoc_indices);
        canon_stmts.push(havoc_stmt); // index 1

        let to_commit_micro = || {
            let mut m = vec![Micro::Run {
                stmt: 1,
                outcome: Outcome::Changed,
            }];
            if atomic {
                m.push(Micro::Pause);
            }
            m
        };
        let rollback_micro = || {
            vec![
                Micro::Run {
                    stmt: 1,
                    outcome: Outcome::Changed,
                },
                Micro::TxEnd {
                    atomic,
                    commit: false,
                },
                Micro::Throw,
            ]
        };

        for from in [None, Some(1)] {
            push_action(
                from,
                1,
                vec![Micro::Run {
                    stmt: 1,
                    outcome: Outcome::Changed,
                }],
                Some(1),
            );
            push_action(from, 1, to_commit_micro(), Some(2));
            if can_rollback {
                push_action(from, 1, rollback_micro(), None);
            }
        }
        push_action(
            Some(2),
            0,
            vec![
                Micro::Run {
                    stmt: 0,
                    outcome: Outcome::Hit,
                },
                Micro::TxEnd {
                    atomic,
                    commit: true,
                },
            ],
            None,
        );
    } else {
        let mut havoc_stmt = proc.stmts[havoc_indices[0]].clone();
        havoc_stmt.in_loop = false;
        havoc_stmt.places = places_of(&havoc_indices);
        canon_stmts.push(havoc_stmt); // index 0

        for from in [None, Some(1)] {
            push_action(
                from,
                0,
                vec![Micro::Run {
                    stmt: 0,
                    outcome: Outcome::Changed,
                }],
                Some(1),
            );
            push_action(
                from,
                0,
                vec![
                    Micro::Run {
                        stmt: 0,
                        outcome: Outcome::Changed,
                    },
                    Micro::TxEnd {
                        atomic,
                        commit: false,
                    },
                    Micro::Throw,
                ],
                None,
            );
        }
    }

    Some((
        HavocShape::CanonicalInTx {
            atomic,
            can_commit,
            can_rollback,
        },
        canon_stmts,
        canon_actions,
    ))
}

fn canon_stmt(stmt: &Stmt) -> Option<CanonStmt> {
    if !stmt.in_tx || stmt.parent {
        return None;
    }
    let kind = match &stmt.kind {
        StmtKind::Havoc if !stmt.needs_born && stmt.needs_set.is_none() => CanonStmtKind::Havoc,
        StmtKind::Commit { serializable }
            if !stmt.atomic && !stmt.needs_born && stmt.needs_set.is_none() =>
        {
            CanonStmtKind::Commit {
                serializable: *serializable,
            }
        }
        StmtKind::LockRow { slot: None, throws } => CanonStmtKind::LockRow { throws: *throws },
        StmtKind::LockKey { key, slot: None } => CanonStmtKind::LockKey { key: *key },
        _ => return None,
    };
    Some(CanonStmt {
        kind,
        in_tx: stmt.in_tx,
        atomic: stmt.atomic,
        needs_born: stmt.needs_born,
        needs_set: stmt.needs_set,
    })
}

/// Returns whether `action` acquires `mutex` (inside a transaction) and does
/// not release it via a subsequent `Micro::TxEnd` in the same step.
fn acquires_mutex(
    stmts: &[Stmt],
    action: &Action,
    mutex: CommonMutex,
    allow_release: bool,
) -> bool {
    let mut held = false;
    for m in &action.micro {
        match m {
            Micro::Run { stmt, outcome } => {
                let s = &stmts[*stmt];
                if !s.in_tx {
                    continue;
                }
                match (mutex, &s.kind, *outcome) {
                    (
                        CommonMutex::RowLock,
                        StmtKind::LockRow { slot: None, .. },
                        Outcome::Locked,
                    ) => {
                        held = true;
                    }
                    (
                        CommonMutex::AdvKey(k),
                        StmtKind::LockKey { key, slot: None },
                        Outcome::Locked,
                    ) if *key == k => {
                        held = true;
                    }
                    _ => {}
                }
            }
            Micro::TxEnd { .. } if !allow_release => {
                held = false;
            }
            _ => {}
        }
    }
    held
}

/// Checks whether a single scalar mutex (`rowLock` or one constant/single-row
/// advisory key `adv.k`) is held at every non-idle PC of `proc`, and every
/// `idle -> idle` action either guards that mutex or is a pure non-havoc
/// stutter. When true, at most one run across an entire equivalence class of
/// such processes can be non-idle at any reachable state (exact 1-to-1 strong
/// bisimulation, even for `instances = 1`).
fn has_common_mutex(proc: &Proc) -> bool {
    let first_entering = proc
        .actions
        .iter()
        .find(|a| a.from.is_none() && a.to.is_some());
    let Some(first) = first_entering else {
        return false;
    };
    let mut candidates = Vec::new();
    for m in &first.micro {
        if let Micro::Run { stmt, outcome } = m
            && *outcome == Outcome::Locked
        {
            let s = &proc.stmts[*stmt];
            if !s.in_tx {
                continue;
            }
            match s.kind {
                StmtKind::LockRow { slot: None, .. } => candidates.push(CommonMutex::RowLock),
                StmtKind::LockKey { key, slot: None } => candidates.push(CommonMutex::AdvKey(key)),
                _ => {}
            }
        }
    }
    if candidates.is_empty() {
        return false;
    }
    let is_pure_idle_stutter = |a: &Action| -> bool {
        let mut any_run = false;
        for m in &a.micro {
            if let Micro::Run { stmt, outcome } = m {
                any_run = true;
                match (&proc.stmts[*stmt].kind, *outcome) {
                    (StmtKind::LockRow { .. }, Outcome::Miss)
                    | (StmtKind::Commit { .. }, Outcome::Hit) => {}
                    _ => return false,
                }
            }
        }
        any_run
    };
    candidates.into_iter().any(|mutex| {
        proc.actions.iter().all(|a| match (a.from, a.to) {
            (None, Some(_)) => acquires_mutex(&proc.stmts, a, mutex, false),
            (Some(_), Some(_)) => !a.micro.iter().any(|m| matches!(m, Micro::TxEnd { .. })),
            (None, None) => {
                (acquires_mutex(&proc.stmts, a, mutex, true)
                    && a.micro.iter().any(|m| matches!(m, Micro::TxEnd { .. }))
                    && !a.micro.iter().any(|m| {
                        matches!(
                            m,
                            Micro::Run { stmt, .. }
                                if matches!(proc.stmts[*stmt].kind, StmtKind::Havoc)
                        )
                    }))
                    || is_pure_idle_stutter(a)
            }
            (Some(_), None) => true,
        })
    })
}

/// Checks whether `proc` satisfies the single-row single-holder invariant:
/// every statement is `Havoc`, `Commit`, or a throwing `LockRow` (`slot: None`,
/// `throws: true`), every `Commit` ends at `idle`, and every non-idle PC is
/// either guaranteed to hold `rowLock = me` (acquired via `LockRow(Locked)`
/// with no subsequent `TxEnd`) or only runs `Commit -> idle` stutters or
/// `Havoc`s that are also reachable from `idle` and can exit to `idle` / a
/// commit-only PC when `rowLock = NONE`.
///
/// Guarantees single-holder simulation on single-row models even for
/// `instances = 1` (at most one run across the entire equivalence class can
/// hold `rowLock` or `atomic` at any reachable state).
fn is_single_row_single_tx(proc: &Proc) -> bool {
    if !proc.stmts.iter().all(|s| {
        matches!(
            s.kind,
            StmtKind::Havoc
                | StmtKind::Commit { .. }
                | StmtKind::LockRow {
                    slot: None,
                    throws: true,
                }
        )
    }) {
        return false;
    }
    let mut pc_outs: BTreeMap<usize, Vec<&Action>> = BTreeMap::new();
    for a in &proc.actions {
        if let Some(from) = a.from {
            pc_outs.entry(from).or_default().push(a);
        }
        if matches!(proc.stmts[a.stmt].kind, StmtKind::Commit { .. }) && a.to.is_some() {
            return false;
        }
        if a.to.is_some() && a.micro.iter().any(|m| matches!(m, Micro::TxEnd { .. })) {
            return false;
        }
    }
    // Forward fixpoint: which PCs can be reached without holding `rowLock = me`?
    let mut unlocked_pcs: BTreeSet<Option<usize>> = BTreeSet::from([None]);
    let mut changed = true;
    while changed {
        changed = false;
        for a in &proc.actions {
            if !unlocked_pcs.contains(&a.from) {
                continue;
            }
            if let Some(to) = a.to
                && !acquires_mutex(&proc.stmts, a, CommonMutex::RowLock, false)
                && unlocked_pcs.insert(Some(to))
            {
                changed = true;
            }
        }
    }
    let commit_pcs: BTreeSet<usize> = pc_outs
        .iter()
        .filter(|(_, outs)| {
            !outs.is_empty()
                && outs.iter().all(|a| {
                    a.to.is_none()
                        && matches!(proc.stmts[a.stmt].kind, StmtKind::Commit { .. })
                        && a.micro
                            .iter()
                            .any(|m| matches!(m, Micro::TxEnd { commit: true, .. }))
                })
        })
        .map(|(&pc, _)| pc)
        .collect();
    let havocs_from_idle: BTreeSet<usize> = proc
        .actions
        .iter()
        .filter(|a| a.from.is_none() && matches!(proc.stmts[a.stmt].kind, StmtKind::Havoc))
        .map(|a| a.stmt)
        .collect();
    for a in &proc.actions {
        if !unlocked_pcs.contains(&a.from) {
            continue;
        }
        match proc.stmts[a.stmt].kind {
            StmtKind::Commit { .. } => {}
            StmtKind::LockRow {
                slot: None,
                throws: true,
            } => {
                // Locked acquires rowLock (and must also be reachable directly
                // from idle if triggered from another unlocked PC); Miss throws
                // straight back to idle.
                if a.to.is_some() {
                    if !acquires_mutex(&proc.stmts, a, CommonMutex::RowLock, false) {
                        return false;
                    }
                    if a.from.is_some()
                        && !proc.actions.iter().any(|b| {
                            b.from.is_none()
                                && b.to == a.to
                                && b.stmt == a.stmt
                                && b.micro == a.micro
                        })
                    {
                        return false;
                    }
                }
            }
            StmtKind::Havoc => {
                if !havocs_from_idle.contains(&a.stmt) {
                    return false;
                }
                if let Some(to) = a.to
                    && !commit_pcs.contains(&to)
                {
                    let can_exit = proc.actions.iter().any(|b| {
                        b.from.is_none()
                            && b.stmt == a.stmt
                            && match b.to {
                                None => b
                                    .micro
                                    .iter()
                                    .any(|m| matches!(m, Micro::TxEnd { commit: false, .. })),
                                Some(pc) => {
                                    commit_pcs.contains(&pc)
                                        && (!proc.stmts[b.stmt].atomic
                                            || b.micro.iter().any(|m| matches!(m, Micro::Pause)))
                                }
                            }
                    });
                    if !can_exit {
                        return false;
                    }
                }
            }
            _ => return false,
        }
    }
    true
}

/// Canonicalizes a single-row stateful (in-transaction / mutex-guarded)
/// havoc-only process by BFS numbering of its reachable PCs and statements,
/// returning its exact [`StatefulSig`] and a canonicalized representative.
fn canonicalize_stateful_havoc_only(proc: &Proc) -> Option<(HavocShape, Vec<Stmt>, Vec<Action>)> {
    if proc.actions.is_empty() || !proc.fields.iter().all(|f| f.kind == FieldKind::Known) {
        return None;
    }
    for s in &proc.stmts {
        canon_stmt(s)?;
    }
    let has_live_havoc = proc
        .actions
        .iter()
        .any(|a| matches!(proc.stmts[a.stmt].kind, StmtKind::Havoc));
    if !has_live_havoc {
        return None;
    }
    for a in &proc.actions {
        for m in &a.micro {
            match m {
                Micro::Run { outcome, .. } => {
                    CanonOutcome::from_outcome(*outcome)?;
                }
                Micro::TxEnd { .. } | Micro::Pause | Micro::Throw => {}
                other if is_noop_iter(other) => {}
                _ => return None,
            }
        }
    }
    if !has_common_mutex(proc) && !is_single_row_single_tx(proc) {
        return None;
    }

    // BFS over reachable PCs starting from `idle` (`None`) to produce a
    // deterministic canonical numbering of PCs and live statements.
    let mut pc_map: BTreeMap<usize, usize> = BTreeMap::new();
    let mut stmt_map: BTreeMap<usize, usize> = BTreeMap::new();
    let mut sig_stmts: Vec<CanonStmt> = Vec::new();
    let mut canon_stmts: Vec<Stmt> = Vec::new();
    let mut sig_actions: Vec<CanonAction> = Vec::new();
    let mut canon_actions: Vec<Action> = Vec::new();

    let mut queue: VecDeque<Option<usize>> = VecDeque::new();
    let mut visited: BTreeSet<Option<usize>> = BTreeSet::new();
    queue.push_back(None);
    visited.insert(None);

    let mut map_stmt = |orig: usize| -> usize {
        if let Some(&idx) = stmt_map.get(&orig) {
            return idx;
        }
        let idx = canon_stmts.len();
        stmt_map.insert(orig, idx);
        let s = &proc.stmts[orig];
        sig_stmts.push(canon_stmt(s).expect("checked above"));
        let mut cloned = s.clone();
        cloned.places = match cloned.kind {
            StmtKind::Havoc | StmtKind::Commit { .. } => vec![Place {
                process: proc.id.clone(),
                at: s.at.clone(),
                via: s.via.clone(),
            }],
            _ => Vec::new(),
        };
        canon_stmts.push(cloned);
        idx
    };

    while let Some(orig_from) = queue.pop_front() {
        let canon_from = orig_from.map(|pc| pc_map[&pc]);
        for a in proc.actions.iter().filter(|a| a.from == orig_from) {
            let canon_to = a.to.map(|pc| {
                if let Some(&mapped) = pc_map.get(&pc) {
                    mapped
                } else {
                    let next = pc_map.len() + 1;
                    pc_map.insert(pc, next);
                    if visited.insert(Some(pc)) {
                        queue.push_back(Some(pc));
                    }
                    next
                }
            });
            let c_stmt = map_stmt(a.stmt);
            let mut c_micro = Vec::new();
            let mut act_micro = Vec::new();
            for m in &a.micro {
                match m {
                    Micro::Run { stmt, outcome } => {
                        let mapped = map_stmt(*stmt);
                        c_micro.push(CanonMicro::Run {
                            stmt: mapped,
                            outcome: CanonOutcome::from_outcome(*outcome).expect("checked above"),
                        });
                        act_micro.push(Micro::Run {
                            stmt: mapped,
                            outcome: *outcome,
                        });
                    }
                    Micro::TxEnd { atomic, commit } => {
                        c_micro.push(CanonMicro::TxEnd {
                            atomic: *atomic,
                            commit: *commit,
                        });
                        act_micro.push(Micro::TxEnd {
                            atomic: *atomic,
                            commit: *commit,
                        });
                    }
                    Micro::Pause => {
                        c_micro.push(CanonMicro::Pause);
                        act_micro.push(Micro::Pause);
                    }
                    Micro::Throw => {
                        c_micro.push(CanonMicro::Throw);
                        act_micro.push(Micro::Throw);
                    }
                    other if is_noop_iter(other) => {}
                    _ => return None,
                }
            }
            sig_actions.push(CanonAction {
                from: canon_from,
                stmt: c_stmt,
                micro: c_micro,
                to: canon_to,
            });
            let id = canon_actions.len() + 1;
            canon_actions.push(Action {
                id,
                from: canon_from,
                stmt: c_stmt,
                micro: act_micro,
                to: canon_to,
                resets: Vec::new(),
            });
        }
    }

    Some((
        HavocShape::StatefulExact(StatefulSig {
            stmts: sig_stmts,
            actions: sig_actions,
        }),
        canon_stmts,
        canon_actions,
    ))
}

#[allow(clippy::too_many_arguments)]
pub(super) fn compile_with(
    ir: IrRef<'_>,
    entity: &Entity,
    instances: u32,
    values: (i64, i64),
    target: Target<'_>,
    rows: u32,
    step: i64,
    named_only: bool,
    collapse: bool,
    bound: Option<Budget>,
) -> Result<Model, Over> {
    // Write summaries: dropped where they set nothing the model reads.
    let resolved = resolve_summaries(ir, entity, target);
    let ir = resolved.as_ref().map_or(ir, IrRef::from);
    // A promise over related rows: its model is the one of the IR rewritten
    // so that the related rows are numbers on the promise's row.
    let lowered;
    let (ir, entity, target, rewritten) = match target {
        Target::Promise(p) if p.rewrites_related() => {
            lowered = super::related::lower(ir, entity, p);
            (
                IrRef::from(&lowered.ir),
                &lowered.entity,
                Target::Promise(&lowered.promise),
                &lowered.related,
            )
        }
        _ => (ir, entity, target, &EMPTY),
    };
    let status_field = entity.status.as_ref().map(|s| s.field.clone());
    // A project with a decimal field has Decimal.js values in its code,
    // which may be NaN whatever the promise names (an input tested with
    // `isFinite`, say). One with none has its Decimal.js tests opaque
    // (`extract::interp`).
    let decimal_project = ir
        .entities
        .iter()
        .any(|e| e.fields.iter().any(|f| f.scale.is_some()));
    let mut decimal = false;
    let mut sliced = Vec::new();
    let (promise, nums, lease, scale) = match target {
        Target::Status => (None, Vec::new(), None, 0),
        Target::Promise(UserPromise {
            name,
            kind,
            rows,
            rule: Rule::Holds(holds),
            ..
        }) => {
            let mut own = BTreeSet::new();
            holds.fields(&mut own);
            let named = if named_only {
                own.clone()
            } else {
                promise_fields(ir, entity, holds)
            };
            let tracked: Vec<_> = entity
                .fields
                .iter()
                .filter(|f| named.contains(&f.name))
                .collect();
            let scale = tracked
                .iter()
                .filter_map(|f| f.scale)
                .max()
                .map_or(0, crate::ir::unit_scale);
            decimal = decimal_project;
            sliced = tracked
                .iter()
                .filter(|f| !own.contains(&f.name))
                .map(|f| f.name.clone())
                .collect();
            let nums = tracked.iter().map(|f| f.name.clone()).collect();
            // The related rows' numbers move with writes the parent's status
            // decides (a reversal only when the payment left PENDING): such
            // a model keeps the status.
            let status_field = status_field
                .clone()
                .filter(|f| named.contains(f) || !rewritten.is_empty());
            // The `ever`s of the expression the model checks, in its unit.
            let holds = in_units(holds, Unit { scale, step });
            let mut evers = Vec::new();
            holds.evers(&mut evers);
            let promise = PromiseModel {
                name: name.clone(),
                kind: *kind,
                rows: rows.clone(),
                holds: Some(holds),
                evers,
                status_field,
            };
            (Some(promise), nums, None, scale)
        }
        // A lease's model keeps the status and every integer field, which
        // the filters that fence a takeover compare with, and the time
        // field last.
        Target::Promise(UserPromise {
            name,
            rule: Rule::Lease(l),
            ..
        }) => {
            let mut nums: Vec<String> = entity.fields.iter().map(|f| f.name.clone()).collect();
            nums.push(l.field.clone());
            let mut thresholds = vec![l.ms];
            for p in ir.processes.iter() {
                waits(&p.body, &l.field, &mut thresholds);
            }
            thresholds.sort_unstable();
            thresholds.dedup();
            let max = thresholds.len() as i64;
            let mut lease = LeaseModel {
                kind: l.kind,
                field: nums.len() - 1,
                now: thresholds.iter().filter(|t| **t <= 0).count() as i64,
                max,
                need: 0,
                thresholds,
            };
            lease.need = lease.level(l.ms);
            let promise = PromiseModel {
                name: name.clone(),
                kind: PromiseKind::Always,
                rows: Vec::new(),
                holds: None,
                evers: Vec::new(),
                status_field: status_field.clone(),
            };
            // The lease's time field holds a level, which NaN must not
            // reach: a lease's model has no NaN (`docs/model.md`, Limits).
            let scale = entity
                .fields
                .iter()
                .filter_map(|f| f.scale)
                .max()
                .map_or(0, crate::ir::unit_scale);
            (Some(promise), nums, Some(lease), scale)
        }
        Target::Refine { name, fields } => {
            let mut own: BTreeSet<String> = fields.iter().cloned().collect();
            if let Some(sf) = &status_field {
                own.insert(sf.clone());
            }
            let named = if named_only {
                own.clone()
            } else {
                refine_fields(ir, entity, fields)
            };
            let tracked: Vec<_> = entity
                .fields
                .iter()
                .filter(|f| named.contains(&f.name))
                .collect();
            let scale = tracked
                .iter()
                .filter_map(|f| f.scale)
                .max()
                .map_or(0, crate::ir::unit_scale);
            decimal = decimal_project;
            sliced = tracked
                .iter()
                .filter(|f| !own.contains(&f.name))
                .map(|f| f.name.clone())
                .collect();
            let nums = tracked.iter().map(|f| f.name.clone()).collect();
            let promise = PromiseModel {
                name: (*name).to_owned(),
                kind: PromiseKind::Always,
                rows: Vec::new(),
                holds: None,
                evers: Vec::new(),
                status_field: status_field.clone(),
            };
            (Some(promise), nums, None, scale)
        }
    };
    // The counts the promise reads, and the outbox whose messages about the
    // row a consumer is fed by: a promise over counts of related rows keeps
    // the messages of an outbox that names the row, and then the status,
    // which decides when a message is written.
    let mut counters: Vec<Counter> = Vec::new();
    if let Target::Promise(UserPromise {
        rule: Rule::Holds(holds),
        ..
    }) = target
    {
        let mut terms = Vec::new();
        holds.counts(&mut terms);
        counters = terms
            .into_iter()
            .map(|t| Counter {
                keyed: matches!(t, Term::Calls { calls } if !calls.matches.is_empty()),
                term: t.clone(),
            })
            .collect();
    }
    let children: Vec<(usize, String, String, String)> = counters
        .iter()
        .enumerate()
        .filter_map(|(i, c)| match &c.term {
            Term::Count { count } => {
                let references = ir
                    .entities
                    .iter()
                    .find(|e| e.name == count.entity)
                    .and_then(|e| e.relations.iter().find(|r| r.field == count.field))
                    .map_or_else(|| "id".to_owned(), |r| r.references.clone());
                Some((i, count.entity.clone(), count.field.clone(), references))
            }
            _ => None,
        })
        .collect();
    let outbox: Option<Outbox> = if children.is_empty() {
        None
    } else {
        ir.processes
            .iter()
            .filter_map(|p| p.delivery.as_ref())
            .find_map(|d| {
                let ob = ir.entities.iter().find(|e| e.name == d.entity)?;
                let rel = ob.relations.iter().find(|r| r.entity == entity.name)?;
                let filters = ir
                    .processes
                    .iter()
                    .filter_map(|p| p.delivery.as_ref())
                    .filter(|o| o.entity == d.entity)
                    .map(|o| o.filter.clone())
                    .collect();
                let mut unique = ob.generated.clone();
                if !unique.contains(&rel.references) {
                    unique.push("id".into());
                }
                Some(Outbox {
                    entity: d.entity.clone(),
                    fk: rel.field.clone(),
                    references: rel.references.clone(),
                    unique,
                    filters,
                })
            })
    };
    // A count changes on steps that write no field the promise names (a
    // create of another row, a call), so what decides them is not in the
    // slice of named fields: the status, which decides most of them, stays.
    let promise = promise.map(|mut p| {
        if !counters.is_empty() && p.status_field.is_none() {
            p.status_field = status_field.clone();
        }
        p
    });
    let status_tracked = match &promise {
        None => true,
        Some(p) => p.status_field.is_some(),
    };
    let states: Vec<String> = if status_tracked {
        entity.states.iter().map(|s| s.name.clone()).collect()
    } else {
        vec![PRESENT.into()]
    };
    let tables = ir
        .transition_tables
        .iter()
        .filter(|t| t.entity == entity.name && promise.is_none())
        .map(|t| {
            t.predecessors
                .iter()
                .map(|(to, from)| (to.clone(), from.iter().cloned().collect()))
                .collect()
        })
        .collect();
    let rows = match target {
        Target::Promise(p) if p.rows.len() == 2 => rows.max(2),
        _ => 1,
    };
    // The relations a model of several rows tracks: those the promise names,
    // and those an exact read of the entity filters on.
    let refs: Vec<String> = if rows > 1 {
        let mut named = BTreeSet::new();
        if let Target::Promise(p) = target {
            p.fields(&mut named);
        }
        for process in ir.processes.iter() {
            exact_read_fields(&process.body, &entity.name, &mut named);
        }
        entity
            .relations
            .iter()
            .filter(|r| named.contains(&r.field))
            .map(|r| r.field.clone())
            .collect()
    } else {
        Vec::new()
    };
    let mut mutable = BTreeSet::new();
    for process in ir.processes.iter() {
        mutated(&process.body, &mut mutable);
    }
    let mut keys = Vec::new();
    let mut shared = Shared::default();
    let mut procs = Vec::new();
    let enums: BTreeMap<String, Vec<String>> = entity
        .fields
        .iter()
        .filter(|f| !f.values.is_empty() && nums.contains(&f.name))
        .map(|f| (f.name.clone(), f.values.clone()))
        .collect();
    // Code the extractor cannot follow may give any field a value: then no
    // field waits for a write (the extractor leaves `set_later` empty there,
    // and a hand-written IR is held to the same rule).
    let havoc = ir.processes.iter().any(|p| {
        any_op(
            &p.body,
            &|op| matches!(op, Op::Havoc { entity: e, .. } if *e == entity.name),
        )
    });
    let set_later: Vec<String> = if havoc {
        Vec::new()
    } else {
        entity.set_later.clone()
    };
    // A provider acts once per row; the model of several rows holds no
    // phantom state per row, so there what it says is any value, as if
    // nothing were declared.
    let providers: Vec<&Provider> = ir
        .providers
        .iter()
        .filter(|p| p.entity == entity.name && rows == 1)
        .collect();
    let read = match target {
        Target::Promise(p) => {
            let mut read = BTreeSet::new();
            if let Rule::Holds(holds) = &p.rule {
                holds.providers(&mut read);
            }
            read
        }
        Target::Status | Target::Refine { .. } => BTreeSet::new(),
    };
    // The related row a promise reads (`j.queue.status`).
    let parent = match target {
        Target::Promise(UserPromise {
            rule: Rule::Holds(holds),
            ..
        }) => holds.vias().into_iter().next().and_then(|fk| {
            let rel = entity.relations.iter().find(|r| r.field == fk)?;
            let other = ir.entities.iter().find(|e| e.name == rel.entity)?;
            Some(ParentModel {
                entity: other.name.clone(),
                fk,
                states: other.states.iter().map(|s| s.name.clone()).collect(),
                starts_absent: ir.processes.iter().any(|p| {
                    any_op(&p.body, &|op| {
                        matches!(
                            op,
                            Op::Havoc { entity: e, .. } | Op::Create { entity: e, .. } if *e == other.name
                        )
                    })
                }),
                default: other.default.clone(),
            })
        }),
        Target::Status | Target::Refine { .. } => None,
        Target::Promise(_) => None,
    };
    let mode = Mode {
        promise: promise.is_some(),
        status: status_tracked,
        nums: &nums,
        unit: Unit { scale, step },
        refs: &refs,
        multi: rows > 1,
        enums: &enums,
        set_later: &set_later,
        lease: lease.as_ref(),
        providers: &providers,
        rewritten,
        parent: parent.as_ref(),
        counters: &counters,
        children: &children,
        outbox: outbox.as_ref(),
        bound,
    };
    // A havoc may take a lease for the run it is in: a lease's model
    // collapses nothing. Stateful (in-transaction / mutex-guarded) collapsing
    // is restricted to single-row models without a parent row.
    let mut collapsing =
        (collapse && lease.is_none()).then(|| Collapse::new(rows == 1 && parent.is_none()));
    for (i, process) in ir.processes.iter().enumerate() {
        let mut c = ProcCompiler::new(
            ir.entities,
            entity,
            &states,
            &mut keys,
            &mut shared,
            &mutable,
            mode,
        );
        c.delivery = process
            .delivery
            .as_ref()
            .filter(|d| outbox.as_ref().is_some_and(|o| o.entity == d.entity));
        c.index(&process.body, None);
        if let Some(proc) = c.finish(i + 1, process)? {
            match &mut collapsing {
                Some(collapse) => collapse.push(&mut procs, proc),
                None => procs.push(proc),
            }
        }
    }
    let mut collapsed = collapsing.map_or_else(Vec::new, |c| c.finish(&mut procs));
    // Like the collapse, only for `check` (a trace of `conform` names every
    // statement it ran).
    let havoc = (collapse
        && lease.is_none()
        && rows == 1
        && parent.is_none()
        && counters.is_empty()
        && subsumable(&procs))
    .then(|| subsume(&mut procs, &mut collapsed))
    .flatten();
    let has_rewritten = procs.iter().flat_map(|p| &p.stmts).any(|s| {
        matches!(
            s.kind,
            StmtKind::Write {
                rewritten: true,
                ..
            } | StmtKind::Read {
                rewritten: true,
                ..
            }
        )
    });
    if collapse {
        let opts = ReduceOpts {
            promise: promise.is_some(),
            has_lease: lease.is_some(),
            decimal,
            can_merge_locked: rows == 1
                && parent.is_none()
                && lease.is_none()
                && counters.is_empty()
                && providers.is_empty()
                && !has_rewritten,
        };
        for proc in &mut procs {
            reduce_proc(proc, &states, opts);
        }
    }
    // A provider is in the model when the promise reads what it did, or
    // when a step hears from it honestly about the tracked row. Otherwise
    // what it says is any value, which needs no state.
    let mut heard = BTreeSet::new();
    for proc in &procs {
        for action in &proc.actions {
            for m in &action.micro {
                if let Micro::Hear {
                    from: Heard::Callback { provider } | Heard::Answer { provider },
                    ..
                } = m
                {
                    heard.insert(provider.clone());
                }
            }
        }
    }
    let providers: Vec<ModelProvider> = providers
        .iter()
        .filter(|p| read.contains(&p.name) || heard.contains(&p.name))
        .map(|p| ModelProvider {
            name: p.name.clone(),
            outcomes: p.outcomes.clone(),
            at: p.at.clone(),
        })
        .collect();
    let all_stmts = || procs.iter().flat_map(|p| p.stmts.iter());
    let live_stmts = || {
        procs.iter().flat_map(move |p| {
            let live: Option<BTreeSet<usize>> = collapse.then(|| {
                let mut set = BTreeSet::new();
                for a in &p.actions {
                    set.insert(a.stmt);
                    for m in &a.micro {
                        if let Micro::Run { stmt, .. } = m {
                            set.insert(*stmt);
                        }
                    }
                }
                set
            });
            p.stmts
                .iter()
                .enumerate()
                .filter(move |(i, _)| live.as_ref().is_none_or(|s| s.contains(i)))
                .map(|(_, s)| s)
        })
    };
    // Whether some statement claims a delivered message's id, and whether
    // some statement writes or reads messages.
    let marks_or_msgs = (
        live_stmts().any(|s| matches!(s.kind, StmtKind::Claim { .. })),
        live_stmts().any(|s| {
            matches!(
                s.kind,
                StmtKind::Message | StmtKind::MsgHavoc | StmtKind::Claim { .. }
            )
        }) || procs.iter().any(|p| {
            p.actions.iter().any(|a| {
                a.micro.iter().any(|m| {
                    matches!(
                        m,
                        Micro::Hear {
                            from: Heard::Delivered,
                            ..
                        }
                    )
                })
            })
        }),
    );
    let has_tx = live_stmts().any(|s| s.in_tx) && !(collapse && all_txs_single_step(&procs));
    let has_atomic = has_tx && live_stmts().any(|s| s.atomic);
    let has_born = live_stmts().any(|s| s.needs_born);
    let has_inputs = procs
        .iter()
        .any(|p| p.fields.iter().any(|f| f.kind == FieldKind::Input));
    let starts_absent = havoc.is_some()
        || all_stmts()
            .any(|s| !s.parent && matches!(s.kind, StmtKind::Create { .. } | StmtKind::Havoc));
    let used: BTreeSet<usize> = live_stmts().filter_map(|s| s.needs_set).collect();
    // Only the fields some statement finds the row by are kept; renumber.
    let renumber: BTreeMap<usize, usize> = used.iter().enumerate().map(|(n, o)| (*o, n)).collect();
    let set_later: Vec<String> = used.iter().map(|i| set_later[*i].clone()).collect();
    let refine = matches!(target, Target::Refine { .. });
    let single_active_run = collapse
        && !refine
        && havoc.is_some()
        && providers.is_empty()
        && !has_rewritten
        && set_later.is_empty()
        && procs.iter().any(|p| !p.is_stateless(lease.is_some()));
    for proc in &mut procs {
        for stmt in &mut proc.stmts {
            stmt.needs_set = stmt.needs_set.and_then(|i| renumber.get(&i).copied());
            if let StmtKind::Write { sets, .. } = &mut stmt.kind {
                *sets = sets
                    .iter()
                    .filter_map(|i| renumber.get(i).copied())
                    .collect();
            }
        }
    }
    let terminal = if promise.is_none() {
        entity.terminal.iter().cloned().collect()
    } else {
        BTreeSet::new()
    };
    // Every literal a test, filter or value compares with, and one past it,
    // must be in the range, or a branch of the code (or the edge of the
    // promise) is never reached.
    let (values, beyond) = match &promise {
        None => (values, Vec::new()),
        Some(p) => {
            let mut lits = Vec::new();
            if let Some(holds) = &p.holds {
                promise_ints(holds, &mut lits);
            }
            // Every level of the lease's time field.
            if let Some(l) = &lease {
                lits.extend([0, l.max]);
            }
            for proc in &procs {
                proc_ints(proc, &mut lits);
            }
            // Every value of a tracked enum field.
            for values in enums.values() {
                lits.extend([0, values.len().saturating_sub(1) as i64]);
            }
            widen(values, &lits)
        }
    };
    let off_grid = if promise.is_some() {
        off_grid(ir, Unit { scale, step })
    } else {
        Vec::new()
    };
    Ok(Model {
        entity: entity.name.clone(),
        promise,
        off_grid,
        lease,
        nums,
        sliced,
        values,
        follow: values,
        beyond,
        scale,
        step,
        decimal,
        has_inputs,
        terminal,
        tables,
        starts_absent,
        has_tx,
        has_atomic,
        has_born,
        set_later,
        enums,
        keys: keys.into_iter().map(|(_, label)| label).collect(),
        instances,
        procs,
        states,
        rows,
        refs,
        ref_fns: shared.ref_fns,
        vlocks: shared.vlocks,
        slot_keys: shared.slot_keys,
        symmetry: false,
        providers,
        parent,
        cap: values.1.max(1) + 1,
        msgs: if outbox.is_some() && marks_or_msgs.1 {
            instances
        } else {
            0
        },
        marks: marks_or_msgs.0,
        counters,
        collapsed,
        havoc,
        single_active_run,
        refine,
    })
}

/// Whether every havoc of the row in `procs` can run as one step of the
/// model ([`HavocStep`]), the model already being of one row, with no lease,
/// related row or counts. Each havoc then makes one choice, the row's new
/// status and tracked values: no row among several, no lease holder, no
/// count, and no connection to write through, since none is in a
/// transaction. None is in a loop: the walk past a havoc there may come back
/// to the loop's head, where it stops, so a run would lose the iteration
/// the havoc was in. The rest of a havoc's step reads nothing shared (no
/// provider's word, no transaction end after it), so the run may take that
/// rest earlier, in the step that goes past the havoc. A havoc outside a
/// transaction meets only what a run holds that the havoc step meets too:
/// it waits for the row lock to be free and runs in no other run's atomic
/// step.
fn subsumable(procs: &[Proc]) -> bool {
    let plain = procs.iter().flat_map(|p| &p.stmts).all(|s| match s.kind {
        StmtKind::Havoc => !s.in_tx && !s.parent && !s.in_loop,
        StmtKind::CountHavoc { .. } | StmtKind::MsgHavoc => false,
        _ => true,
    });
    let shared_after = |p: &Proc, a: &Action| {
        a.micro
            .iter()
            .skip_while(|m| {
                !matches!(m, Micro::Run { stmt, .. } if matches!(p.stmts[*stmt].kind, StmtKind::Havoc))
            })
            .any(|m| match m {
                Micro::Hear { from, .. } => !matches!(from, Heard::Any { .. }),
                Micro::TxEnd { .. } | Micro::Pause => true,
                _ => false,
            })
    };
    plain
        && procs
            .iter()
            .all(|p| !p.actions.iter().any(|a| shared_after(p, a)))
}

/// Takes every havoc of the row out of the runs ([`HavocStep`]): the steps
/// that run one, and the steps that stop before one. What is left of each
/// run are the paths that go past its havocs, which every run already had
/// (a havoc may do nothing: `ProcCompiler::walk`). A process left with only
/// reads, none in an atomic step, changes nothing and is dropped, with the
/// havoc-only processes it ran for. `None` when no run took a step at a havoc.
fn subsume(procs: &mut Vec<Proc>, collapsed: &mut Vec<(usize, String)>) -> Option<HavocStep> {
    let is_havoc = |s: &Stmt| matches!(s.kind, StmtKind::Havoc);
    let mut places = Vec::new();
    let mut dropped = Vec::new();
    procs.retain_mut(|proc| {
        let ran: BTreeSet<usize> = proc
            .actions
            .iter()
            .map(|a| a.stmt)
            .filter(|i| is_havoc(&proc.stmts[*i]))
            .collect();
        if ran.is_empty() {
            return true;
        }
        for &i in &ran {
            let s = &proc.stmts[i];
            if s.places.is_empty() {
                places.push(Place {
                    process: proc.id.clone(),
                    at: s.at.clone(),
                    via: s.via.clone(),
                });
            } else {
                places.extend(s.places.iter().cloned());
            }
        }
        // A step from a node runs that node's statement: the nodes before
        // a havoc are the `from` of the steps that run one.
        let before: BTreeSet<usize> = proc
            .actions
            .iter()
            .filter(|a| ran.contains(&a.stmt))
            .filter_map(|a| a.from)
            .collect();
        let stmts = &proc.stmts;
        proc.actions
            .retain(|a| !is_havoc(&stmts[a.stmt]) && a.to.is_none_or(|t| !before.contains(&t)));
        // A read holds no lock; one in a `Serializable` transaction stops
        // every other run.
        let changes = proc.actions.iter().any(|a| {
            let s = &stmts[a.stmt];
            s.atomic || !matches!(s.kind, StmtKind::Read { .. } | StmtKind::ReadMany { .. })
        });
        if !changes {
            dropped.push((proc.pid, proc.id.clone()));
        }
        changes
    });
    if places.is_empty() {
        return None;
    }
    // A havoc-only process ran for others; all of them are dropped with it.
    dropped.append(collapsed);
    dropped.sort();
    Some(HavocStep { places, dropped })
}

static EMPTY: BTreeSet<Loc> = BTreeSet::new();

/// What the processes of one model share besides advisory keys.
#[derive(Default)]
pub(super) struct Shared {
    pub(super) ref_fns: Vec<(String, String)>,
    pub(super) vlocks: Vec<String>,
    pub(super) slot_keys: BTreeSet<usize>,
}

#[cfg(test)]
mod havoc_equivalence_tests {
    use std::collections::{BTreeMap, BTreeSet};
    use std::time::{Duration, Instant};

    use serde_json::{Value, json};

    use super::*;
    use crate::check::report::{self, PlaceFinding, Promise};
    use crate::check::run::{self, Budget, Checker};
    use crate::check::{Verdict, guarded};
    use crate::ir::Ir;

    fn at(line: u32) -> String {
        format!("src/order.ts:{line}:1")
    }

    fn proc_json(id: &str, line: u32, body: Vec<Value>) -> Value {
        json!({
            "id": id,
            "trigger": {"kind": "http", "route": format!("POST /{id}")},
            "at": at(line),
            "body": body,
        })
    }

    fn order_ir(processes: Vec<Value>, promises: Vec<Value>) -> Ir {
        serde_json::from_value(json!({
            "ir": 18,
            "entities": [{
                "name": "Order",
                "status": {"field": "status", "enum": "OrderStatus", "at": "prisma/schema.prisma:1:3"},
                "default": "OPEN",
                "terminal": ["DONE"],
                "generated": ["id"],
                "states": [
                    {"name": "OPEN", "at": "prisma/schema.prisma:2:3"},
                    {"name": "DONE", "at": "prisma/schema.prisma:3:3"},
                ],
                "fields": [{"name": "amount", "at": "prisma/schema.prisma:4:3"}],
            }],
            "processes": processes,
            "transition_tables": [],
            "promises": promises,
            "uncovered": [],
        }))
        .expect("valid IR")
    }

    fn checkers() -> Vec<Checker> {
        let mut out = vec![Checker::everystate()];
        match Checker::tlc() {
            Ok(tlc) => out.push(tlc),
            Err(e) if std::env::var_os("ANABASIS_REQUIRE_TLC").is_some() => panic!("{e:?}"),
            Err(_) => eprintln!("TLC skipped: ANABASIS_TLC_JAR is not set"),
        }
        out
    }

    type StatusDigest = BTreeMap<Promise, (Verdict, BTreeMap<String, BTreeSet<(String, String)>>)>;

    fn run_status_model(
        label: &str,
        ir: &Ir,
        collapse: bool,
        instances: u32,
        symmetry: bool,
        checker: &Checker,
    ) -> (u64, usize, usize, StatusDigest) {
        let entity = &ir.entities[0];
        let mut model = compile_with(
            IrRef::from(ir),
            entity,
            instances,
            (-1, 1),
            Target::Status,
            1,
            1,
            false,
            collapse,
            None,
        )
        .expect("compile succeeds");
        model.symmetry = symmetry;
        let dir = std::env::temp_dir().join(format!(
            "anabasis-heq-st-{label}-{}-{}-{}-{}-{}",
            std::process::id(),
            collapse as u8,
            instances,
            symmetry as u8,
            checker.name()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("tempdir");
        let budget = Budget {
            states: 5_000_000,
            deadline: Instant::now() + Duration::from_secs(600),
        };
        let exp = run::explore(&model, &dir, checker, budget, true).expect("explore succeeds");
        let _ = std::fs::remove_dir_all(&dir);
        assert!(
            exp.over.is_none(),
            "unexpected budget overrun: {:?}",
            exp.over
        );
        let unguarded = guarded::unguarded(&ir.processes, entity);
        let rep = report::entity_report(entity, &model, &exp, &unguarded, Duration::ZERO);
        let mut digest: StatusDigest = BTreeMap::new();
        for pr in &rep.promises {
            let mut places: BTreeMap<String, BTreeSet<(String, String)>> = BTreeMap::new();
            for f in pr.per_place() {
                match f {
                    PlaceFinding::Write {
                        at, transitions, ..
                    } => {
                        let ts = places.entry(at.to_string()).or_default();
                        for t in transitions {
                            let last = t.trace().last().expect("non-empty trace").clone();
                            assert_eq!(last.at, *at, "trace must end at reported place");
                            ts.insert((t.from.to_owned(), t.to.to_owned()));
                        }
                    }
                    PlaceFinding::Unguarded { at, .. } => {
                        places.entry(at.to_string()).or_default();
                    }
                    PlaceFinding::State { state, .. } => {
                        places.entry(state.to_owned()).or_default();
                    }
                }
            }
            digest.insert(pr.promise, (pr.verdict, places));
        }
        (
            exp.distinct,
            model.procs.len(),
            model.collapsed.len(),
            digest,
        )
    }

    fn run_user_model(
        label: &str,
        ir: &Ir,
        collapse: bool,
        instances: u32,
        symmetry: bool,
        checker: &Checker,
    ) -> (u64, usize, usize, Verdict, BTreeSet<String>) {
        let entity = &ir.entities[0];
        let promise = &ir.promises[0];
        let mut model = compile_with(
            IrRef::from(ir),
            entity,
            instances,
            (-1, 1),
            Target::Promise(promise),
            1,
            1,
            false,
            collapse,
            None,
        )
        .expect("compile succeeds");
        model.symmetry = symmetry;
        let dir = std::env::temp_dir().join(format!(
            "anabasis-heq-up-{label}-{}-{}-{}-{}-{}",
            std::process::id(),
            collapse as u8,
            instances,
            symmetry as u8,
            checker.name()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("tempdir");
        let budget = Budget {
            states: 5_000_000,
            deadline: Instant::now() + Duration::from_secs(600),
        };
        let exp = run::explore(&model, &dir, checker, budget, true).expect("explore succeeds");
        let _ = std::fs::remove_dir_all(&dir);
        assert!(
            exp.over.is_none(),
            "unexpected budget overrun: {:?}",
            exp.over
        );
        let rep = report::promise_report(promise, &model, &exp, Vec::new(), Duration::ZERO);
        let mut places = BTreeSet::new();
        for f in rep.per_place() {
            let last = f.trace().last().expect("non-empty trace").clone();
            assert_eq!(last.at, *f.at, "trace must end at reported place");
            places.insert(f.at.to_string());
        }
        (
            exp.distinct,
            model.procs.len(),
            model.collapsed.len(),
            rep.verdict,
            places,
        )
    }

    fn assert_status_reduced_matches_unreduced(label: &str, ir: &Ir, expected_collapsed: usize) {
        for instances in [1u32, 2] {
            for symmetry in [false, true] {
                let mut reduced_results = Vec::new();
                for checker in checkers() {
                    let unred = run_status_model(label, ir, false, instances, symmetry, &checker);
                    let red = run_status_model(label, ir, true, instances, symmetry, &checker);
                    assert_eq!(
                        red.2,
                        expected_collapsed,
                        "{label} (instances={instances}, sym={symmetry}, {}): unexpected collapsed count",
                        checker.name()
                    );
                    assert_eq!(
                        red.3,
                        unred.3,
                        "{label} (instances={instances}, sym={symmetry}, {}): reduced vs unreduced mismatch",
                        checker.name()
                    );
                    assert!(
                        red.0 <= unred.0,
                        "{label}: reduced states ({}) exceeded unreduced ({})",
                        red.0,
                        unred.0
                    );
                    reduced_results.push((checker.name(), red));
                }
                if reduced_results.len() == 2 {
                    assert_eq!(
                        reduced_results[0].1, reduced_results[1].1,
                        "{label} (instances={instances}, sym={symmetry}): everystate vs TLC mismatch"
                    );
                }
            }
        }
    }

    fn assert_user_reduced_matches_unreduced(label: &str, ir: &Ir, expected_collapsed: usize) {
        for instances in [1u32, 2] {
            for symmetry in [false, true] {
                let mut reduced_results = Vec::new();
                for checker in checkers() {
                    let unred = run_user_model(label, ir, false, instances, symmetry, &checker);
                    let red = run_user_model(label, ir, true, instances, symmetry, &checker);
                    assert_eq!(
                        red.2,
                        expected_collapsed,
                        "{label} (instances={instances}, sym={symmetry}, {}): unexpected collapsed count",
                        checker.name()
                    );
                    assert_eq!(
                        (red.3, &red.4),
                        (unred.3, &unred.4),
                        "{label} (instances={instances}, sym={symmetry}, {}): reduced vs unreduced mismatch",
                        checker.name()
                    );
                    reduced_results.push((checker.name(), red));
                }
                if reduced_results.len() == 2 {
                    assert_eq!(
                        reduced_results[0].1, reduced_results[1].1,
                        "{label} (instances={instances}, sym={symmetry}): everystate vs TLC mismatch"
                    );
                }
            }
        }
    }

    fn order_create_and_promise() -> (Value, Vec<Value>) {
        let create = proc_json(
            "Order.create",
            1,
            vec![json!({
                "op": "create",
                "entity": "Order",
                "status": {"default": true},
                "set": {"amount": 0},
                "at": at(2),
            })],
        );
        let promise = vec![json!({
            "name": "amount-non-negative",
            "entity": "Order",
            "at": "anabasis.promises.ts:1:1",
            "holds": {"cmp": [{"field": "amount"}, ">=", 0]},
        })];
        (create, promise)
    }

    #[test]
    fn reduced_matches_unreduced_in_tx_rc() {
        let (create, promise) = order_create_and_promise();
        let rc_ir = order_ir(
            vec![
                create,
                proc_json(
                    "Sync.a",
                    10,
                    vec![json!({
                        "op": "transaction",
                        "isolation": "read_committed",
                        "at": at(11),
                        "body": [{"op": "havoc", "entity": "Order", "at": at(12)}],
                    })],
                ),
                proc_json(
                    "Sync.b",
                    20,
                    vec![json!({
                        "op": "transaction",
                        "isolation": "read_committed",
                        "at": at(21),
                        "body": [
                            {"op": "havoc", "entity": "Order", "at": at(22)},
                            {"op": "havoc", "entity": "Order", "at": at(23)},
                        ],
                    })],
                ),
            ],
            promise,
        );
        assert_status_reduced_matches_unreduced("in-tx-rc", &rc_ir, 1);
        assert_user_reduced_matches_unreduced("in-tx-rc-user", &rc_ir, 1);
    }

    #[test]
    fn reduced_matches_unreduced_in_tx_serializable() {
        let (create, promise) = order_create_and_promise();
        let ser_ir = order_ir(
            vec![
                create,
                proc_json(
                    "Ser.a",
                    10,
                    vec![json!({
                        "op": "transaction",
                        "isolation": "serializable",
                        "at": at(11),
                        "body": [{"op": "havoc", "entity": "Order", "at": at(12)}],
                    })],
                ),
                proc_json(
                    "Ser.b",
                    20,
                    vec![json!({
                        "op": "transaction",
                        "isolation": "serializable",
                        "at": at(21),
                        "body": [{"op": "havoc", "entity": "Order", "at": at(22)}],
                    })],
                ),
            ],
            promise,
        );
        assert_status_reduced_matches_unreduced("in-tx-serializable", &ser_ir, 1);
        assert_user_reduced_matches_unreduced("in-tx-serializable-user", &ser_ir, 1);
    }

    #[test]
    fn reduced_matches_unreduced_in_tx_optional_throw() {
        let (create, promise) = order_create_and_promise();
        let throw_ir = order_ir(
            vec![
                create,
                proc_json(
                    "Try.a",
                    10,
                    vec![json!({
                        "op": "transaction",
                        "isolation": "read_committed",
                        "at": at(11),
                        "body": [
                            {"op": "havoc", "entity": "Order", "at": at(12)},
                            {"op": "if", "cond": "opaque", "at": at(13), "then": [{"op": "throw", "at": at(14)}], "otherwise": []},
                        ],
                    })],
                ),
                proc_json(
                    "Try.b",
                    20,
                    vec![json!({
                        "op": "transaction",
                        "isolation": "read_committed",
                        "at": at(21),
                        "body": [
                            {"op": "havoc", "entity": "Order", "at": at(22)},
                            {"op": "if", "cond": "opaque", "at": at(23), "then": [{"op": "throw", "at": at(24)}], "otherwise": []},
                        ],
                    })],
                ),
            ],
            promise,
        );
        assert_status_reduced_matches_unreduced("in-tx-opt-throw", &throw_ir, 1);
        assert_user_reduced_matches_unreduced("in-tx-opt-throw-user", &throw_ir, 1);
    }

    #[test]
    fn reduced_matches_unreduced_in_tx_advisory_lock() {
        let (create, promise) = order_create_and_promise();
        let adv_key = json!({"fn": "order_lock", "parts": ["orders"]});
        let adv_ir = order_ir(
            vec![
                create,
                proc_json(
                    "Order.close",
                    30,
                    vec![json!({
                        "op": "transaction",
                        "isolation": "read_committed",
                        "at": at(31),
                        "body": [
                            {"op": "lock", "kind": "key", "key": adv_key, "at": at(32)},
                            {"op": "read", "entity": "Order", "row": {"id": "id"}, "where": "any", "bind": "o", "on_no_match": "throw", "at": at(33)},
                            {"op": "if", "cond": {"status": "o", "not_in": ["OPEN"]}, "at": at(34), "then": [{"op": "throw", "at": at(35)}], "otherwise": []},
                            {"op": "write", "entity": "Order", "row": {"id": "id"}, "where": "any", "to": "DONE", "on_no_match": "throw", "at": at(36)},
                        ],
                    })],
                ),
                proc_json(
                    "Adv.a",
                    40,
                    vec![json!({
                        "op": "transaction",
                        "isolation": "read_committed",
                        "at": at(41),
                        "body": [
                            {"op": "lock", "kind": "key", "key": adv_key, "at": at(42)},
                            {"op": "havoc", "entity": "Order", "at": at(43)},
                        ],
                    })],
                ),
                proc_json(
                    "Adv.b",
                    50,
                    vec![json!({
                        "op": "transaction",
                        "isolation": "read_committed",
                        "at": at(51),
                        "body": [
                            {"op": "lock", "kind": "key", "key": adv_key, "at": at(52)},
                            {"op": "havoc", "entity": "Order", "at": at(53)},
                        ],
                    })],
                ),
            ],
            promise,
        );
        assert_status_reduced_matches_unreduced("in-tx-adv-lock", &adv_ir, 1);
        assert_user_reduced_matches_unreduced("in-tx-adv-lock-user", &adv_ir, 1);
    }

    #[test]
    fn reduced_matches_unreduced_in_tx_throwing_row_lock() {
        let (create, promise) = order_create_and_promise();
        let row_lock_ir = order_ir(
            vec![
                create,
                proc_json(
                    "RowLock.a",
                    60,
                    vec![json!({
                        "op": "transaction",
                        "isolation": "read_committed",
                        "at": at(61),
                        "body": [
                            {"op": "lock", "kind": "row", "entity": "Order", "row": {"id": "id"}, "throws": true, "at": at(62)},
                            {"op": "havoc", "entity": "Order", "at": at(63)},
                            {"op": "havoc", "entity": "Order", "at": at(64)},
                        ],
                    })],
                ),
                proc_json(
                    "RowLock.b",
                    70,
                    vec![json!({
                        "op": "transaction",
                        "isolation": "read_committed",
                        "at": at(71),
                        "body": [
                            {"op": "lock", "kind": "row", "entity": "Order", "row": {"id": "id"}, "throws": true, "at": at(72)},
                            {"op": "havoc", "entity": "Order", "at": at(73)},
                            {"op": "havoc", "entity": "Order", "at": at(74)},
                        ],
                    })],
                ),
            ],
            promise,
        );
        assert_status_reduced_matches_unreduced("in-tx-row-lock-throws", &row_lock_ir, 1);
        assert_user_reduced_matches_unreduced("in-tx-row-lock-throws-user", &row_lock_ir, 1);
    }

    #[test]
    fn corpus_61_collapses_six_in_tx_cleanups_with_exact_parity() {
        let ir_path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../corpus/cases/61-order-havoc-symmetry/buggy/expected-ir.json");
        let text = std::fs::read_to_string(&ir_path).expect("case 61 expected-ir.json");
        let full_ir: Ir = serde_json::from_str(&text).expect("valid case 61 IR");
        let entity = &full_ir.entities[0];
        let promise = &full_ir.promises[0];

        // Full 6-cleanup IR collapses 5 of the 6 cleanups into 1 representative.
        let full_model = compile_with(
            IrRef::from(&full_ir),
            entity,
            2,
            (-1, 2),
            Target::Promise(promise),
            1,
            1,
            false,
            true,
            None,
        )
        .expect("full model compiles");
        assert_eq!(full_model.collapsed.len(), 5);
        assert_eq!(full_model.procs.len(), 4); // 1 representative cleanup + create + restock + allocate

        let subset_ir = |cleanups: usize| -> Ir {
            let mut ir = full_ir.clone();
            let mut keep = Vec::new();
            let mut kept_cleanups = 0usize;
            for p in &full_ir.processes {
                if p.id.starts_with("OrderCleanupController.") {
                    if kept_cleanups < cleanups {
                        keep.push(p.clone());
                        kept_cleanups += 1;
                    }
                } else {
                    keep.push(p.clone());
                }
            }
            ir.processes = keep;
            ir
        };

        // 1-cleanup IR has the exact same compiled process count and state count as 6-cleanup IR.
        let one_cleanup_ir = subset_ir(1);
        let one_model = compile_with(
            IrRef::from(&one_cleanup_ir),
            entity,
            2,
            (-1, 2),
            Target::Promise(promise),
            1,
            1,
            false,
            true,
            None,
        )
        .expect("1-cleanup model compiles");
        assert_eq!(one_model.collapsed.len(), 0);
        assert_eq!(one_model.procs.len(), 4);

        // 2-cleanup IR: verify reduced vs unreduced parity across everystate and TLC,
        // and verify reduced states < unreduced states.
        let two_cleanup_ir = subset_ir(2);
        let one_ev = run_user_model(
            "case61-1",
            &one_cleanup_ir,
            true,
            2,
            true,
            &Checker::everystate(),
        );
        let full_ev = run_user_model("case61-6", &full_ir, true, 2, true, &Checker::everystate());
        assert_eq!(
            full_ev.0, one_ev.0,
            "6 cleanups reduced must have the same state count as 1 cleanup"
        );
        assert_eq!(full_ev.4.len(), 7); // 1 modeled race + 6 cleanup places
        for checker in checkers() {
            let unred_2 = run_user_model("case61-2", &two_cleanup_ir, false, 1, true, &checker);
            let red_2 = run_user_model("case61-2", &two_cleanup_ir, true, 1, true, &checker);
            assert_eq!(red_2.2, 1);
            assert!(
                red_2.0 < unred_2.0,
                "{}: reduced states ({}) must be strictly smaller than unreduced ({})",
                checker.name(),
                red_2.0,
                unred_2.0
            );
            assert_eq!(
                (red_2.3, &red_2.4),
                (unred_2.3, &unred_2.4),
                "{}: case 61 2-cleanup reduced vs unreduced mismatch",
                checker.name()
            );
            eprintln!(
                "case61 ({}): 6-cleanups(N=2,reduced)={} states (4/9 procs), 2-cleanups(N=1): unreduced={} -> reduced={} states",
                checker.name(),
                full_ev.0,
                unred_2.0,
                red_2.0
            );
        }
    }
}
