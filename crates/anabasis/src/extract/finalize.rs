//! From the extractor's operation tree to IR: keep only what can change which
//! status steps run, name the binds, and write conditions in one normal form.

use std::collections::{BTreeSet, HashMap, HashSet};

use super::ops::{
    BindId, ExitId, Filter, ICond, IKey, IKeyPart, IOp, IRow, IUpdate, IVal, Name, Root, Site,
    block_may_exit, val_binds,
};
use super::{BindInfo, BindKind, EntityInfo};
use crate::ir::{self, Cond, Key, KeyPart, Lock, Op, Row, Update, Val};

pub(crate) fn finalize(
    mut ops: Vec<IOp>,
    binds: &[BindInfo],
    params: &[String],
    ents: &[EntityInfo],
) -> Vec<Op> {
    // Pruning a branch can orphan a read, and dropping the read can empty a
    // branch: repeat until nothing changes.
    let mut size = usize::MAX;
    loop {
        let refs = referenced(&ops);
        ops = normalize(prune(ops, false, false, &refs, &HashMap::new()).0);
        let now = count(&ops);
        if now == size {
            break;
        }
        size = now;
    }
    let refs = referenced(&ops);
    let mut rows = Vec::new();
    collect_rows(&ops, &mut rows);
    let mut r = Render {
        binds,
        ents,
        refs,
        rows,
        names: HashMap::new(),
        used: params.iter().cloned().collect(),
        labels: Vec::new(),
        blocks: 0,
    };
    r.name_defs(&ops);
    r.ops(&ops)
}

fn count(ops: &[IOp]) -> usize {
    ops.iter()
        .map(|op| {
            1 + match op {
                IOp::If {
                    then, otherwise, ..
                } => count(then) + count(otherwise),
                IOp::ForEach { body, .. } | IOp::Tx { body, .. } | IOp::Block { body, .. } => {
                    count(body)
                }
                _ => 0,
            }
        })
        .sum()
}

/// Binds something depends on: a condition, a loop over a read, or a value
/// a create or write uses.
fn referenced(ops: &[IOp]) -> HashSet<BindId> {
    let mut out = Vec::new();
    fn walk(ops: &[IOp], out: &mut Vec<BindId>) {
        for op in ops {
            match op {
                IOp::Create { set, .. } => val_binds(set.iter().map(|(_, v)| v), out),
                IOp::Call { args, .. } => val_binds(args.iter().map(|(_, v)| v), out),
                IOp::Claim { key, .. } => {
                    for (_, name) in key {
                        if let Some(Name {
                            root: Root::Bind(b),
                            ..
                        }) = name
                        {
                            out.push(*b);
                        }
                    }
                }
                IOp::Write {
                    set,
                    matches,
                    same_as,
                    ..
                } => {
                    val_binds(set.iter().map(|(_, u)| u.val()), out);
                    val_binds(matches.iter().map(|(_, _, v)| v), out);
                    out.extend(same_as.iter().copied());
                }
                IOp::Read { matches, .. } | IOp::Aggregate { matches, .. } => {
                    val_binds(matches.iter().map(|(_, _, v)| v), out);
                }
                // A lock on a row named through a read (its parent row,
                // `seat.showId`) keeps that read.
                IOp::LockRow {
                    row:
                        IRow::Unique {
                            value: Some(name), ..
                        },
                    ..
                } => {
                    if let Root::Bind(b) = &name.root {
                        out.push(*b);
                    }
                }
                IOp::If {
                    cond,
                    then,
                    otherwise,
                    ..
                } => {
                    cond.binds(out);
                    walk(then, out);
                    walk(otherwise, out);
                }
                IOp::ForEach { source, body, .. } => {
                    out.extend(source.iter().copied());
                    walk(body, out);
                }
                IOp::Tx { body, .. } | IOp::Block { body, .. } => walk(body, out),
                _ => {}
            }
        }
    }
    walk(ops, &mut out);
    out.into_iter().collect()
}

