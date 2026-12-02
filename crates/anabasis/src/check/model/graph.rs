//! Control-flow graph layout ([`G`]), local path enumeration, condition
//! narrowing, delta tracking, and liveness analysis.

use std::collections::{BTreeMap, BTreeSet};
use std::rc::Rc;

use super::names::{delta_field, pend_field};
use super::proc::{Body, G, Memo, Path, ProcCompiler, SNode};
use super::{
    DELIVERED, KNOWN, Micro, NO_ROW, Outcome, PCond, Stamp, Stmt, StmtKind, TOOK, UNKNOWN,
};
use crate::ir::{LeaseKind, Loc};

impl<'m> ProcCompiler<'m> {
    /// Where the commit pause of a transaction is reported: its last statement.
    fn stmts_at(&self, body: &[SNode]) -> Loc {
        fn last(block: &[SNode]) -> Option<&Loc> {
            block.iter().rev().find_map(|n| match n {
                SNode::Stmt(s) => Some(&s.at),
                SNode::If {
                    then, otherwise, ..
                } => last(otherwise).or_else(|| last(then)),
                SNode::Tx { body, .. } => last(body),
                SNode::Loop {
                    untracked, tracked, ..
                } => untracked
                    .iter()
                    .chain(tracked.iter().flat_map(|(_, _, b)| b))
                    .find_map(|b| last(&b.nodes)),
                SNode::Block { body, .. } => last(body),
                SNode::Throw | SNode::Hear { .. } | SNode::Leave(_) => None,
            })
        }
        last(body).cloned().unwrap_or(Loc {
            file: String::new(),
            line: 0,
            column: 0,
        })
    }

    fn add(&mut self, node: G) -> usize {
        self.graph.push(node);
        self.graph.len() - 1
    }

    /// Lays out a block before `next`; returns its entry node.
    pub(super) fn flatten(&mut self, block: &[SNode], next: usize, tx: Option<bool>) -> usize {
        let mut next = next;
        for node in block.iter().rev() {
            next = match node {
                SNode::Stmt(stmt) => {
                    let mut stmt = stmt.clone();
                    stmt.in_tx = tx.is_some();
                    stmt.atomic = tx == Some(true);
                    self.stmts.push(stmt);
                    let stmt = self.stmts.len() - 1;
                    self.add(G::Stmt { stmt, next })
                }
                SNode::If {
                    cond,
                    at,
                    then,
                    otherwise,
                } => {
                    let then = self.flatten(then, next, tx);
                    let otherwise = self.flatten(otherwise, next, tx);
                    self.add(G::Branch {
                        cond: cond.clone(),
                        at: at.clone(),
                        then,
                        otherwise,
                    })
                }
                SNode::Tx { atomic, body } => {
                    let mut end = self.add(G::TxEnd {
                        atomic: *atomic,
                        next,
                    });
                    // A transaction with pending changes to related rows'
                    // numbers commits in a step of its own: they take no
                    // lock, so another transaction may hold pending changes
                    // too, and read the numbers between this one's last
                    // statement and its commit. (A serializable one is one
                    // step: the database aborts one of two that conflict.)
                    // A call is seen at once, before the commit, so the same
                    // holds for a transaction that makes one.
                    if creates(body) || calls(body) || (!*atomic && writes_related(body)) {
                        self.stmts.push(Stmt {
                            kind: StmtKind::Commit {
                                serializable: *atomic,
                            },
                            at: self.stmts_at(body),
                            via: vec![],
                            in_tx: true,
                            atomic: false,
                            needs_born: false,
                            needs_set: None,
                            parent: false,
                            in_loop: false,
                            places: Vec::new(),
                        });
                        let stmt = self.stmts.len() - 1;
                        end = self.add(G::Stmt { stmt, next: end });
                    }
                    self.flatten(body, end, Some(*atomic))
                }
                SNode::Throw => self.add(G::Throw { tx }),
                SNode::Block { label, body } => {
                    let outer = self.after_block.insert(*label, next);
                    let entry = self.flatten(body, next, tx);
                    match outer {
                        Some(n) => self.after_block.insert(*label, n),
                        None => self.after_block.remove(label),
                    };
                    entry
                }
                // Never out of a loop or a transaction (`ir::Op::Block`).
                SNode::Leave(label) => self.after_block[label],
                SNode::Hear { field, from } => self.add(G::Hear {
                    field: field.clone(),
                    from: from.clone(),
                    next,
                }),
                SNode::Loop {
                    resets,
                    choose,
                    untracked,
                    tracked,
                } => {
                    // (untracked)* [tracked (untracked)*]: a row is listed once.
                    let after = self.loop_of(untracked, resets, choose, next, tx);
                    match tracked {
                        Some((field, filter, bodies)) => {
                            let mut options = vec![after];
                            for body in bodies {
                                let next = self.flatten(&body.nodes, after, tx);
                                options.push(self.add(G::IterStart {
                                    resets: resets.clone(),
                                    choose: choose.clone(),
                                    element: Some((field.clone(), filter.clone())),
                                    next,
                                }));
                            }
                            let middle = self.add(G::Choice { options });
                            self.loop_of(untracked, resets, choose, middle, tx)
                        }
                        None => after,
                    }
                }
            };
        }
        next
    }

