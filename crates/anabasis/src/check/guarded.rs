//! `transition-is-guarded`, decided on the IR alone, write by write: a write
//! is guarded when its `where` constrains the status, or when it runs in a
//! transaction that took a lock on its row (or a lock with a constant key)
//! before a read of that row whose status the code tested on the way to it.
//! Whether the other writers respect the same lock is `no-stale-transition`'s
//! question, not this one's.

use std::collections::{BTreeMap, BTreeSet};

use crate::ir::{Cond, Entity, Key, KeyPart, Loc, Lock, Op, Row, Where};

/// The writes (and code the extractor cannot follow) of `entity` that
/// enforce nothing about the status they start from.
pub fn unguarded<'a>(
    processes: impl IntoIterator<Item = &'a crate::ir::Process>,
    entity: &Entity,
) -> Vec<Loc> {
    let mut out = BTreeSet::new();
    for process in processes {
        let mut w = Walk {
            entity,
            binds: BTreeMap::new(),
            out: &mut out,
            leaves: Vec::new(),
        };
        w.index(&process.body);
        w.block(&process.body, &mut State::default());
    }
    out.into_iter().collect()
}

/// A row as a static name: `(field, value)` after following `b.field` back
/// to the read that made `b`.
type Ident = (String, String);

#[derive(Clone, PartialEq)]
enum Protect {
    Row(Ident),
    Everything,
}

#[derive(Clone, PartialEq)]
struct ReadInfo {
    bind: String,
    ident: Option<Ident>,
    protections: Vec<Protect>,
}

#[derive(Clone, Default)]
struct State {
    /// Inside a transaction: the locks taken so far and the reads after them.
    tx: Option<(Vec<Protect>, Vec<ReadInfo>)>,
    /// Binds whose status the code tested so far.
    tested: BTreeSet<String>,
}

impl State {
    /// What holds on both ways to a point.
    fn meet(mut self, other: &State) -> State {
        self.tested.retain(|b| other.tested.contains(b));
        self.tx = match (self.tx, &other.tx) {
            (Some((mut locks, mut reads)), Some((other_locks, other_reads))) => {
                locks.retain(|l| other_locks.contains(l));
                reads.retain(|r| other_reads.contains(r));
                Some((locks, reads))
            }
            _ => None,
        };
        self
    }
}

struct Walk<'a> {
    entity: &'a Entity,
    /// Read and write binds of the entity, with their row and filter.
    binds: BTreeMap<String, (Row, Where)>,
    out: &'a mut BTreeSet<Loc>,
    /// The blocks around, with the state at each `leave` of them so far.
    leaves: Vec<(u32, Vec<State>)>,
}

