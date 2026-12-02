//! Pre-compile IR scans: write-summary resolution, tracked-field closure,
//! exact-read filters, mutations, lease waits, creates and havocs.

use std::collections::BTreeSet;

use super::Target;
use crate::ir::{Cond, Entity, Expr, Ir, Op, Rule, UserPromise};

/// The relations an exact read of `entity` filters on.
pub(super) fn exact_read_fields(ops: &[Op], entity: &str, out: &mut BTreeSet<String>) {
    for op in ops {
        match op {
            Op::Read {
                entity: e,
                matches,
                exact: true,
                ..
            } if e == entity => out.extend(matches.iter().map(|m| m.field.clone())),
            Op::If {
                then, otherwise, ..
            } => {
                exact_read_fields(then, entity, out);
                exact_read_fields(otherwise, entity, out);
            }
            Op::Transaction { body, .. } | Op::ForEach { body, .. } | Op::Block { body, .. } => {
                exact_read_fields(body, entity, out)
            }
            _ => {}
        }
    }
}

/// `ir` with each write summary (`Op::Havoc` with `fields`) resolved for
/// the model of `entity` for `target`: left out when none of its fields is
/// one the model may read, else a havoc of the whole entity, as code the
/// extractor cannot follow is. `docs/model.md`, "Write summaries", says why
/// that keeps every behaviour.
pub(super) fn resolve_summaries<'i>(
    ir: &'i Ir,
    entity: &Entity,
    target: Target<'_>,
) -> std::borrow::Cow<'i, Ir> {
    fn has_summary(ops: &[Op]) -> bool {
        ops.iter().any(|op| match op {
            Op::Havoc { fields, .. } => fields.is_some(),
            Op::If {
                then, otherwise, ..
            } => has_summary(then) || has_summary(otherwise),
            Op::Transaction { body, .. } | Op::ForEach { body, .. } | Op::Block { body, .. } => {
                has_summary(body)
            }
            _ => false,
        })
    }
    fn resolve(ops: &[Op], reads: &dyn Fn(&str, &[String]) -> bool) -> Vec<Op> {
        let mut out = Vec::with_capacity(ops.len());
        for op in ops {
            let op = match op {
                Op::Havoc {
                    entity,
                    fields: Some(fields),
                    at,
                    via,
                } => {
                    if !reads(entity, fields) {
                        continue;
                    }
                    Op::Havoc {
                        entity: entity.clone(),
                        fields: None,
                        at: at.clone(),
                        via: via.clone(),
                    }
                }
                Op::If {
                    cond,
                    at,
                    via,
                    then,
                    otherwise,
                } => Op::If {
                    cond: cond.clone(),
                    at: at.clone(),
                    via: via.clone(),
                    then: resolve(then, reads),
                    otherwise: resolve(otherwise, reads),
                },
                Op::Transaction {
                    isolation,
                    wrapper,
                    at,
                    via,
                    body,
                } => Op::Transaction {
                    isolation: *isolation,
                    wrapper: wrapper.clone(),
                    at: at.clone(),
                    via: via.clone(),
                    body: resolve(body, reads),
                },
                Op::ForEach {
                    source,
                    bind,
                    at,
                    via,
                    body,
                } => Op::ForEach {
                    source: source.clone(),
                    bind: bind.clone(),
                    at: at.clone(),
                    via: via.clone(),
                    body: resolve(body, reads),
                },
                Op::Block {
                    label,
                    at,
                    via,
                    body,
                } => Op::Block {
                    label: *label,
                    at: at.clone(),
                    via: via.clone(),
                    body: resolve(body, reads),
                },
                other => other.clone(),
            };
            out.push(op);
        }
        out
    }
    if !ir.processes.iter().any(|p| has_summary(&p.body)) {
        return std::borrow::Cow::Borrowed(ir);
    }
    // The fields of the promise's own entity its model may read besides its
    // relations, `set_later` and time fields: the status, for the built-in
    // promises; for a user promise, those it names or a filter of a write
    // it depends on brings in, and the status when it counts or rewrites
    // related rows (its model keeps the status then). A lease's model
    // reads every field.
    let status = entity.status.as_ref().map(|s| s.field.clone());
    let own: Option<BTreeSet<String>> = match target {
        Target::Status => Some(status.into_iter().collect()),
        Target::Promise(
            p @ UserPromise {
                rule: Rule::Holds(holds),
                ..
            },
        ) => {
            let mut own = promise_fields(ir, entity, holds);
            let mut counts = Vec::new();
            holds.counts(&mut counts);
            if !counts.is_empty() || p.rewrites_related() {
                own.extend(status);
            }
            Some(own)
        }
        Target::Promise(_) => None,
    };
    // Of any other entity the model may read every field the IR lists; of
    // an entity the IR does not hold, anything, as before. A summary of
    // the lease model's own row is a write even when it sets nothing
    // tracked (a fenced lease asks every write of its row), and so is one
    // of an outbox a consumer is fed by (a filter on a text field the IR
    // does not track may start matching): such a summary is always read.
    let reads = |name: &str, fields: &[String]| -> bool {
        let Some(e) = ir.entities.iter().find(|e| e.name == name) else {
            return true;
        };
        let outbox = ir
            .processes
            .iter()
            .any(|p| p.delivery.as_ref().is_some_and(|d| d.entity == name));
        if outbox || name == entity.name && own.is_none() {
            return true;
        }
        fields.iter().any(|field| {
            let structural = e.relations.iter().any(|r| r.field == *field)
                || e.set_later.contains(field)
                || e.times.iter().any(|f| f.name == *field);
            let listed = e.status.as_ref().is_some_and(|s| s.field == *field)
                || e.fields.iter().any(|f| f.name == *field);
            match (&own, name == entity.name) {
                (Some(own), true) => structural || own.contains(field),
                _ => structural || listed,
            }
        })
    };
    std::borrow::Cow::Owned(Ir {
        processes: ir
            .processes
            .iter()
            .map(|p| crate::ir::Process {
                body: resolve(&p.body, &reads),
                ..p.clone()
            })
            .collect(),
        ..ir.clone()
    })
}