/// Drops what cannot change which status steps run. `after` says whether a
/// status step may follow this block; a `throw` with nothing after it and no
/// transaction to roll back only ends the process early. `labels`: the
/// blocks around, with whether a status step may follow each.
fn prune(
    ops: Vec<IOp>,
    after: bool,
    in_tx: bool,
    refs: &HashSet<BindId>,
    labels: &HashMap<ExitId, bool>,
) -> (Vec<IOp>, bool) {
    let mut out = Vec::new();
    let mut after = after;
    let mut effect = false;
    for op in ops.into_iter().rev() {
        match op {
            IOp::Create { .. }
            | IOp::Write { .. }
            | IOp::Havoc { .. }
            | IOp::Claim { .. }
            | IOp::Call { .. } => {
                out.push(op);
                after = true;
                effect = true;
            }
            IOp::Read { bind, .. } | IOp::ReadMany { bind, .. } | IOp::Aggregate { bind, .. } => {
                if refs.contains(&bind) {
                    out.push(op);
                    after = true;
                    effect = true;
                }
            }
            IOp::LockRow { .. } | IOp::LockKey { .. } => out.push(op),
            // An answer nothing tests changes no step.
            IOp::Ask { bind, .. } => {
                if refs.contains(&bind) {
                    out.push(op);
                }
            }
            IOp::Throw { .. } => {
                if after || in_tx {
                    out.push(op);
                }
            }
            IOp::If {
                cond,
                site,
                then,
                otherwise,
            } => {
                let (then, te) = prune(then, after, in_tx, refs, labels);
                let (otherwise, oe) = prune(otherwise, after, in_tx, refs, labels);
                if then.is_empty() && otherwise.is_empty() {
                    continue;
                }
                if te || oe {
                    after = true;
                    effect = true;
                }
                out.push(IOp::If {
                    cond,
                    site,
                    then,
                    otherwise,
                });
            }
            IOp::ForEach {
                source,
                bind,
                site,
                body,
            } => {
                if !prune(body.clone(), after, in_tx, refs, labels).1 {
                    continue;
                }
                // The next iteration is a status step after this one.
                let (body, _) = prune(body, true, in_tx, refs, labels);
                out.push(IOp::ForEach {
                    source,
                    bind,
                    site,
                    body,
                });
                after = true;
                effect = true;
            }
            IOp::Tx {
                isolation,
                wrapper,
                site,
                body,
            } => {
                let (body, has) = prune(body, after, true, refs, labels);
                if !has {
                    continue;
                }
                out.push(IOp::Tx {
                    isolation,
                    wrapper,
                    site,
                    body,
                });
                after = true;
                effect = true;
            }
            IOp::Block { label, site, body } => {
                let mut inner = labels.clone();
                inner.insert(label, after);
                let (body, has) = prune(body, after, in_tx, refs, &inner);
                if body.is_empty() {
                    continue;
                }
                if has {
                    after = true;
                    effect = true;
                }
                out.push(IOp::Block { label, site, body });
            }
            // What comes before a block's exit goes on after the block.
            // A status step may follow what comes before a block's exit
            // when one may follow the block: an effect for the branch around.
            IOp::Exit(t) => {
                if let Some(follows) = labels.get(&t) {
                    out.push(op);
                    after = *follows;
                    effect |= *follows;
                }
            }
        }
    }
    out.reverse();
    (out, effect)
}

/// Empty branches go: `if c then [] else E` becomes `if not c then E`.
fn normalize(ops: Vec<IOp>) -> Vec<IOp> {
    let mut out = Vec::new();
    for op in ops {
        match op {
            IOp::If {
                cond,
                site,
                then,
                otherwise,
            } => {
                let then = normalize(then);
                let otherwise = normalize(otherwise);
                match (then.is_empty(), otherwise.is_empty()) {
                    (true, true) => {}
                    (true, false) => out.push(IOp::If {
                        cond: cond.not(),
                        site,
                        then: otherwise,
                        otherwise: Vec::new(),
                    }),
                    _ => out.push(IOp::If {
                        cond,
                        site,
                        then,
                        otherwise,
                    }),
                }
            }
            IOp::ForEach {
                source,
                bind,
                site,
                body,
            } => {
                let body = normalize(body);
                if !body.is_empty() {
                    out.push(IOp::ForEach {
                        source,
                        bind,
                        site,
                        body,
                    });
                }
            }
            IOp::Tx {
                isolation,
                wrapper,
                site,
                body,
            } => {
                let body = normalize(body);
                if !body.is_empty() {
                    out.push(IOp::Tx {
                        isolation,
                        wrapper,
                        site,
                        body,
                    });
                }
            }
            // A block nothing leaves is its body.
            IOp::Block { label, site, body } => {
                let body = normalize(body);
                if block_may_exit(&body, label) {
                    out.push(IOp::Block { label, site, body });
                } else {
                    out.extend(body);
                }
            }
            other => out.push(other),
        }
    }
    out
}