    /// Any number of iterations, each one of `bodies`, then `exit`.
    fn loop_of(
        &mut self,
        bodies: &[Body],
        resets: &[String],
        choose: &[String],
        exit: usize,
        tx: Option<bool>,
    ) -> usize {
        if bodies.is_empty() {
            return exit;
        }
        let head = self.add(G::LoopHead {
            iterate: vec![],
            exit,
        });
        let mut iterate = Vec::new();
        for body in bodies {
            let first = self.stmts.len();
            let next = self.flatten(&body.nodes, head, tx);
            self.stmts[first..]
                .iter_mut()
                .for_each(|s| s.in_loop = true);
            iterate.push(self.add(G::IterStart {
                resets: resets.to_vec(),
                choose: choose.to_vec(),
                element: None,
                next,
            }));
        }
        if let G::LoopHead { iterate: slot, .. } = &mut self.graph[head] {
            *slot = iterate;
        }
        head
    }

    /// Every local path from `node` to the next statement or the end of the
    /// run, each once. An opaque test that narrows nothing leaves no mark on
    /// a path (its guard is `TRUE` and it sets nothing), so the two ways
    /// past it are one when they meet again: the paths from each node are
    /// computed once (`docs/model.md`, "Paths"), not once per way to it,
    /// which on code full of such tests would be exponential.
    pub(super) fn paths(&self, node: usize) -> Vec<Path> {
        let mut memo = BTreeMap::new();
        let paths = self.walk(node, &mut BTreeSet::new(), &mut memo);
        drop(memo);
        Rc::try_unwrap(paths).unwrap_or_else(|p| (*p).clone())
    }

    /// The paths from `node`, with `heads` the loop heads the path is in an
    /// iteration of, memoized by both.
    fn walk(&self, node: usize, heads: &mut BTreeSet<usize>, memo: &mut Memo) -> Rc<Vec<Path>> {
        let key = (node, heads.iter().copied().collect::<Vec<_>>());
        if let Some(paths) = memo.get(&key) {
            return paths.clone();
        }
        let mut out = Vec::new();
        // The paths from `next`, after `pre`. Two ways that leave the same
        // mark (none) may reach the same path: it is kept once.
        let then = |out: &mut Vec<Path>,
                    pre: Vec<Micro>,
                    next: usize,
                    heads: &mut BTreeSet<usize>,
                    memo: &mut Memo| {
            for (m, to) in self.walk(next, heads, memo).iter() {
                let path = (pre.iter().chain(m).cloned().collect::<Vec<_>>(), *to);
                if !pre.is_empty() || !out.contains(&path) {
                    out.push(path);
                }
            }
        };
        match &self.graph[node] {
            G::End => out.push((Vec::new(), None)),
            G::Stmt { stmt, next } => {
                let mut stop = Vec::new();
                if matches!(
                    self.stmts[*stmt].kind,
                    StmtKind::Commit { serializable: true }
                ) {
                    stop.push(Micro::Pause);
                }
                out.push((stop, Some(node)));
                if matches!(self.stmts[*stmt].kind, StmtKind::Havoc) {
                    // Code the extractor cannot follow may also do nothing.
                    then(&mut out, Vec::new(), *next, heads, memo);
                }
            }
            G::Branch {
                cond,
                at,
                then: yes,
                otherwise,
            } => {
                for (value, next) in [(true, *yes), (false, *otherwise)] {
                    let narrows = self.narrows(cond, value);
                    let pre = if *cond == PCond::Opaque && narrows.is_empty() {
                        Vec::new()
                    } else {
                        vec![Micro::Branch {
                            cond: cond.clone(),
                            value,
                            narrows,
                            at: at.clone(),
                        }]
                    };
                    then(&mut out, pre, next, heads, memo);
                }
            }
            G::TxEnd { atomic, next } => {
                let pre = vec![Micro::TxEnd {
                    atomic: *atomic,
                    commit: true,
                }];
                then(&mut out, pre, *next, heads, memo);
            }
            G::Throw { tx } => {
                let mut m = Vec::new();
                if let Some(atomic) = tx {
                    m.push(Micro::TxEnd {
                        atomic: *atomic,
                        commit: false,
                    });
                }
                m.push(Micro::Throw);
                out.push((m, None));
            }
            G::LoopHead { iterate, exit } => {
                // An iteration that comes back to the head without running a
                // statement did nothing: skipping it is the same behaviour.
                if heads.insert(node) {
                    for next in iterate {
                        then(&mut out, Vec::new(), *next, heads, memo);
                    }
                    // Leaving the loop is not coming back to it: after an
                    // exit, an enclosing loop may start a new iteration (past
                    // a commit) and enter this one again. Cycles that run no
                    // statement still end, at the enclosing head.
                    heads.remove(&node);
                    then(&mut out, Vec::new(), *exit, heads, memo);
                }
            }
            G::IterStart {
                resets,
                choose,
                element,
                next,
            } => {
                let pre = vec![Micro::IterStart {
                    resets: resets.clone(),
                    choose: choose.clone(),
                    element: element.clone(),
                }];
                then(&mut out, pre, *next, heads, memo);
            }
            G::Choice { options } => {
                for next in options {
                    then(&mut out, Vec::new(), *next, heads, memo);
                }
            }
            G::Hear { field, from, next } => {
                let pre = vec![Micro::Hear {
                    field: field.clone(),
                    from: from.clone(),
                }];
                then(&mut out, pre, *next, heads, memo);
            }
        }
        let out = Rc::new(out);
        memo.insert(key, out.clone());
        out
    }