impl Walk<'_> {
    fn sets_status(&self, fields: &[String]) -> bool {
        self.entity
            .status
            .as_ref()
            .is_none_or(|s| fields.contains(&s.field))
    }

    fn index(&mut self, ops: &[Op]) {
        for op in ops {
            match op {
                Op::Read {
                    entity,
                    row,
                    filter,
                    bind,
                    ..
                } if *entity == self.entity.name => {
                    self.binds
                        .insert(bind.clone(), (row.clone(), filter.clone()));
                }
                Op::Write {
                    entity,
                    row,
                    bind: Some(bind),
                    ..
                } if *entity == self.entity.name => {
                    self.binds.insert(bind.clone(), (row.clone(), Where::Any));
                }
                Op::If {
                    then, otherwise, ..
                } => {
                    self.index(then);
                    self.index(otherwise);
                }
                Op::Transaction { body, .. }
                | Op::ForEach { body, .. }
                | Op::Block { body, .. } => self.index(body),
                _ => {}
            }
        }
    }

    fn constrains(&self, filter: &Where) -> bool {
        let mut names = self.entity.states.iter().map(|s| &s.name);
        match filter {
            Where::Any => false,
            Where::In(set) => names.filter(|s| set.contains(*s)).count() < self.entity.states.len(),
            Where::NotIn(set) => names.any(|s| set.contains(s)),
            // A compare-and-set against the status a read of the entity saw.
            Where::SameAs(bind) => self.binds.contains_key(bind),
        }
    }

    fn ident(&self, row: &Row) -> Option<Ident> {
        let Row::Unique { field, value } = row else {
            return None;
        };
        if value == "?" {
            return None;
        }
        if let Some((bind, rest)) = value.split_once('.')
            && rest == field
            && let Some((row @ Row::Unique { .. }, _)) = self.binds.get(bind)
        {
            return self.ident(row);
        }
        Some((field.clone(), value.clone()))
    }

    fn protect(&self, key: &Key) -> Option<Protect> {
        let Key::Known { parts, .. } = key else {
            return None;
        };
        let mut rows = parts.iter().filter_map(|p| match p {
            KeyPart::Row { row, field, value } => Some((row, field, value)),
            KeyPart::Text(_) => None,
        });
        let Some(first) = rows.next() else {
            return Some(Protect::Everything);
        };
        let ident_of = |(row, field, value): (&String, &String, &String)| {
            (*row == self.entity.name)
                .then(|| {
                    self.ident(&Row::Unique {
                        field: field.clone(),
                        value: value.clone(),
                    })
                })
                .flatten()
        };
        let ident = ident_of(first)?;
        for other in rows {
            if ident_of(other)? != ident {
                return None;
            }
        }
        Some(Protect::Row(ident))
    }

    /// The binds whose status taking the branch `value` of `cond` narrows:
    /// some status of the bind's row could not have taken it, whatever the
    /// opaque parts and the other binds were.
    fn tested_in(&self, cond: &Cond, value: bool, out: &mut BTreeSet<String>) {
        let mut binds = BTreeSet::new();
        mentioned(cond, &mut binds);
        for bind in binds {
            let filter = self.binds.get(&bind).map(|(_, f)| f.clone());
            let narrows = self.entity.states.iter().any(|s| {
                // A read whose filter excludes the row's status found nothing.
                let found = match &filter {
                    Some(Where::In(set)) => set.contains(&s.name),
                    Some(Where::NotIn(set)) => !set.contains(&s.name),
                    _ => true,
                };
                let seen = found.then_some(s.name.as_str());
                kleene(cond, &bind, seen) == Some(!value)
            });
            if narrows {
                out.insert(bind);
            }
        }
    }

    fn block(&mut self, ops: &[Op], state: &mut State) {
        let mine = |e: &String| *e == self.entity.name;
        for op in ops {
            match op {
                Op::Read {
                    entity,
                    row,
                    filter,
                    bind,
                    on_no_match,
                    ..
                } if mine(entity) => {
                    if *on_no_match == crate::ir::OnNoMatch::Throw && self.constrains(filter) {
                        state.tested.insert(bind.clone());
                    }
                    let ident = self.ident(row);
                    if let Some((locks, reads)) = &mut state.tx {
                        reads.push(ReadInfo {
                            bind: bind.clone(),
                            ident,
                            protections: locks.clone(),
                        });
                    }
                }
                Op::Lock { lock, .. } => {
                    let protect = match lock {
                        Lock::Row { entity, row } if mine(entity) => {
                            self.ident(row).map(Protect::Row)
                        }
                        Lock::Key { key } => self.protect(key),
                        _ => None,
                    };
                    if let (Some(p), Some((locks, _))) = (protect, &mut state.tx) {
                        locks.push(p);
                    }
                }
                Op::Write {
                    entity,
                    row,
                    filter,
                    to: Some(_),
                    at,
                    ..
                } if mine(entity) => {
                    if !self.constrains(filter) && !self.guarded_by_lock(row, state) {
                        self.out.insert(at.clone());
                    }
                }
                // A write summary that sets no status is no transition.
                Op::Havoc {
                    entity, fields, at, ..
                } if mine(entity) && fields.as_ref().is_none_or(|f| self.sets_status(f)) => {
                    self.out.insert(at.clone());
                }
                Op::Transaction { body, .. } => {
                    let mut inner = state.clone();
                    inner.tx = Some((Vec::new(), Vec::new()));
                    self.block(body, &mut inner);
                }
                Op::If {
                    cond,
                    then,
                    otherwise,
                    ..
                } => {
                    for (branch, value) in [(then, true), (otherwise, false)] {
                        let mut inner = state.clone();
                        self.tested_in(cond, value, &mut inner.tested);
                        self.block(branch, &mut inner);
                    }
                    // What follows depends on the test only when the other
                    // branch never reaches it.
                    match (falls_through(then), falls_through(otherwise)) {
                        (true, false) => self.tested_in(cond, true, &mut state.tested),
                        (false, true) => self.tested_in(cond, false, &mut state.tested),
                        _ => {}
                    }
                }
                Op::ForEach { body, .. } => self.block(body, &mut state.clone()),
                Op::Leave { label, .. } => {
                    if let Some((_, states)) =
                        self.leaves.iter_mut().rev().find(|(l, _)| l == label)
                    {
                        states.push(state.clone());
                    }
                }
                // What follows a block holds what holds at its end and at
                // each `leave` of it.
                Op::Block { label, body, .. } => {
                    self.leaves.push((*label, Vec::new()));
                    let mut inner = state.clone();
                    self.block(body, &mut inner);
                    let (_, mut ways) = self.leaves.pop().expect("pushed above");
                    if falls_through(body) {
                        ways.push(inner);
                    }
                    if let Some(joined) = ways.into_iter().reduce(|a, b| a.meet(&b)) {
                        *state = joined;
                    }
                }
                _ => {}
            }
        }
    }

    fn guarded_by_lock(&self, row: &Row, state: &State) -> bool {
        let (Some(ident), Some((_, reads))) = (self.ident(row), &state.tx) else {
            return false;
        };
        reads.iter().any(|r| {
            r.ident.as_ref() == Some(&ident)
                && state.tested.contains(&r.bind)
                && r.protections.iter().any(|p| match p {
                    Protect::Everything => true,
                    Protect::Row(i) => *i == ident,
                })
        })
    }
}