fn collect_rows(ops: &[IOp], out: &mut Vec<(usize, String, Name)>) {
    for op in ops {
        match op {
            IOp::Read { entity, row, .. }
            | IOp::Write { entity, row, .. }
            | IOp::LockRow { entity, row, .. } => {
                if let IRow::Unique {
                    field,
                    value: Some(name),
                } = row
                {
                    out.push((*entity, field.clone(), name.clone()));
                }
            }
            IOp::If {
                then, otherwise, ..
            } => {
                collect_rows(then, out);
                collect_rows(otherwise, out);
            }
            IOp::ForEach { body, .. } | IOp::Tx { body, .. } | IOp::Block { body, .. } => {
                collect_rows(body, out)
            }
            _ => {}
        }
    }
}

struct Render<'r> {
    binds: &'r [BindInfo],
    ents: &'r [EntityInfo],
    refs: HashSet<BindId>,
    /// Every row a statement of this process selects: (entity, field, value).
    rows: Vec<(usize, String, Name)>,
    names: HashMap<BindId, String>,
    used: HashSet<String>,
    /// The blocks around the operation being rendered, innermost last:
    /// the extractor's label and the IR's (numbered in the order the
    /// process opens them, so a label names one block).
    labels: Vec<(ExitId, u32, Site)>,
    blocks: u32,
}