    /// For each field a condition tests: the statuses the tracked row may
    /// have had for the condition to take `value`, when that rules some out
    /// and a missing row could not have taken the branch.
    fn narrows(&self, cond: &PCond, value: bool) -> Vec<(String, Vec<String>)> {
        // `known` serves `no-stale-transition` alone.
        if self.mode.promise {
            return vec![];
        }
        let mut fields = BTreeSet::new();
        cond.fields(&mut fields);
        // What a provider said tells nothing about the status.
        let fields: Vec<String> = fields
            .into_iter()
            .filter(|f| !self.heard.values().any(|h| h == f))
            .collect();
        let domains: Vec<Vec<String>> = fields
            .iter()
            .map(|f| self.domains.get(f).cloned().unwrap_or_default())
            .collect();
        if domains.iter().any(Vec::is_empty) {
            return vec![];
        }
        let mut allowed: Vec<BTreeSet<String>> = vec![BTreeSet::new(); fields.len()];
        let mut combo = vec![0usize; fields.len()];
        loop {
            let vals: BTreeMap<&str, &str> = fields
                .iter()
                .zip(&combo)
                .enumerate()
                .map(|(j, (f, &c))| (f.as_str(), domains[j][c].as_str()))
                .collect();
            if kleene(cond, &vals).is_none_or(|v| v == value) {
                for (j, &c) in combo.iter().enumerate() {
                    allowed[j].insert(domains[j][c].clone());
                }
            }
            let mut j = 0;
            while j < combo.len() {
                combo[j] += 1;
                if combo[j] < domains[j].len() {
                    break;
                }
                combo[j] = 0;
                j += 1;
            }
            if j == combo.len() {
                break;
            }
        }
        let mut out = Vec::new();
        // A field that holds `none` or `other` when the branch is taken says
        // nothing about the status; the step checks that before narrowing.
        for (field, allowed) in fields.iter().zip(allowed) {
            let statuses: Vec<String> = self
                .states
                .iter()
                .filter(|s| allowed.contains(*s))
                .cloned()
                .collect();
            if statuses.len() < self.states.len() {
                out.push((field.clone(), statuses));
            }
        }
        out
    }