fn mentioned(cond: &Cond, out: &mut BTreeSet<String>) {
    match cond {
        Cond::Opaque => {}
        Cond::Status { bind, .. } | Cond::Matched(bind) => {
            out.insert(bind.clone());
        }
        // A test on a number, on time or on what a provider said says nothing
        // about the status.
        // Nor does a test of what a list of rows holds: no row's status in
        // particular.
        Cond::Cmp { .. } | Cond::Elapsed { .. } | Cond::Outcome { .. } | Cond::Some { .. } => {}
        Cond::Not(c) => mentioned(c, out),
        Cond::And(cs) | Cond::Or(cs) => cs.iter().for_each(|c| mentioned(c, out)),
    }
}

/// `cond` when the read `bind` saw `seen` (`None`: it found no row) and
/// everything else is unknown: `None` when that does not decide it.
fn kleene(cond: &Cond, bind: &str, seen: Option<&str>) -> Option<bool> {
    match cond {
        Cond::Opaque => None,
        Cond::Status {
            bind: b,
            negated,
            states,
        } if b == bind => Some(seen.is_some_and(|v| states.iter().any(|s| s == v)) != *negated),
        Cond::Matched(b) if b == bind => Some(seen.is_some()),
        Cond::Status { .. }
        | Cond::Matched(_)
        | Cond::Cmp { .. }
        | Cond::Elapsed { .. }
        | Cond::Outcome { .. }
        | Cond::Some { .. } => None,
        Cond::Not(c) => kleene(c, bind, seen).map(|v| !v),
        Cond::And(cs) => {
            let vals: Vec<_> = cs.iter().map(|c| kleene(c, bind, seen)).collect();
            if vals.contains(&Some(false)) {
                Some(false)
            } else if vals.iter().all(|v| *v == Some(true)) {
                Some(true)
            } else {
                None
            }
        }
        Cond::Or(cs) => {
            let vals: Vec<_> = cs.iter().map(|c| kleene(c, bind, seen)).collect();
            if vals.contains(&Some(true)) {
                Some(true)
            } else if vals.iter().all(|v| *v == Some(false)) {
                Some(false)
            } else {
                None
            }
        }
    }
}

/// Whether running `ops` can reach what follows them (no `throw` or
/// `leave` on every path).
fn falls_through(ops: &[Op]) -> bool {
    !ops.iter().any(|op| match op {
        Op::Throw { .. } | Op::Leave { .. } => true,
        Op::If {
            then, otherwise, ..
        } => !falls_through(then) && !falls_through(otherwise),
        Op::Transaction { body, .. } => !falls_through(body),
        Op::Block { label, body, .. } => !falls_through(body) && !leaves(body, *label),
        _ => false,
    })
}

/// Whether some `leave` in `ops` goes on after the block `label`.
fn leaves(ops: &[Op], label: u32) -> bool {
    ops.iter().any(|op| match op {
        Op::Leave { label: l, .. } => *l == label,
        Op::If {
            then, otherwise, ..
        } => leaves(then, label) || leaves(otherwise, label),
        Op::Block { body, .. } => leaves(body, label),
        _ => false,
    })
}