impl Render<'_> {
    /// Names binds in the order the process defines them.
    fn name_defs(&mut self, ops: &[IOp]) {
        for op in ops {
            match op {
                IOp::Read { bind, .. }
                | IOp::ReadMany { bind, .. }
                | IOp::Aggregate { bind, .. } => {
                    self.name(*bind);
                }
                IOp::Write { bind, .. } if self.refs.contains(bind) => {
                    self.name(*bind);
                }
                IOp::Claim { bind, .. } => {
                    self.name(*bind);
                }
                IOp::If {
                    then, otherwise, ..
                } => {
                    self.name_defs(then);
                    self.name_defs(otherwise);
                }
                IOp::ForEach { bind, body, .. } => {
                    self.name(*bind);
                    self.name_defs(body);
                }
                IOp::Tx { body, .. } | IOp::Block { body, .. } => self.name_defs(body),
                IOp::Ask { bind, .. } => {
                    self.name(*bind);
                }
                _ => {}
            }
        }
    }

    fn name(&mut self, bind: BindId) -> String {
        if let Some(name) = self.names.get(&bind) {
            return name.clone();
        }
        let info = &self.binds[bind];
        let base = match (&info.base, info.source) {
            (Some(base), _) => base.clone(),
            (None, Some(source)) => format!("{}[]", self.name(source)),
            (None, None) => match info.kind {
                BindKind::Element => "each".into(),
                _ => "result".into(),
            },
        };
        let mut name = base.clone();
        let mut n = 2;
        while self.used.contains(&name) {
            name = format!("{base}#{n}");
            n += 1;
        }
        self.used.insert(name.clone());
        self.names.insert(bind, name.clone());
        name
    }

    fn render_name(&mut self, name: &Name) -> String {
        let mut out = match &name.root {
            Root::Param(p) => p.clone(),
            Root::Bind(b) => self.name(*b),
        };
        for key in &name.path {
            out.push('.');
            out.push_str(key);
        }
        out
    }

    fn val(&mut self, v: &IVal) -> Val {
        match v {
            IVal::Int(n) => Val::Int(*n),
            IVal::Dec(d) => Val::Dec { dec: d.clone() },
            IVal::Plus(ab) => Val::Plus {
                plus: Box::new([self.val(&ab[0]), self.val(&ab[1])]),
            },
            IVal::Minus(ab) => Val::Minus {
                minus: Box::new([self.val(&ab[0]), self.val(&ab[1])]),
            },
            IVal::Name(name) => Val::Name(self.render_name(name)),
            IVal::Label(label) => Val::Label {
                label: label.clone(),
            },
            IVal::Unknown => Val::unknown(),
            IVal::Now => Val::Now(ir::Now),
            IVal::Null => Val::Null,
        }
    }

    fn row(&mut self, row: &IRow) -> Row {
        match row {
            IRow::All => Row::All,
            IRow::Unique { field, value } => Row::Unique {
                field: field.clone(),
                value: match value {
                    Some(name) => self.render_name(name),
                    None => "?".into(),
                },
            },
        }
    }

    fn states(&self, entity: usize, states: &[String]) -> Vec<String> {
        let order = &self.ents[entity].states;
        let mut out: Vec<String> = states
            .iter()
            .cloned()
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();
        out.sort_by_key(|s| order.iter().position(|x| x == s));
        out
    }

    fn filter(&self, entity: usize, filter: &ir::Where) -> ir::Where {
        match filter {
            ir::Where::Any => ir::Where::Any,
            ir::Where::In(s) => ir::Where::In(self.states(entity, s)),
            ir::Where::NotIn(s) => ir::Where::NotIn(self.states(entity, s)),
            ir::Where::SameAs(b) => ir::Where::SameAs(b.clone()),
        }
    }

    fn ops(&mut self, ops: &[IOp]) -> Vec<Op> {
        ops.iter().filter_map(|op| self.op(op)).collect()
    }

    fn op(&mut self, op: &IOp) -> Option<Op> {
        let ent = |e: &usize| self.ents[*e].name.clone();
        Some(match op {
            IOp::Create {
                entity,
                status,
                set,
                tags,
                on_conflict,
                site,
            } => Op::Create {
                entity: ent(entity),
                status: status.clone(),
                set: set.iter().map(|(f, v)| (f.clone(), self.val(v))).collect(),
                tags: tags.iter().cloned().collect(),
                on_conflict: *on_conflict,
                at: site.at.clone(),
                via: site.via.clone(),
            },
            IOp::Read {
                entity,
                row,
                filter,
                matches,
                exact,
                bind,
                on_no_match,
                site,
            } => Op::Read {
                entity: ent(entity),
                row: self.row(row),
                filter: self.filter(*entity, filter),
                matches: matches
                    .iter()
                    .map(|(field, op, v)| ir::FieldCmp {
                        field: field.clone(),
                        op: *op,
                        value: self.val(v),
                    })
                    .collect(),
                exact: *exact,
                bind: self.name(*bind),
                on_no_match: *on_no_match,
                at: site.at.clone(),
                via: site.via.clone(),
            },
            IOp::ReadMany {
                entity,
                filter,
                matches,
                exact,
                bind,
                site,
            } => Op::ReadMany {
                entity: ent(entity),
                filter: self.filter(*entity, filter),
                matches: matches
                    .iter()
                    .map(|(field, op, v)| ir::FieldCmp {
                        field: field.clone(),
                        op: *op,
                        value: self.val(v),
                    })
                    .collect(),
                exact: *exact,
                bind: self.name(*bind),
                at: site.at.clone(),
                via: site.via.clone(),
            },
            IOp::Aggregate {
                entity,
                filter,
                matches,
                sum,
                bind,
                site,
            } => Op::Aggregate {
                entity: ent(entity),
                filter: self.filter(*entity, filter),
                matches: matches
                    .iter()
                    .map(|(field, op, v)| ir::FieldCmp {
                        field: field.clone(),
                        op: *op,
                        value: self.val(v),
                    })
                    .collect(),
                sum: sum.clone(),
                bind: self.name(*bind),
                at: site.at.clone(),
                via: site.via.clone(),
            },
            IOp::Write {
                entity,
                row,
                filter,
                matches,
                to,
                set,
                sets,
                same_as,
                related,
                on_no_match,
                bind,
                site,
            } => Op::Write {
                entity: ent(entity),
                row: self.row(row),
                filter: match same_as {
                    Some(b) => ir::Where::SameAs(self.name(*b)),
                    None => self.filter(*entity, filter),
                },
                matches: matches
                    .iter()
                    .map(|(field, op, v)| ir::FieldCmp {
                        field: field.clone(),
                        op: *op,
                        value: self.val(v),
                    })
                    .collect(),
                to: to.clone(),
                set: set
                    .iter()
                    .map(|(f, u)| {
                        let u = match u {
                            IUpdate::Set(v) => Update::Set(self.val(v)),
                            IUpdate::Add(v) => Update::Add(self.val(v)),
                            IUpdate::Sub(v) => Update::Sub(self.val(v)),
                        };
                        (f.clone(), u)
                    })
                    .collect(),
                // Filtered against the final `set_later` once every process
                // is read (`extract`).
                sets: sets.clone(),
                related: related
                    .iter()
                    .map(|r| ir::Related {
                        entity: ent(&r.entity),
                        fk: r.fk.clone(),
                        row: self.row(&r.row),
                        filter: self.filter(r.entity, &r.filter),
                        matches: r
                            .matches
                            .iter()
                            .map(|(field, op, v)| ir::FieldCmp {
                                field: field.clone(),
                                op: *op,
                                value: self.val(v),
                            })
                            .collect(),
                    })
                    .collect(),
                on_no_match: *on_no_match,
                bind: self.refs.contains(bind).then(|| self.name(*bind)),
                at: site.at.clone(),
                via: site.via.clone(),
            },
            IOp::LockRow {
                entity,
                row,
                throws,
                site,
            } => Op::Lock {
                lock: Lock::Row {
                    entity: ent(entity),
                    row: self.row(row),
                },
                throws: *throws,
                at: site.at.clone(),
                via: site.via.clone(),
            },
            IOp::LockKey { key, site } => Op::Lock {
                lock: Lock::Key { key: self.key(key) },
                throws: false,
                at: site.at.clone(),
                via: site.via.clone(),
            },
            IOp::Tx {
                isolation,
                wrapper,
                site,
                body,
            } => Op::Transaction {
                isolation: *isolation,
                wrapper: wrapper.clone(),
                at: site.at.clone(),
                via: site.via.clone(),
                body: self.ops(body),
            },
            IOp::If {
                cond,
                site,
                then,
                otherwise,
            } => {
                let Site { at, via } = site;
                Op::If {
                    cond: self.cond(cond),
                    at: at.clone(),
                    via: via.clone(),
                    then: self.ops(then),
                    otherwise: self.ops(otherwise),
                }
            }
            IOp::ForEach {
                source,
                bind,
                site,
                body,
            } => Op::ForEach {
                source: source.map(|s| self.name(s)),
                bind: self.name(*bind),
                at: site.at.clone(),
                via: site.via.clone(),
                body: self.ops(body),
            },
            IOp::Throw { site } => Op::Throw {
                at: site.at.clone(),
                via: site.via.clone(),
            },
            IOp::Havoc {
                entity,
                fields,
                site,
            } => Op::Havoc {
                entity: ent(entity),
                fields: fields.clone(),
                at: site.at.clone(),
                via: site.via.clone(),
            },
            IOp::Ask {
                provider,
                row,
                bind,
                site,
            } => Op::Ask {
                provider: provider.clone(),
                row: self.row(row),
                bind: self.name(*bind),
                at: site.at.clone(),
                via: site.via.clone(),
            },
            IOp::Claim {
                model,
                key,
                bind,
                site,
            } => Op::Claim {
                entity: model.clone(),
                key: key
                    .iter()
                    .map(|(f, v)| {
                        let value = match v {
                            Some(name) => self.render_name(name),
                            None => "?".into(),
                        };
                        (f.clone(), value)
                    })
                    .collect(),
                bind: self.name(*bind),
                at: site.at.clone(),
                via: site.via.clone(),
            },
            IOp::Call { target, args, site } => Op::Call {
                target: target.clone(),
                args: args.iter().map(|(f, v)| (f.clone(), self.val(v))).collect(),
                at: site.at.clone(),
                via: site.via.clone(),
            },
            IOp::Block { label, site, body } => {
                let n = self.blocks;
                self.blocks += 1;
                self.labels.push((*label, n, site.clone()));
                let body = self.ops(body);
                self.labels.pop();
                Op::Block {
                    label: n,
                    at: site.at.clone(),
                    via: site.via.clone(),
                    body,
                }
            }
            // Every exit left is one a block around takes (`prune`); it
            // reports where that block is.
            IOp::Exit(t) => {
                let (_, label, site) = self
                    .labels
                    .iter()
                    .rev()
                    .find(|(l, ..)| l == t)
                    .expect("an exit left only inside its block");
                Op::Leave {
                    label: *label,
                    at: site.at.clone(),
                    via: site.via.clone(),
                }
            }
        })
    }

    /// A key part tied to a value becomes "the row this process works on"
    /// when exactly one (entity, field) selects a row by that value.
    fn key(&mut self, key: &IKey) -> Key {
        let IKey::Known { func, parts } = key else {
            return Key::Unknown;
        };
        let mut out = Vec::new();
        for part in parts {
            match part {
                IKeyPart::Text(t) => out.push(KeyPart::Text(t.clone())),
                IKeyPart::Value(None) => return Key::Unknown,
                IKeyPart::Value(Some(name)) => {
                    let owners: BTreeSet<(usize, String)> = self
                        .rows
                        .iter()
                        .filter(|(_, _, n)| n == name)
                        .map(|(e, f, _)| (*e, f.clone()))
                        .collect();
                    let mut owners = owners.into_iter();
                    match (owners.next(), owners.next()) {
                        (Some((entity, field)), None) => {
                            let value = self.render_name(name);
                            out.push(KeyPart::Row {
                                row: self.ents[entity].name.clone(),
                                field,
                                value,
                            });
                        }
                        _ => return Key::Unknown,
                    }
                }
            }
        }
        Key::Known {
            func: func.clone(),
            parts: out,
        }
    }

    fn cond(&mut self, cond: &ICond) -> Cond {
        let simplified = simplify(nnf(cond.clone(), false));
        self.cond_ir(&simplified)
    }

    fn cond_ir(&mut self, cond: &ICond) -> Cond {
        match cond {
            ICond::Opaque => Cond::Opaque,
            ICond::Status {
                bind,
                negated,
                states,
            } => {
                let entity = self.binds[*bind].entity.unwrap_or(0);
                Cond::Status {
                    bind: self.name(*bind),
                    negated: *negated,
                    states: self.states(entity, states),
                }
            }
            ICond::Matched(bind) => Cond::Matched(self.name(*bind)),
            ICond::Some { list, states } => Cond::Some {
                list: self.name(*list),
                states: self.states(self.binds[*list].entity.unwrap_or(0), states),
            },
            ICond::Elapsed { stamp, ms } => Cond::Elapsed {
                stamp: self.render_name(stamp),
                ms: *ms,
            },
            ICond::Outcome {
                value,
                negated,
                outcomes,
            } => Cond::Outcome {
                value: self.render_name(value),
                negated: *negated,
                outcomes: outcomes.clone(),
            },
            ICond::Cmp { left, op, right } => Cond::Cmp {
                left: self.val(left),
                op: *op,
                right: self.val(right),
            },
            ICond::Not(inner) => Cond::Not(Box::new(self.cond_ir(inner))),
            ICond::And(items) => Cond::And(items.iter().map(|c| self.cond_ir(c)).collect()),
            ICond::Or(items) => Cond::Or(items.iter().map(|c| self.cond_ir(c)).collect()),
        }
    }
}