    /// Each outcome a statement can have, and whether the run throws right
    /// after it.
    pub(super) fn outcomes(stmt: &Stmt) -> Vec<(Outcome, bool)> {
        match &stmt.kind {
            StmtKind::Create { .. } | StmtKind::ReadMany { .. } => {
                vec![(Outcome::Hit, false), (Outcome::Miss, false)]
            }
            StmtKind::Read {
                throws,
                other: true,
                ..
            } => vec![(Outcome::Other, false), (Outcome::Miss, *throws)],
            StmtKind::Read { throws, .. } | StmtKind::Write { throws, .. } => {
                vec![(Outcome::Hit, false), (Outcome::Miss, *throws)]
            }
            StmtKind::LockRow { throws, .. } => {
                vec![(Outcome::Locked, false), (Outcome::Miss, *throws)]
            }
            StmtKind::LockVal { sure: false, .. } => {
                vec![(Outcome::Locked, false), (Outcome::Miss, false)]
            }
            StmtKind::LockKey { .. } | StmtKind::LockVal { .. } => vec![(Outcome::Locked, false)],
            StmtKind::Commit { .. }
            | StmtKind::Child { .. }
            | StmtKind::Event { .. }
            | StmtKind::Message => vec![(Outcome::Hit, false)],
            StmtKind::Claim { .. } => vec![(Outcome::Hit, false), (Outcome::Miss, false)],
            StmtKind::Havoc | StmtKind::CountHavoc { .. } | StmtKind::MsgHavoc => {
                vec![(Outcome::Changed, false)]
            }
        }
    }

    fn uses_defs(&self, node: usize) -> (BTreeSet<String>, BTreeSet<String>) {
        let mut uses = BTreeSet::new();
        let mut defs = BTreeSet::new();
        match &self.graph[node] {
            G::Stmt { stmt, .. } => match &self.stmts[*stmt].kind {
                StmtKind::Read {
                    field,
                    nums,
                    filter,
                    throws,
                    slot,
                    pick,
                    matches,
                    ..
                } => {
                    defs.extend(field.clone());
                    defs.extend(nums.iter().map(|(_, f)| f.clone()));
                    if *throws && filter.len() < self.states.len() && !self.mode.promise {
                        uses.insert(KNOWN.into());
                    }
                    if *pick {
                        defs.extend(slot.clone());
                    } else {
                        uses.extend(slot.clone());
                    }
                    for (_, _, e) in matches {
                        e.fields(&mut uses);
                    }
                    uses.extend(self.read_deltas(&self.stmts[*stmt]));
                }
                StmtKind::LockRow { slot, .. } | StmtKind::LockKey { slot, .. } => {
                    uses.extend(slot.clone());
                }
                StmtKind::LockVal { value, .. } => value.fields(&mut uses),
                StmtKind::ReadMany { field, .. } => defs.extend(field.clone()),
                StmtKind::Write {
                    field,
                    matches,
                    set,
                    slot,
                    same_as,
                    stamp,
                    ..
                } => {
                    uses.extend(slot.clone());
                    if !self.mode.promise {
                        uses.insert(KNOWN.into());
                    }
                    uses.extend(same_as.clone());
                    // A fenced lease asks every write whether its run took
                    // the lease; a take records it.
                    if self.mode.lease.is_some_and(|l| l.kind == LeaseKind::Fenced) {
                        uses.insert(TOOK.into());
                        if *stamp == Some(Stamp::Now) {
                            defs.insert(TOOK.into());
                        }
                    }
                    for (_, _, e) in matches {
                        e.fields(&mut uses);
                    }
                    for (_, u) in set {
                        u.expr().fields(&mut uses);
                    }
                    defs.extend(field.clone());
                    let pending = self.write_deltas(&self.stmts[*stmt]);
                    uses.extend(pending.iter().cloned());
                    defs.extend(pending);
                }
                // Code the extractor cannot follow may write the row, and
                // take the lease, for the run it is in.
                StmtKind::Havoc if self.mode.lease.is_some_and(|l| l.kind == LeaseKind::Fenced) => {
                    uses.insert(TOOK.into());
                }
                StmtKind::Create { set, .. } => {
                    for (_, e) in set {
                        e.fields(&mut uses);
                    }
                }
                _ => {}
            },
            G::Branch { cond, .. } => {
                cond.fields(&mut uses);
                if !self.narrows(cond, true).is_empty() || !self.narrows(cond, false).is_empty() {
                    uses.insert(KNOWN.into());
                }
            }
            G::IterStart {
                resets,
                choose,
                element,
                ..
            } => {
                defs.extend(resets.iter().cloned());
                defs.extend(choose.iter().cloned());
                if let Some((field, _)) = element {
                    uses.insert(field.clone());
                    uses.insert(KNOWN.into());
                }
            }
            G::Hear { field, .. } => {
                defs.insert(field.clone());
            }
            // A commit counts the rows the run created, and adds its pending
            // changes to related rows' numbers; both it and a rollback
            // forget the latter.
            G::TxEnd { .. } => {
                for i in 0..self.mode.counters.len() {
                    uses.insert(pend_field(i));
                }
                let all = self.all_deltas();
                uses.extend(all.iter().cloned());
                defs.extend(all);
            }
            _ => {}
        }
        if let G::Stmt { stmt, .. } = &self.graph[node] {
            match &self.stmts[*stmt].kind {
                StmtKind::Child { counter } if self.stmts[*stmt].in_tx => {
                    uses.insert(pend_field(*counter));
                }
                StmtKind::Event { key: Some(e), .. } => e.fields(&mut uses),
                StmtKind::Claim { field } => {
                    uses.insert(DELIVERED.into());
                    defs.extend(field.clone());
                }
                _ => {}
            }
        }
        (uses, defs)
    }

