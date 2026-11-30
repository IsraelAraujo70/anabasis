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
pub fn unguarded(processes: &[crate::ir::Process], entity: &Entity) -> Vec<Loc> {
    let mut out = BTreeSet::new();
    for process in processes {
        let mut w = Walk {
            entity,
            binds: BTreeMap::new(),
            out: &mut out,
        };
        w.index(&process.body);
        w.block(&process.body, &mut State::default());
    }
    out.into_iter().collect()
}

/// A row as a static name: `(field, value)` after following `b.field` back
/// to the read that made `b`.
type Ident = (String, String);

#[derive(Clone)]
enum Protect {
    Row(Ident),
    Everything,
}

#[derive(Clone)]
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

struct Walk<'a> {
    entity: &'a Entity,
    /// Read and write binds of the entity, with their row and filter.
    binds: BTreeMap<String, (Row, Where)>,
    out: &'a mut BTreeSet<Loc>,
}

impl Walk<'_> {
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
                Op::Transaction { body, .. } | Op::ForEach { body, .. } => self.index(body),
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
            && let Some((row, _)) = self.binds.get(bind)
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

    fn tested_in(&self, cond: &Cond, out: &mut BTreeSet<String>) {
        match cond {
            Cond::Opaque => {}
            Cond::Status { bind, .. } => {
                out.insert(bind.clone());
            }
            Cond::Matched(bind) => {
                if self
                    .binds
                    .get(bind)
                    .is_some_and(|(_, filter)| self.constrains(filter))
                {
                    out.insert(bind.clone());
                }
            }
            Cond::Not(c) => self.tested_in(c, out),
            Cond::And(cs) | Cond::Or(cs) => cs.iter().for_each(|c| self.tested_in(c, out)),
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
                        Lock::Advisory { key } => self.protect(key),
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
                    at,
                    ..
                } if mine(entity) => {
                    if !self.constrains(filter) && !self.guarded_by_lock(row, state) {
                        self.out.insert(at.clone());
                    }
                }
                Op::Havoc { entity, at, .. } if mine(entity) => {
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
                    let mut tested = BTreeSet::new();
                    self.tested_in(cond, &mut tested);
                    state.tested.extend(tested);
                    self.block(then, &mut state.clone());
                    self.block(otherwise, &mut state.clone());
                }
                Op::ForEach { body, .. } => self.block(body, &mut state.clone()),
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