/// Pushes negations down to the atoms.
fn nnf(cond: ICond, negated: bool) -> ICond {
    match cond {
        ICond::Opaque => ICond::Opaque,
        ICond::Status {
            bind,
            negated: n,
            states,
        } => ICond::Status {
            bind,
            negated: n ^ negated,
            states,
        },
        ICond::Outcome {
            value,
            negated: n,
            outcomes,
        } => ICond::Outcome {
            value,
            negated: n ^ negated,
            outcomes,
        },
        some @ ICond::Some { .. } if negated => some.not(),
        some @ ICond::Some { .. } => some,
        ICond::Matched(bind) if negated => ICond::Matched(bind).not(),
        ICond::Matched(bind) => ICond::Matched(bind),
        // A field of a read that found no row makes a comparison and its
        // flip both false, so a negation stays a negation.
        cmp @ (ICond::Cmp { .. } | ICond::Elapsed { .. }) if negated => cmp.not(),
        cmp @ (ICond::Cmp { .. } | ICond::Elapsed { .. }) => cmp,
        ICond::Not(inner) => nnf(*inner, !negated),
        ICond::And(items) => {
            let items = items.into_iter().map(|c| nnf(c, negated)).collect();
            if negated {
                ICond::Or(items)
            } else {
                ICond::And(items)
            }
        }
        ICond::Or(items) => {
            let items = items.into_iter().map(|c| nnf(c, negated)).collect();
            if negated {
                ICond::And(items)
            } else {
                ICond::Or(items)
            }
        }
    }
}