    /// The pending-change fields a write on related rows keeps: one per
    /// number it changes, in a transaction.
    fn write_deltas(&self, stmt: &Stmt) -> Vec<String> {
        match &stmt.kind {
            StmtKind::Write {
                rewritten: true,
                set,
                ..
            } if stmt.in_tx => set
                .iter()
                .map(|(i, _)| delta_field(&self.mode.nums[*i]))
                .collect(),
            _ => Vec::new(),
        }
    }

    /// The pending-change fields a read of related rows' numbers adds to
    /// what it sees: those of its own transaction.
    fn read_deltas(&self, stmt: &Stmt) -> Vec<String> {
        let all = self.all_deltas();
        match &stmt.kind {
            StmtKind::Read {
                rewritten: true,
                nums,
                ..
            } if stmt.in_tx => nums
                .iter()
                .map(|(i, _)| delta_field(&self.mode.nums[*i]))
                .filter(|f| all.contains(f))
                .collect(),
            _ => Vec::new(),
        }
    }

    /// Every pending-change field of the process.
    pub(super) fn all_deltas(&self) -> BTreeSet<String> {
        self.stmts
            .iter()
            .flat_map(|s| self.write_deltas(s))
            .collect()
    }

    fn successors(&self, node: usize) -> Vec<usize> {
        match &self.graph[node] {
            G::Stmt { next, .. }
            | G::TxEnd { next, .. }
            | G::IterStart { next, .. }
            | G::Hear { next, .. } => vec![*next],
            G::Branch {
                then, otherwise, ..
            } => vec![*then, *otherwise],
            G::LoopHead { iterate, exit } => iterate.iter().copied().chain([*exit]).collect(),
            G::Choice { options } => options.clone(),
            G::Throw { .. } | G::End => vec![],
        }
    }

    /// The fields each node may read before they are set again.
    pub(super) fn liveness(&self) -> Vec<BTreeSet<String>> {
        let n = self.graph.len();
        let uds: Vec<_> = (0..n).map(|i| self.uses_defs(i)).collect();
        let mut live = vec![BTreeSet::new(); n];
        loop {
            let mut changed = false;
            for i in (0..n).rev() {
                let mut out: BTreeSet<String> = BTreeSet::new();
                for s in self.successors(i) {
                    out.extend(live[s].iter().cloned());
                }
                let (uses, defs) = &uds[i];
                let mut inn: BTreeSet<String> = out.difference(defs).cloned().collect();
                inn.extend(uses.iter().cloned());
                if inn != live[i] {
                    live[i] = inn;
                    changed = true;
                }
            }
            if !changed {
                return live;
            }
        }
    }

    /// What can follow one outcome of the statement at `node`.
    pub(super) fn continuations(&self, node: usize, outcome: Outcome, throws: bool) -> Vec<Path> {
        let G::Stmt { stmt, next } = &self.graph[node] else {
            unreachable!("a statement node")
        };
        let run = Micro::Run {
            stmt: *stmt,
            outcome,
        };
        if throws {
            let mut m = vec![run];
            if self.stmts[*stmt].in_tx {
                m.push(Micro::TxEnd {
                    atomic: self.stmts[*stmt].atomic,
                    commit: false,
                });
            }
            m.push(Micro::Throw);
            return vec![(m, None)];
        }
        let mut out = Vec::new();
        if outcome == Outcome::Changed {
            // Code the extractor cannot follow may change the row again.
            out.push((vec![run.clone()], Some(node)));
        }
        for (mut m, to) in self.paths(*next) {
            m.insert(0, run.clone());
            out.push((m, to));
        }
        out
    }
}