/// Every (entity, field) some write may change, and `(entity, "*")` for an
/// entity code the extractor cannot follow may change.
pub(super) fn mutated(ops: &[Op], out: &mut BTreeSet<(String, String)>) {
    for op in ops {
        match op {
            Op::Write { entity, set, .. } => {
                out.extend(set.keys().map(|f| (entity.clone(), f.clone())));
            }
            Op::Havoc { entity, .. } => {
                out.insert((entity.clone(), "*".into()));
            }
            Op::If {
                then, otherwise, ..
            } => {
                mutated(then, out);
                mutated(otherwise, out);
            }
            Op::Transaction { body, .. } | Op::ForEach { body, .. } | Op::Block { body, .. } => {
                mutated(body, out)
            }
            _ => {}
        }
    }
}

/// The fields a promise's model tracks: those it names, and every `Int`
/// field the filter (`match`) of a write tests when the write changes one
/// of them or the status the promise names, until the set closes. Such a
/// filter decides what the promise sees; left out, it would only match more
/// rows, and the model would show changes the code cannot make.
pub(super) fn promise_fields(ir: &Ir, entity: &Entity, holds: &Expr) -> BTreeSet<String> {
    fn walk(ops: &[Op], entity: &str, status: Option<&str>, set: &mut BTreeSet<String>) -> bool {
        let mut grew = false;
        for op in ops {
            match op {
                Op::Write {
                    entity: e,
                    matches,
                    to,
                    set: writes,
                    ..
                } if e == entity => {
                    let changes = (to.is_some() && status.is_some_and(|f| set.contains(f)))
                        || writes.keys().any(|f| set.contains(f));
                    if changes {
                        for m in matches {
                            grew |= set.insert(m.field.clone());
                        }
                    }
                }
                Op::Transaction { body, .. }
                | Op::ForEach { body, .. }
                | Op::Block { body, .. } => {
                    grew |= walk(body, entity, status, set);
                }
                Op::If {
                    then, otherwise, ..
                } => {
                    grew |= walk(then, entity, status, set);
                    grew |= walk(otherwise, entity, status, set);
                }
                _ => {}
            }
        }
        grew
    }
    let mut set = BTreeSet::new();
    holds.fields(&mut set);
    let status = entity.status.as_ref().map(|s| s.field.as_str());
    while ir.processes.iter().fold(false, |g, p| {
        walk(&p.body, &entity.name, status, &mut set) | g
    }) {}
    set
}

/// The waits every `elapsed` test on `field` of a read compares with.
pub(super) fn waits(ops: &[Op], field: &str, out: &mut Vec<i64>) {
    fn cond(c: &Cond, field: &str, out: &mut Vec<i64>) {
        match c {
            Cond::Elapsed { stamp, ms } if stamp.ends_with(&format!(".{field}")) => out.push(*ms),
            Cond::Not(c) => cond(c, field, out),
            Cond::And(cs) | Cond::Or(cs) => cs.iter().for_each(|c| cond(c, field, out)),
            _ => {}
        }
    }
    for op in ops {
        match op {
            Op::If {
                cond: c,
                then,
                otherwise,
                ..
            } => {
                cond(c, field, out);
                waits(then, field, out);
                waits(otherwise, field, out);
            }
            Op::Transaction { body, .. } | Op::ForEach { body, .. } | Op::Block { body, .. } => {
                waits(body, field, out)
            }
            _ => {}
        }
    }
}

/// Whether a body runs code the extractor cannot follow on `entity`.
/// Whether some statement of `ops` creates a row of `entity`.
pub(super) fn creates_entity(ops: &[Op], entity: &str) -> bool {
    ops.iter().any(|op| match op {
        Op::Create { entity: e, .. } => e == entity,
        Op::If {
            then, otherwise, ..
        } => creates_entity(then, entity) || creates_entity(otherwise, entity),
        Op::Transaction { body, .. } | Op::ForEach { body, .. } | Op::Block { body, .. } => {
            creates_entity(body, entity)
        }
        _ => false,
    })
}

pub(super) fn has_havoc(ops: &[Op], entity: &str) -> bool {
    ops.iter().any(|op| match op {
        Op::Havoc { entity: e, .. } => e == entity,
        Op::If {
            then, otherwise, ..
        } => has_havoc(then, entity) || has_havoc(otherwise, entity),
        Op::Transaction { body, .. } | Op::ForEach { body, .. } | Op::Block { body, .. } => {
            has_havoc(body, entity)
        }
        _ => false,
    })
}