/// Flattens nested `and`/`or`, merges status tests on the same bind and
/// keeps one `opaque`.
fn simplify(cond: ICond) -> ICond {
    let (items, is_and) = match cond {
        ICond::And(items) => (items, true),
        ICond::Or(items) => (items, false),
        other => return other,
    };
    let mut flat = Vec::new();
    for item in items {
        match (simplify(item), is_and) {
            (ICond::And(inner), true) | (ICond::Or(inner), false) => flat.extend(inner),
            (other, _) => flat.push(other),
        }
    }
    let mut out: Vec<ICond> = Vec::new();
    for item in flat {
        if let ICond::Status {
            bind,
            negated,
            states,
        } = &item
            && let Some(slot) = out
                .iter_mut()
                .find(|c| matches!(c, ICond::Status { bind: b, .. } if b == bind))
        {
            let ICond::Status {
                negated: n2,
                states: s2,
                ..
            } = slot
            else {
                unreachable!("matched a status test above");
            };
            let a = to_filter(*n2, s2);
            let b = to_filter(*negated, states);
            let merged = if is_and { a.and(b) } else { a.or(b) };
            *slot = from_filter(*bind, merged);
            continue;
        }
        if !out.contains(&item) {
            out.push(item);
        }
    }
    if out.len() == 1 {
        out.pop().expect("one item")
    } else if is_and {
        ICond::And(out)
    } else {
        ICond::Or(out)
    }
}