/// Whether a block creates the row (directly, not in a nested transaction).
fn creates(block: &[SNode]) -> bool {
    block.iter().any(|n| match n {
        SNode::Stmt(s) => matches!(s.kind, StmtKind::Create { .. } | StmtKind::Havoc),
        SNode::If {
            then, otherwise, ..
        } => creates(then) || creates(otherwise),
        SNode::Loop {
            untracked, tracked, ..
        } => untracked
            .iter()
            .chain(tracked.iter().flat_map(|(_, _, b)| b))
            .any(|b| creates(&b.nodes)),
        SNode::Tx { body, .. } | SNode::Block { body, .. } => creates(body),
        SNode::Throw | SNode::Hear { .. } | SNode::Leave(_) => false,
    })
}

/// Some statement in `block` stands for a statement on related rows.
fn writes_related(block: &[SNode]) -> bool {
    block.iter().any(|n| match n {
        SNode::Stmt(s) => matches!(
            s.kind,
            StmtKind::Write {
                rewritten: true,
                ..
            }
        ),
        SNode::If {
            then, otherwise, ..
        } => writes_related(then) || writes_related(otherwise),
        SNode::Tx { body, .. } | SNode::Block { body, .. } => writes_related(body),
        SNode::Loop {
            untracked, tracked, ..
        } => untracked
            .iter()
            .chain(tracked.iter().flat_map(|(_, _, b)| b))
            .any(|b| writes_related(&b.nodes)),
        SNode::Throw | SNode::Hear { .. } | SNode::Leave(_) => false,
    })
}

/// Whether a block makes a call a promise counts.
fn calls(block: &[SNode]) -> bool {
    block.iter().any(|n| match n {
        SNode::Stmt(s) => matches!(s.kind, StmtKind::Event { .. }),
        SNode::If {
            then, otherwise, ..
        } => calls(then) || calls(otherwise),
        SNode::Loop {
            untracked, tracked, ..
        } => untracked
            .iter()
            .chain(tracked.iter().flat_map(|(_, _, b)| b))
            .any(|b| calls(&b.nodes)),
        SNode::Tx { body, .. } | SNode::Block { body, .. } => calls(body),
        SNode::Throw | SNode::Hear { .. } | SNode::Leave(_) => false,
    })
}

pub(super) fn has_stmt(block: &[SNode]) -> bool {
    block.iter().any(|n| match n {
        SNode::Stmt(_) => true,
        SNode::If {
            then, otherwise, ..
        } => has_stmt(then) || has_stmt(otherwise),
        SNode::Loop {
            untracked, tracked, ..
        } => {
            untracked.iter().any(|b| has_stmt(&b.nodes))
                || tracked
                    .as_ref()
                    .is_some_and(|(_, _, bs)| bs.iter().any(|b| has_stmt(&b.nodes)))
        }
        SNode::Tx { body, .. } | SNode::Block { body, .. } => has_stmt(body),
        SNode::Throw | SNode::Hear { .. } | SNode::Leave(_) => false,
    })
}

/// Three-valued evaluation of a condition on field values: `None` when the
/// value depends on something the model does not know.
pub fn kleene(cond: &PCond, vals: &BTreeMap<&str, &str>) -> Option<bool> {
    match cond {
        // Numbers, time and what providers said are not in `vals`: only
        // status fields are.
        PCond::Opaque | PCond::Cmp { .. } | PCond::Elapsed { .. } | PCond::Outcome { .. } => None,
        PCond::Status {
            field,
            negated,
            states,
        } => match vals.get(field.as_str()).copied() {
            None | Some(UNKNOWN) => None,
            Some(NO_ROW) => Some(*negated),
            Some(s) => Some(states.iter().any(|x| x == s) != *negated),
        },
        PCond::Matched(field) => match vals.get(field.as_str()).copied() {
            None | Some(UNKNOWN) => None,
            Some(NO_ROW) => Some(false),
            Some(_) => Some(true),
        },
        PCond::Not(c) => kleene(c, vals).map(|v| !v),
        PCond::And(cs) => {
            let mut unknown = false;
            for c in cs {
                match kleene(c, vals) {
                    Some(false) => return Some(false),
                    None => unknown = true,
                    Some(true) => {}
                }
            }
            if unknown { None } else { Some(true) }
        }
        PCond::Or(cs) => {
            let mut unknown = false;
            for c in cs {
                match kleene(c, vals) {
                    Some(true) => return Some(true),
                    None => unknown = true,
                    Some(false) => {}
                }
            }
            if unknown { None } else { Some(false) }
        }
    }
}
