//! Pre-compile IR scans: write-summary resolution, tracked-field closure,
//! exact-read filters, mutations, lease waits, creates and havocs.

use std::collections::BTreeSet;

use super::{IrRef, Target};
use crate::ir::{Cond, Entity, Expr, Ir, Op, Rule, UserPromise};

/// Visits every operation of `ops` in pre-order.
pub(super) fn walk_ops(ops: &[Op], visit: &mut impl FnMut(&Op)) {
    for op in ops {
        visit(op);
        match op {
            Op::If {
                then, otherwise, ..
            } => {
                walk_ops(then, visit);
                walk_ops(otherwise, visit);
            }
            Op::Transaction { body, .. } | Op::ForEach { body, .. } | Op::Block { body, .. } => {
                walk_ops(body, visit);
            }
            _ => {}
        }
    }
}

/// Whether any operation in `ops` (recursively) satisfies `pred`.
pub(super) fn any_op(ops: &[Op], pred: &impl Fn(&Op) -> bool) -> bool {
    ops.iter().any(|op| {
        pred(op)
            || match op {
                Op::If {
                    then, otherwise, ..
                } => any_op(then, pred) || any_op(otherwise, pred),
                Op::Transaction { body, .. }
                | Op::ForEach { body, .. }
                | Op::Block { body, .. } => any_op(body, pred),
                _ => false,
            }
    })
}

/// The relations an exact read of `entity` filters on.
pub(super) fn exact_read_fields(ops: &[Op], entity: &str, out: &mut BTreeSet<String>) {
    walk_ops(ops, &mut |op| {
        if let Op::Read {
            entity: e,
            matches,
            exact: true,
            ..
        } = op
            && e == entity
        {
            out.extend(matches.iter().map(|m| m.field.clone()));
        }
    });
}

/// `ir` with each write summary (`Op::Havoc` with `fields`) resolved for
/// the model of `entity` for `target`: left out when none of its fields is
/// one the model may read, else a havoc of the whole entity, as code the
/// extractor cannot follow is. `docs/model.md`, "Write summaries", says why
/// that keeps every behaviour.
pub(super) fn resolve_summaries(ir: IrRef<'_>, entity: &Entity, target: Target<'_>) -> Option<Ir> {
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
    if !ir.processes.iter().any(|p| {
        any_op(&p.body, &|op| {
            matches!(
                op,
                Op::Havoc {
                    fields: Some(_),
                    ..
                }
            )
        })
    }) {
        return None;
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
        Target::Refine { fields, .. } => Some(refine_fields(ir, entity, fields)),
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
    Some(Ir {
        ir: ir.ir,
        entities: ir.entities.to_vec(),
        processes: ir
            .processes
            .iter()
            .map(|p| crate::ir::Process {
                body: resolve(&p.body, &reads),
                ..p.clone()
            })
            .collect(),
        transition_tables: ir.transition_tables.to_vec(),
        promises: ir.promises.to_vec(),
        providers: ir.providers.to_vec(),
        assumptions: Vec::new(),
        uncovered: Vec::new(),
    })
}

/// Every (entity, field) some write may change, and `(entity, "*")` for an
/// entity code the extractor cannot follow may change.
pub(super) fn mutated(ops: &[Op], out: &mut BTreeSet<(String, String)>) {
    walk_ops(ops, &mut |op| match op {
        Op::Write { entity, set, .. } => {
            out.extend(set.keys().map(|f| (entity.clone(), f.clone())));
        }
        Op::Havoc { entity, .. } => {
            out.insert((entity.clone(), "*".into()));
        }
        _ => {}
    });
}

/// The fields a promise's model tracks: those it names, and every `Int`
/// field the filter (`match`) of a write tests when the write changes one
/// of them or the status the promise names, until the set closes. Such a
/// filter decides what the promise sees; left out, it would only match more
/// rows, and the model would show changes the code cannot make.
pub(super) fn promise_fields(ir: IrRef<'_>, entity: &Entity, holds: &Expr) -> BTreeSet<String> {
    let mut set = BTreeSet::new();
    holds.fields(&mut set);
    close_fields(ir, entity, set)
}

/// The fields a refinement's concrete model tracks: the entity's status (when
/// present), every configured/referenced field, and every filter field a write
/// changing them tests, until closed.
pub(super) fn refine_fields(ir: IrRef<'_>, entity: &Entity, fields: &[String]) -> BTreeSet<String> {
    let mut set: BTreeSet<String> = fields.iter().cloned().collect();
    if let Some(status) = &entity.status {
        set.insert(status.field.clone());
    }
    close_fields(ir, entity, set)
}

fn close_fields(ir: IrRef<'_>, entity: &Entity, mut set: BTreeSet<String>) -> BTreeSet<String> {
    let status = entity.status.as_ref().map(|s| s.field.as_str());
    loop {
        let mut grew = false;
        for p in ir.processes.iter() {
            walk_ops(&p.body, &mut |op| {
                if let Op::Write {
                    entity: e,
                    matches,
                    to,
                    set: writes,
                    ..
                } = op
                    && *e == entity.name
                {
                    let changes = (to.is_some() && status.is_some_and(|f| set.contains(f)))
                        || writes.keys().any(|f| set.contains(f));
                    if changes {
                        for m in matches {
                            grew |= set.insert(m.field.clone());
                        }
                    }
                }
            });
        }
        if !grew {
            return set;
        }
    }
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
    walk_ops(ops, &mut |op| {
        if let Op::If { cond: c, .. } = op {
            cond(c, field, out);
        }
    });
}