fn to_filter(negated: bool, states: &[String]) -> Filter {
    let set = states.iter().cloned().collect();
    if negated {
        Filter::NotIn(set)
    } else {
        Filter::In(set)
    }
}

fn from_filter(bind: BindId, filter: Filter) -> ICond {
    match filter {
        Filter::In(set) => ICond::Status {
            bind,
            negated: false,
            states: set.into_iter().collect(),
        },
        Filter::NotIn(set) => ICond::Status {
            bind,
            negated: true,
            states: set.into_iter().collect(),
        },
        Filter::Any => ICond::Status {
            bind,
            negated: true,
            states: Vec::new(),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ir::Loc;

    fn site() -> Site {
        Site {
            at: Loc {
                file: "src/a.ts".into(),
                line: 1,
                column: 1,
            },
            via: Vec::new(),
        }
    }

    fn opaque(then: Vec<IOp>) -> IOp {
        IOp::If {
            cond: ICond::Opaque,
            site: site(),
            then,
            otherwise: Vec::new(),
        }
    }

    fn throws(ops: &[IOp]) -> usize {
        ops.iter()
            .map(|op| match op {
                IOp::Throw { .. } => 1,
                IOp::If {
                    then, otherwise, ..
                } => throws(then) + throws(otherwise),
                IOp::Block { body, .. } => throws(body),
                _ => 0,
            })
            .sum()
    }

    /// A `throw` before an exit to a block that a status step follows
    /// stops a run that would reach that step: it stays, though the exit
    /// after it leaves to a block nothing follows.
    #[test]
    fn a_throw_before_an_exit_to_a_step_stays() {
        let ops = vec![IOp::Block {
            label: 0,
            site: site(),
            body: vec![
                IOp::Block {
                    label: 1,
                    site: site(),
                    body: vec![
                        opaque(vec![IOp::Throw { site: site() }]),
                        opaque(vec![IOp::Exit(1)]),
                        IOp::Exit(0),
                    ],
                },
                IOp::Havoc {
                    entity: 0,
                    fields: None,
                    site: site(),
                },
            ],
        }];
        let (pruned, _) = prune(ops, false, false, &HashSet::new(), &HashMap::new());
        assert_eq!(throws(&pruned), 1);
    }
}
