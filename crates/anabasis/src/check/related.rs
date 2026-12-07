//! Promises over related rows (#40): `rows<Entry>((e) => e.paymentId === p.id
//! && ...).count() <= 1` on a Payment. The model of such a promise holds one
//! row of the promise's entity, as every model of one row does, and stands
//! for its related rows by numbers on that row: per term, how many related
//! rows pass the term's filter, or the total of the term's field over them.
//!
//! Before the model is built, the IR is rewritten in those terms:
//!
//! - a create of a related row adds 1 (or its field's value) to each number
//!   whose filter it passes, on the row its foreign key names;
//! - a write of a related row that moves it into or out of a filter adds or
//!   takes 1 (a take only when some row is counted there); one whose effect
//!   on a number the IR cannot tell (a bulk write, a total whose old value is
//!   not known, a new foreign key) makes the number any value;
//! - a `count` or `aggregate` of the related rows with exactly one term's
//!   filter reads that number; any other is a number nobody knows;
//! - other statements on related rows change no number and leave.
//!
//! These writes take no lock on the promise's row (the database locks the
//! related row, not it) and, in a transaction, are pending until it commits:
//! the model keeps them per run and adds them to the row at the commit
//! (`StmtKind::Write::related`). `docs/model.md` says why each rule keeps the
//! contract.

use std::collections::{BTreeMap, BTreeSet};

use crate::ir::{
    CmpOp, Cond, CreateStatus, Entity, Expr, FieldCmp, Ir, Isolation, Loc, NumField, OnConflict,
    OnNoMatch, Op, RelatedRows, Row, Rule, Term, To, Update, UserPromise, Val, Where,
};

/// The IR, entity and promise a related-rows promise's model is built from.
pub struct Lowered {
    pub ir: Ir,
    pub entity: Entity,
    pub promise: UserPromise,
    /// The statements that stand for statements on related rows.
    pub related: BTreeSet<Loc>,
}

/// One number the model keeps for a term.
struct Number<'r> {
    /// The tracked field that holds it.
    field: String,
    term: &'r RelatedRows,
    child: &'r Entity,
}

/// The values a related row's status and enum fields may have: per field,
/// the values it may hold (every value of the field when it is absent).
type Valuation = BTreeMap<String, Vec<String>>;

/// Rewrites `ir` for `promise`, a promise on `entity` with related-rows terms.
pub(crate) fn lower(
    ir: super::model::IrRef<'_>,
    entity: &Entity,
    promise: &UserPromise,
) -> Lowered {
    let mut terms: Vec<&RelatedRows> = Vec::new();
    for r in promise.related() {
        if !terms.contains(&r) {
            terms.push(r);
        }
    }
    // A related model whose unique key is its foreign key alone holds at
    // most one row per promise row: the model counts them all, so that a
    // create can tell when the key is taken (#41).
    let keyed: Vec<RelatedRows> = terms
        .iter()
        .filter(|t| {
            ir.entities
                .iter()
                .any(|e| e.name == t.entity && e.keys.iter().any(|k| *k == [t.field.clone()]))
        })
        .map(|t| key_count(t))
        .collect();
    for k in &keyed {
        if !terms.contains(&k) {
            terms.push(k);
        }
    }
    let taken: BTreeSet<&str> = entity.fields.iter().map(|f| f.name.as_str()).collect();
    let numbers: Vec<Number<'_>> = terms
        .iter()
        .enumerate()
        .filter_map(|(i, t)| {
            let child = ir.entities.iter().find(|e| e.name == t.entity)?;
            let base = match &t.of {
                None => format!("count_{}_{}", t.entity, i + 1),
                Some(f) => format!("sum_{f}_{}_{}", t.entity, i + 1),
            };
            let mut field = base.clone();
            while taken.contains(field.as_str()) {
                field.push('_');
            }
            Some(Number {
                field,
                term: t,
                child,
            })
        })
        .collect();
    let mut lowered_entity = entity.clone();
    for n in &numbers {
        let scale = n.term.of.as_deref().and_then(|f| {
            n.child
                .fields
                .iter()
                .find(|cf| cf.name == f)
                .and_then(|cf| cf.scale)
        });
        lowered_entity.fields.push(NumField {
            name: n.field.clone(),
            enum_name: None,
            values: Vec::new(),
            at: promise.at.clone(),
            scale,
        });
    }
    let holds = match &promise.rule {
        Rule::Holds(e) => Rule::Holds(replace_terms(e, &numbers)),
        other => other.clone(),
    };
    let redundant_fks = compute_redundant_fks(&ir, entity, &numbers);
    let mut l = Lowerer {
        parent: entity,
        numbers: &numbers,
        redundant_fks: &redundant_fks,
        parent_binds: BTreeSet::new(),
        related: BTreeSet::new(),
        gone: BTreeSet::new(),
        renamed: BTreeMap::new(),
    };
    let processes = ir
        .processes
        .iter()
        .map(|p| {
            // Bind names are a process's own.
            l.parent_binds.clear();
            collect_parent_binds(&p.body, &entity.name, &mut l.parent_binds);
            l.gone.clear();
            l.renamed.clear();
            let mut p = p.clone();
            p.body = l.ops(&p.body, &[]);
            p
        })
        .collect();
    let children: BTreeSet<&str> = numbers.iter().map(|n| n.child.name.as_str()).collect();
    let mut entities = vec![lowered_entity.clone()];
    entities.extend(
        ir.entities
            .iter()
            .filter(|e| e.name != entity.name && !children.contains(e.name.as_str()))
            .cloned(),
    );
    let lowered_promise = UserPromise {
        rule: holds,
        ..promise.clone()
    };
    Lowered {
        ir: Ir {
            ir: ir.ir,
            entities,
            processes,
            transition_tables: ir.transition_tables.to_vec(),
            promises: vec![lowered_promise.clone()],
            providers: ir.providers.to_vec(),
            assumptions: Vec::new(),
            uncovered: Vec::new(),
        },
        entity: lowered_entity,
        promise: lowered_promise,
        related: l.related,
    }
}

/// All the rows of `term`'s model tied by its foreign key: what a unique key
/// on that foreign key alone allows one of.
fn key_count(term: &RelatedRows) -> RelatedRows {
    RelatedRows {
        entity: term.entity.clone(),
        field: term.field.clone(),
        references: term.references.clone(),
        filter: None,
        of: None,
    }
}

fn replace_terms(e: &Expr, numbers: &[Number<'_>]) -> Expr {
    let term = |t: &Term| match t {
        Term::Count { count: r } | Term::Sum { sum: r } => {
            let n = numbers
                .iter()
                .find(|n| n.term == r)
                .expect("a number per term");
            Term::Field {
                field: n.field.clone(),
                row: None,
                via: None,
            }
        }
        other => other.clone(),
    };
    match e {
        Expr::Cmp { left, op, right } => Expr::Cmp {
            left: term(left),
            op: *op,
            right: term(right),
        },
        Expr::Outcome { .. } => e.clone(),
        Expr::Not(x) => Expr::Not(Box::new(replace_terms(x, numbers))),
        Expr::Ever(x) => Expr::Ever(Box::new(replace_terms(x, numbers))),
        Expr::And(xs) => Expr::And(xs.iter().map(|x| replace_terms(x, numbers)).collect()),
        Expr::Or(xs) => Expr::Or(xs.iter().map(|x| replace_terms(x, numbers)).collect()),
    }
}

struct Lowerer<'l, 'r> {
    parent: &'l Entity,
    numbers: &'l [Number<'r>],
    /// `(child_entity, child_fk_field, parent_col)` triples where every row of
    /// `child_entity` provably satisfies `child.child_fk_field == parent.parent_col`
    /// whenever `child.link == parent.ref_field`.
    redundant_fks: &'l BTreeSet<(String, String, String)>,
    /// Bind names of `Op::Read` / `Op::Create` on `parent` in the current process.
    parent_binds: BTreeSet<String>,
    related: BTreeSet<Loc>,
    /// Binds of statements on related rows that left: a test of what they
    /// found is opaque.
    gone: BTreeSet<String>,
    /// Aggregates that read a number: the bind, and the field of the parent
    /// row it reads (`None`: a number nobody knows).
    renamed: BTreeMap<String, String>,
}

impl Lowerer<'_, '_> {
    fn numbers_of(&self, child: &str) -> Vec<&Number<'_>> {
        self.numbers
            .iter()
            .filter(|n| n.child.name == child)
            .collect()
    }

    /// The field of the parent row a related row's foreign key names
    /// (its id, usually).
    fn parent_row(&self, child: &str, value: Option<&Val>) -> Row {
        let link = self.numbers_of(child)[0].term.field.clone();
        let child_entity = self.numbers_of(child)[0].child;
        let field = child_entity
            .relations
            .iter()
            .find(|r| r.field == link)
            .map_or_else(|| "id".to_owned(), |r| r.references.clone());
        let value = match value {
            Some(Val::Name(n)) => n.clone(),
            _ => "?".to_owned(),
        };
        Row::Unique { field, value }
    }

    /// `tx`: the isolation of each transaction around, outermost first.
    fn ops(&mut self, ops: &[Op], tx: &[Isolation]) -> Vec<Op> {
        let mut out = Vec::new();
        for op in ops {
            self.op(op, tx, &mut out);
        }
        out
    }

    fn op(&mut self, op: &Op, tx: &[Isolation], out: &mut Vec<Op>) {
        let mine = |e: &str| !self.numbers_of(e).is_empty();
        match op {
            Op::Create {
                entity,
                status,
                set,
                on_conflict,
                at,
                via,
                ..
            } if mine(entity) => self.create(entity, status, set, *on_conflict, at, via, tx, out),
            Op::Create {
                entity,
                status,
                set,
                tags,
                on_conflict,
                bind,
                at,
                via,
            } if *entity == self.parent.name => {
                // A new row has no related rows yet: a foreign key names a
                // row that exists.
                let mut set = set.clone();
                for n in self.numbers {
                    set.insert(n.field.clone(), Val::Int(0));
                }
                out.push(Op::Create {
                    entity: entity.clone(),
                    status: status.clone(),
                    set: rename_vals(set, &self.renamed),
                    tags: tags.clone(),
                    on_conflict: *on_conflict,
                    bind: bind.clone(),
                    at: at.clone(),
                    via: via.clone(),
                });
            }
            Op::Write {
                entity,
                row,
                filter,
                matches,
                to,
                set,
                bind,
                at,
                via,
                ..
            } if mine(entity) => self.write(
                entity, row, filter, matches, to, set, bind, at, via, tx, out,
            ),
            // Reads of related rows stay, as reads of an entity the model
            // does not hold: the model knows their binds (and the loop each is
            // made in), and a value rooted at one is any value.
            Op::Aggregate {
                entity,
                filter,
                matches,
                sum,
                bind,
                at,
                via,
            } if mine(entity) => {
                self.aggregate(entity, filter, matches, sum, bind, at, via, tx, out)
            }
            Op::Lock {
                lock: crate::ir::Lock::Row { entity, .. },
                ..
            } if mine(entity) => {
                // A lock on a related row: the model holds no such row. Left
                // out, which only adds interleavings.
            }
            Op::Havoc {
                entity, at, via, ..
            } if mine(entity) => {
                // Code the extractor cannot follow may make any number of
                // related rows: any value of the numbers, which only a havoc
                // of the parent row covers.
                out.push(Op::Havoc {
                    entity: self.parent.name.clone(),
                    fields: None,
                    at: at.clone(),
                    via: via.clone(),
                });
            }
            Op::Transaction {
                isolation,
                wrapper,
                at,
                via,
                body,
            } => {
                let mut inner = tx.to_vec();
                inner.push(*isolation);
                out.push(Op::Transaction {
                    isolation: *isolation,
                    wrapper: wrapper.clone(),
                    at: at.clone(),
                    via: via.clone(),
                    body: self.ops(body, &inner),
                });
            }
            Op::If {
                cond,
                at,
                via,
                then,
                otherwise,
            } => {
                let cond = self.cond(cond);
                let then = self.ops(then, tx);
                let otherwise = self.ops(otherwise, tx);
                out.push(Op::If {
                    cond,
                    at: at.clone(),
                    via: via.clone(),
                    then,
                    otherwise,
                });
            }
            Op::Block {
                label,
                at,
                via,
                body,
            } => out.push(Op::Block {
                label: *label,
                at: at.clone(),
                via: via.clone(),
                body: self.ops(body, tx),
            }),
            Op::ForEach {
                source,
                bind,
                at,
                via,
                body,
            } => {
                // A loop over related rows walks rows the model does not hold.
                let source = source.clone().filter(|s| !self.gone.contains(s));
                let body = self.ops(body, tx);
                out.push(Op::ForEach {
                    source,
                    bind: bind.clone(),
                    at: at.clone(),
                    via: via.clone(),
                    body,
                });
            }
            Op::Write {
                entity,
                row,
                filter,
                matches,
                to,
                set,
                sets,
                related,
                on_no_match,
                bind,
                at,
                via,
            } => out.push(Op::Write {
                entity: entity.clone(),
                row: row.clone(),
                filter: filter.clone(),
                matches: self.field_cmps(matches),
                to: to.clone(),
                set: set
                    .iter()
                    .map(|(f, u)| (f.clone(), self.update(u)))
                    .collect(),
                sets: sets.clone(),
                related: related.clone(),
                on_no_match: *on_no_match,
                bind: bind.clone(),
                at: at.clone(),
                via: via.clone(),
            }),
            Op::Read {
                entity,
                row,
                filter,
                matches,
                exact,
                bind,
                on_no_match,
                at,
                via,
            } => out.push(Op::Read {
                entity: entity.clone(),
                row: row.clone(),
                filter: filter.clone(),
                matches: self.field_cmps(matches),
                exact: *exact,
                bind: bind.clone(),
                on_no_match: *on_no_match,
                at: at.clone(),
                via: via.clone(),
            }),
            other => out.push(other.clone()),
        }
    }

    fn val(&self, v: &Val) -> Val {
        rename_val(v, &self.renamed)
    }

    fn update(&self, u: &Update) -> Update {
        match u {
            Update::Set(v) => Update::Set(self.val(v)),
            Update::Add(v) => Update::Add(self.val(v)),
            Update::Sub(v) => Update::Sub(self.val(v)),
        }
    }

    fn field_cmps(&self, cmps: &[FieldCmp]) -> Vec<FieldCmp> {
        cmps.iter()
            .map(|c| FieldCmp {
                field: c.field.clone(),
                op: c.op,
                value: self.val(&c.value),
            })
            .collect()
    }

    fn cond(&self, c: &Cond) -> Cond {
        match c {
            Cond::Status { bind, .. } | Cond::Matched(bind) if self.gone.contains(bind) => {
                Cond::Opaque
            }
            Cond::Cmp { left, op, right } => {
                let (left, right) = (self.val(left), self.val(right));
                if left.is_unknown() || right.is_unknown() {
                    Cond::Opaque
                } else {
                    Cond::Cmp {
                        left,
                        op: *op,
                        right,
                    }
                }
            }
            Cond::Not(x) => Cond::Not(Box::new(self.cond(x))),
            Cond::And(xs) => Cond::And(xs.iter().map(|x| self.cond(x)).collect()),
            Cond::Or(xs) => Cond::Or(xs.iter().map(|x| self.cond(x)).collect()),
            other => other.clone(),
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn create(
        &mut self,
        child: &str,
        status: &CreateStatus,
        set: &BTreeMap<String, Val>,
        on_conflict: OnConflict,
        at: &Loc,
        via: &[Loc],
        _tx: &[Isolation],
        out: &mut Vec<Op>,
    ) {
        let numbers = self.numbers_of(child);
        let entity = numbers[0].child;
        let link = &numbers[0].term.field;
        let mut row_vals: Valuation = BTreeMap::new();
        if let Some(sf) = &entity.status {
            let states = match status {
                CreateStatus::State(s) => vec![s.clone()],
                CreateStatus::Default => match &entity.default {
                    Some(d) => vec![d.clone()],
                    None => state_names(entity),
                },
                CreateStatus::Unknown => state_names(entity),
            };
            row_vals.insert(sf.field.clone(), states);
        }
        for f in &entity.fields {
            if f.values.is_empty() {
                continue;
            }
            let values = match set.get(&f.name) {
                Some(Val::Label { label }) => vec![label.clone()],
                _ => f.values.clone(),
            };
            row_vals.insert(f.name.clone(), values);
        }
        let mut sure = BTreeMap::new();
        let mut maybe = Vec::new();
        for n in &numbers {
            let amount = match &n.term.of {
                None => Val::Int(1),
                Some(f) => set.get(f).map_or_else(Val::unknown, |v| self.val(v)),
            };
            match passes(n.term, entity, &row_vals) {
                Some(true) => {
                    sure.insert(n.field.clone(), Update::Add(amount));
                }
                Some(false) => {}
                None => maybe.push((n.field.clone(), Update::Add(amount))),
            }
        }
        let row = self.parent_row(child, set.get(link).map(|v| self.val(v)).as_ref());
        let known_row = matches!(&row, Row::Unique { .. });
        let key = key_count(numbers[0].term);
        let keyed_on_link = entity.keys.iter().any(|k| *k == [link.clone()]);
        let mut ops = Vec::new();
        self.push_writes(row, sure, maybe, Vec::new(), None, at, via, &mut ops);
        // A unique key of the new row (#41). On its foreign key alone, the
        // promise row's count of them says whether it is taken: the create
        // fails or skips when it is not 0, and adds nothing then. It sees
        // the committed count only: another run's uncommitted row (Postgres
        // waits, then fails or skips) and its own pending one (Postgres
        // fails a second create in the transaction) would only remove
        // behaviours, so leaving them out keeps the contract.
        let count = self
            .numbers
            .iter()
            .find(|n| keyed_on_link && *n.term == key)
            .map(|n| n.field.clone());
        if let Some(count) = count {
            let bind = format!("unique_{}_{}", at.line, at.column);
            let mut ops = ops.into_iter();
            let mut first = ops.next().expect("a create adds 1 to the count of its key");
            let Op::Write {
                matches,
                on_no_match,
                bind: b,
                ..
            } = &mut first
            else {
                unreachable!("the first statement of a create is its write")
            };
            matches.push(FieldCmp {
                field: count,
                op: CmpOp::Eq,
                value: Val::Int(0),
            });
            *on_no_match = match on_conflict {
                OnConflict::Throw => OnNoMatch::Throw,
                OnConflict::Skip => OnNoMatch::Noop,
            };
            *b = Some(bind.clone());
            out.push(first);
            let rest: Vec<Op> = ops.collect();
            if !rest.is_empty() {
                out.push(Op::If {
                    cond: Cond::Matched(bind),
                    at: at.clone(),
                    via: via.to_vec(),
                    then: rest,
                    otherwise: Vec::new(),
                });
            }
        } else {
            // No key the count stands for. A throwing create on a known parent
            // row cannot succeed without inserting the child row: if the row
            // does not exist, it throws (rolling back the transaction) rather
            // than silently committing with no row inserted. A skipping create
            // keeps `OnNoMatch::Noop` so a skipped conflict continues.
            if on_conflict == OnConflict::Throw
                && known_row
                && let Some(Op::Write { on_no_match, .. }) = ops.first_mut()
            {
                *on_no_match = OnNoMatch::Throw;
            }
            out.extend(ops);
        }
    }

    /// A write of the parent row standing for a statement on related rows,
    /// and one more per number it may or may not change.
    #[allow(clippy::too_many_arguments)]
    fn push_writes(
        &mut self,
        row: Row,
        sure: BTreeMap<String, Update>,
        maybe: Vec<(String, Update)>,
        matches: Vec<FieldCmp>,
        bind: Option<String>,
        at: &Loc,
        via: &[Loc],
        out: &mut Vec<Op>,
    ) {
        let write =
            |set: BTreeMap<String, Update>, matches: Vec<FieldCmp>, bind: Option<String>| {
                Op::Write {
                    entity: self.parent.name.clone(),
                    row: row.clone(),
                    filter: Where::Any,
                    matches,
                    to: None,
                    set,
                    sets: Vec::new(),
                    related: Vec::new(),
                    on_no_match: OnNoMatch::Noop,
                    bind,
                    at: at.clone(),
                    via: via.to_vec(),
                }
            };
        let mut ops = Vec::new();
        if !sure.is_empty() || bind.is_some() && maybe.is_empty() {
            ops.push(write(sure, matches, bind.clone()));
        }
        for (field, u) in maybe {
            // May or may not count: a choice the code does not make.
            let m = match &u {
                Update::Sub(_) => vec![FieldCmp {
                    field: field.clone(),
                    op: CmpOp::Gt,
                    value: Val::Int(0),
                }],
                _ => Vec::new(),
            };
            ops.push(Op::If {
                cond: Cond::Opaque,
                at: at.clone(),
                via: via.to_vec(),
                then: vec![write([(field, u)].into(), m, None)],
                otherwise: Vec::new(),
            });
        }
        if !ops.is_empty() {
            self.related.insert(at.clone());
        }
        out.extend(ops);
    }

    #[allow(clippy::too_many_arguments)]
    fn write(
        &mut self,
        child: &str,
        row: &Row,
        filter: &Where,
        matches: &[FieldCmp],
        to: &Option<To>,
        set: &BTreeMap<String, Update>,
        bind: &Option<String>,
        at: &Loc,
        via: &[Loc],
        tx: &[Isolation],
        out: &mut Vec<Op>,
    ) {
        let numbers = self.numbers_of(child);
        let entity = numbers[0].child;
        let link = numbers[0].term.field.clone();
        // The parent row: what the filter says the foreign key is, else any.
        // It may find no related row (a status that moved, an id of another
        // parent): the model's write may miss, which changes no number and
        // leaves what it matched opaque.
        // A write that sets the foreign key moves the row to another parent:
        // any row, not the one the filter names.
        let named = matches
            .iter()
            .find(|m| m.field == link && m.op == CmpOp::Eq && !set.contains_key(&link))
            .map(|m| self.val(&m.value));
        let parent_row = self.parent_row(child, named.as_ref());
        let bulk = *row == Row::All;
        // The valuations the row may have before, and after, per field.
        let mut before: Valuation = BTreeMap::new();
        if let Some(sf) = &entity.status {
            before.insert(
                sf.field.clone(),
                filter_states(filter, &state_names(entity)),
            );
        }
        for f in &entity.fields {
            if f.values.is_empty() {
                continue;
            }
            let mut values = f.values.clone();
            for m in matches.iter().filter(|m| m.field == f.name) {
                if let Val::Label { label } = &m.value {
                    match m.op {
                        CmpOp::Eq => values.retain(|v| v == label),
                        CmpOp::Ne => values.retain(|v| v != label),
                        _ => {}
                    }
                }
            }
            before.insert(f.name.clone(), values);
        }
        let mut sure = BTreeMap::new();
        let mut maybe = Vec::new();
        let mut guards = Vec::new();
        let mut unknown = Vec::new();
        for n in &numbers {
            if set.contains_key(&link) || bulk {
                // New parents, or several rows at once: any value.
                unknown.push(n.field.clone());
                continue;
            }
            let deltas = moves(n.term, entity, &before, to, set);
            match &n.term.of {
                None => match deltas.as_slice() {
                    [0] => {}
                    [1] => {
                        sure.insert(n.field.clone(), Update::Add(Val::Int(1)));
                    }
                    [-1] => {
                        sure.insert(n.field.clone(), Update::Sub(Val::Int(1)));
                        guards.push(FieldCmp {
                            field: n.field.clone(),
                            op: CmpOp::Gt,
                            value: Val::Int(0),
                        });
                    }
                    ds if ds.iter().all(|d| *d >= 0) => {
                        maybe.push((n.field.clone(), Update::Add(Val::Int(1))));
                    }
                    ds if ds.iter().all(|d| *d <= 0) => {
                        maybe.push((n.field.clone(), Update::Sub(Val::Int(1))));
                    }
                    _ => unknown.push(n.field.clone()),
                },
                Some(f) => {
                    let total = set.get(f);
                    match (deltas.as_slice(), total) {
                        ([0], None) => {}
                        // A row that stays counted and whose field moves by
                        // a known amount.
                        ([0], Some(Update::Add(v))) if passes_all(n.term, entity, &before) => {
                            sure.insert(n.field.clone(), Update::Add(self.val(v)));
                        }
                        ([0], Some(Update::Sub(v))) if passes_all(n.term, entity, &before) => {
                            sure.insert(n.field.clone(), Update::Sub(self.val(v)));
                        }
                        // Not counted before or after: its field does not count.
                        ([0], Some(_)) if passes_none(n.term, entity, &before) => {}
                        // Any other change takes or adds a value the IR does not
                        // know.
                        _ => unknown.push(n.field.clone()),
                    }
                }
            }
        }
        let in_tx = !tx.is_empty();
        if in_tx && (!sure.is_empty() || !maybe.is_empty() || !unknown.is_empty()) {
            // A pending change that moves a related row out of a number
            // would need the row's lock to stay correct; and a value
            // nobody knows cannot be pending. Code the extractor cannot
            // follow, for the parent row.
            out.push(Op::Havoc {
                entity: self.parent.name.clone(),
                fields: None,
                at: at.clone(),
                via: via.to_vec(),
            });
            self.gone.extend(bind.iter().cloned());
            return;
        }
        for field in unknown {
            sure.insert(field, Update::Set(Val::unknown()));
        }
        if sure.is_empty() && maybe.is_empty() {
            // Changes no number: leaves, and so does what it matched.
            self.gone.extend(bind.iter().cloned());
            return;
        }
        if !maybe.is_empty() && sure.is_empty() {
            self.gone.extend(bind.iter().cloned());
        }
        let bind = if sure.is_empty() { None } else { bind.clone() };
        self.push_writes(parent_row, sure, maybe, guards, bind, at, via, out);
    }

    #[allow(clippy::too_many_arguments)]
    fn aggregate(
        &mut self,
        child: &str,
        filter: &Where,
        matches: &[FieldCmp],
        sum: &Option<String>,
        bind: &str,
        at: &Loc,
        via: &[Loc],
        tx: &[Isolation],
        out: &mut Vec<Op>,
    ) {
        let numbers = self.numbers_of(child);
        let entity = numbers[0].child;
        let link = &numbers[0].term.field;
        // An older snapshot than the statement (`repeatable_read`,
        // `snapshot`, unknown) may count rows the model has moved on from.
        let fresh = tx.first().is_none_or(|i| {
            matches!(
                i,
                Isolation::ReadCommitted | Isolation::ReadUncommitted | Isolation::Serializable
            )
        });
        let parent = matches
            .iter()
            .find(|m| m.field == *link && m.op == CmpOp::Eq)
            .map(|m| self.val(&m.value));
        let ref_field = entity
            .relations
            .iter()
            .find(|r| r.field == *link)
            .map_or("id", |r| r.references.as_str());
        let parent_root = match &parent {
            Some(Val::Name(p)) => p
                .strip_suffix(&format!(".{ref_field}"))
                .filter(|root| self.parent_binds.contains(*root)),
            _ => None,
        };
        // The rest of the filter: status, enum fields, and provably-redundant
        // parent-column equalities (`child.accountId == parent_bind.accountId`).
        let mut enums: Vec<&FieldCmp> = Vec::new();
        let mut plain = true;
        for m in matches {
            if m.field == *link && m.op == CmpOp::Eq {
                continue;
            }
            if m.op == CmpOp::Eq
                && let Some(root) = parent_root
                && let Val::Name(v) = self.val(&m.value)
                && let Some(parent_col) = v.strip_prefix(&format!("{root}."))
                && !parent_col.contains('.')
                && self.redundant_fks.contains(&(
                    child.to_owned(),
                    m.field.clone(),
                    parent_col.to_owned(),
                ))
            {
                continue;
            }
            match (&m.value, entity.fields.iter().find(|f| f.name == m.field)) {
                (Val::Label { .. }, Some(f)) if !f.values.is_empty() => enums.push(m),
                _ => plain = false,
            }
        }
        let found = numbers
            .iter()
            .find(|n| n.term.of == *sum && same_rows(n.term, entity, filter, &enums));
        let found = found.map(|n| n.field.clone());
        let mut parent = parent;
        if !matches!(parent, Some(Val::Name(_))) {
            parent = None;
        }
        match (found, parent, fresh && plain) {
            (Some(number), Some(Val::Name(value)), true) => {
                let field = entity
                    .relations
                    .iter()
                    .find(|r| r.field == *link)
                    .map_or_else(|| "id".to_owned(), |r| r.references.clone());
                out.push(Op::Read {
                    entity: self.parent.name.clone(),
                    row: Row::Unique { field, value },
                    filter: Where::Any,
                    matches: Vec::new(),
                    exact: false,
                    bind: bind.to_owned(),
                    on_no_match: OnNoMatch::Noop,
                    at: at.clone(),
                    via: via.to_vec(),
                });
                let read = format!("{bind}.{number}");
                self.related.insert(at.clone());
                self.renamed.insert(bind.to_owned(), read);
            }
            // Stays as it is, a count of an entity the model does not hold:
            // its number is any value.
            _ => out.push(Op::Aggregate {
                entity: child.to_owned(),
                filter: filter.clone(),
                matches: matches.to_vec(),
                sum: sum.clone(),
                bind: bind.to_owned(),
                at: at.clone(),
                via: via.to_vec(),
            }),
        }
    }
}

/// Collects bind names of `Op::Read` and `Op::Create` targeting `parent_name`
/// within a process body.
fn collect_parent_binds(ops: &[Op], parent_name: &str, out: &mut BTreeSet<String>) {
    for op in ops {
        match op {
            Op::Read { entity, bind, .. } if entity == parent_name => {
                out.insert(bind.clone());
            }
            Op::Create {
                entity,
                bind: Some(bind),
                ..
            } if entity == parent_name => {
                out.insert(bind.clone());
            }
            Op::If {
                then, otherwise, ..
            } => {
                collect_parent_binds(then, parent_name, out);
                collect_parent_binds(otherwise, parent_name, out);
            }
            Op::Transaction { body, .. } | Op::ForEach { body, .. } | Op::Block { body, .. } => {
                collect_parent_binds(body, parent_name, out);
            }
            _ => {}
        }
    }
}

/// Precomputes `(child_entity, child_fk_field, parent_col)` triples where every
/// created row of `child_entity` provably satisfies
/// `child.child_fk_field == parent.parent_col` whenever
/// `child.link == parent.ref_field`, and neither side is ever mutated or
/// havocked. Under these conditions an aggregate filter matching both
/// `child.link == b.ref_field` and `child.child_fk_field == b.parent_col` (where
/// `b` is a read/create bind of `parent`) selects the exact same rows as
/// `child.link == b.ref_field` alone.
fn compute_redundant_fks(
    ir: &super::model::IrRef<'_>,
    parent: &Entity,
    numbers: &[Number<'_>],
) -> BTreeSet<(String, String, String)> {
    let mut out = BTreeSet::new();
    let mut parent_has_create = false;
    let mut parent_havoc_all = false;
    let mut parent_havoc_fields: BTreeSet<String> = BTreeSet::new();
    let mut parent_written_fields: BTreeSet<String> = BTreeSet::new();

    let mut child_havoc_all: BTreeSet<String> = BTreeSet::new();
    let mut child_havoc_fields: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    let mut child_written_fields: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    type ChildCreates = BTreeMap<String, Vec<(usize, BTreeMap<String, Val>)>>;
    let mut child_creates: ChildCreates = BTreeMap::new();
    let mut proc_parent_binds: Vec<BTreeSet<String>> = Vec::with_capacity(ir.processes.len());

    #[allow(clippy::too_many_arguments)]
    fn walk(
        ops: &[Op],
        proc_idx: usize,
        parent_name: &str,
        parent_has_create: &mut bool,
        parent_havoc_all: &mut bool,
        parent_havoc_fields: &mut BTreeSet<String>,
        parent_written_fields: &mut BTreeSet<String>,
        child_havoc_all: &mut BTreeSet<String>,
        child_havoc_fields: &mut BTreeMap<String, BTreeSet<String>>,
        child_written_fields: &mut BTreeMap<String, BTreeSet<String>>,
        child_creates: &mut ChildCreates,
    ) {
        for op in ops {
            match op {
                Op::Create { entity, set, .. } => {
                    if entity == parent_name {
                        *parent_has_create = true;
                    } else {
                        child_creates
                            .entry(entity.clone())
                            .or_default()
                            .push((proc_idx, set.clone()));
                    }
                }
                Op::Write {
                    entity, set, sets, ..
                } => {
                    if entity == parent_name {
                        parent_written_fields.extend(set.keys().cloned());
                        parent_written_fields.extend(sets.iter().cloned());
                    } else {
                        let written = child_written_fields.entry(entity.clone()).or_default();
                        written.extend(set.keys().cloned());
                        written.extend(sets.iter().cloned());
                    }
                }
                Op::Havoc { entity, fields, .. } => {
                    if entity == parent_name {
                        match fields {
                            None => *parent_havoc_all = true,
                            Some(fs) => parent_havoc_fields.extend(fs.iter().cloned()),
                        }
                    } else {
                        match fields {
                            None => {
                                child_havoc_all.insert(entity.clone());
                            }
                            Some(fs) => {
                                child_havoc_fields
                                    .entry(entity.clone())
                                    .or_default()
                                    .extend(fs.iter().cloned());
                            }
                        }
                    }
                }
                Op::If {
                    then, otherwise, ..
                } => {
                    walk(
                        then,
                        proc_idx,
                        parent_name,
                        parent_has_create,
                        parent_havoc_all,
                        parent_havoc_fields,
                        parent_written_fields,
                        child_havoc_all,
                        child_havoc_fields,
                        child_written_fields,
                        child_creates,
                    );
                    walk(
                        otherwise,
                        proc_idx,
                        parent_name,
                        parent_has_create,
                        parent_havoc_all,
                        parent_havoc_fields,
                        parent_written_fields,
                        child_havoc_all,
                        child_havoc_fields,
                        child_written_fields,
                        child_creates,
                    );
                }
                Op::Transaction { body, .. }
                | Op::ForEach { body, .. }
                | Op::Block { body, .. } => walk(
                    body,
                    proc_idx,
                    parent_name,
                    parent_has_create,
                    parent_havoc_all,
                    parent_havoc_fields,
                    parent_written_fields,
                    child_havoc_all,
                    child_havoc_fields,
                    child_written_fields,
                    child_creates,
                ),
                _ => {}
            }
        }
    }

    for (proc_idx, proc) in ir.processes.iter().enumerate() {
        let mut pbinds = BTreeSet::new();
        collect_parent_binds(&proc.body, &parent.name, &mut pbinds);
        proc_parent_binds.push(pbinds);
        walk(
            &proc.body,
            proc_idx,
            &parent.name,
            &mut parent_has_create,
            &mut parent_havoc_all,
            &mut parent_havoc_fields,
            &mut parent_written_fields,
            &mut child_havoc_all,
            &mut child_havoc_fields,
            &mut child_written_fields,
            &mut child_creates,
        );
    }
    if !parent_has_create || parent_havoc_all {
        return out;
    }

    let parent_tracks = |col: &str| {
        parent.relations.iter().any(|r| r.field == col)
            || parent.fields.iter().any(|f| f.name == col)
    };

    let mut seen_children: BTreeSet<(&str, &str)> = BTreeSet::new();
    for n in numbers {
        let child = n.child;
        let link = n.term.field.as_str();
        if !seen_children.insert((child.name.as_str(), link)) {
            continue;
        }
        if child_havoc_all.contains(&child.name) {
            continue;
        }
        let c_havoc = child_havoc_fields.get(&child.name);
        let c_written = child_written_fields.get(&child.name);
        if c_havoc.is_some_and(|fs| fs.contains(link))
            || c_written.is_some_and(|fs| fs.contains(link))
        {
            continue;
        }
        let Some(creates) = child_creates.get(&child.name) else {
            continue;
        };
        if creates.is_empty() {
            continue;
        }
        let ref_field = child
            .relations
            .iter()
            .find(|r| r.field == link)
            .map_or("id", |r| r.references.as_str());
        if parent_havoc_fields.contains(ref_field) || parent_written_fields.contains(ref_field) {
            continue;
        }
        let link_suffix = format!(".{ref_field}");

        // Candidate child fields: every relation/field set on the first Create
        // from the same parent read/create bind root as `link`.
        let (first_proc, first_set) = &creates[0];
        let first_root = match first_set.get(link) {
            Some(Val::Name(v)) => v
                .strip_suffix(&link_suffix)
                .filter(|root| proc_parent_binds[*first_proc].contains(*root)),
            _ => None,
        };
        let Some(first_root) = first_root else {
            continue;
        };
        if first_root.is_empty() {
            continue;
        }
        let first_prefix = format!("{first_root}.");
        let child_tracks = |col: &str| {
            child.relations.iter().any(|r| r.field == col)
                || child.fields.iter().any(|f| f.name == col)
        };
        let candidates: Vec<(String, String)> = first_set
            .iter()
            .filter(|(k, _)| k.as_str() != link)
            .filter_map(|(k, v)| match v {
                Val::Name(s) => s
                    .strip_prefix(&first_prefix)
                    .filter(|col| !col.contains('.'))
                    .map(|col| (k.clone(), col.to_owned())),
                _ => None,
            })
            .collect();

        for (child_fk, parent_col) in candidates {
            if !parent_tracks(&parent_col)
                || !child_tracks(&child_fk)
                || parent_havoc_fields.contains(&parent_col)
                || parent_written_fields.contains(&parent_col)
                || c_havoc.is_some_and(|fs| fs.contains(&child_fk))
                || c_written.is_some_and(|fs| fs.contains(&child_fk))
            {
                continue;
            }
            let all_match = creates.iter().all(|(pidx, set)| {
                let Some(Val::Name(link_val)) = set.get(link) else {
                    return false;
                };
                let Some(root) = link_val.strip_suffix(&link_suffix) else {
                    return false;
                };
                if root.is_empty() || !proc_parent_binds[*pidx].contains(root) {
                    return false;
                }
                matches!(
                    set.get(&child_fk),
                    Some(Val::Name(fk_val)) if *fk_val == format!("{root}.{parent_col}")
                )
            });
            if all_match {
                out.insert((child.name.clone(), child_fk, parent_col));
            }
        }
    }
    out
}

fn state_names(e: &Entity) -> Vec<String> {
    e.states.iter().map(|s| s.name.clone()).collect()
}

fn filter_states(filter: &Where, all: &[String]) -> Vec<String> {
    match filter {
        Where::Any | Where::SameAs(_) => all.to_vec(),
        Where::In(s) => all.iter().filter(|x| s.contains(x)).cloned().collect(),
        Where::NotIn(s) => all.iter().filter(|x| !s.contains(x)).cloned().collect(),
    }
}

fn rename_val(v: &Val, renamed: &BTreeMap<String, String>) -> Val {
    match v {
        Val::Name(n) => match renamed.get(n) {
            Some(to) => Val::Name(to.clone()),
            None => v.clone(),
        },
        Val::Plus { plus } => {
            let [a, b] = &**plus;
            let (a, b) = (rename_val(a, renamed), rename_val(b, renamed));
            if a.is_unknown() || b.is_unknown() {
                Val::unknown()
            } else {
                Val::Plus {
                    plus: Box::new([a, b]),
                }
            }
        }
        Val::Minus { minus } => {
            let [a, b] = &**minus;
            let (a, b) = (rename_val(a, renamed), rename_val(b, renamed));
            if a.is_unknown() || b.is_unknown() {
                Val::unknown()
            } else {
                Val::Minus {
                    minus: Box::new([a, b]),
                }
            }
        }
        other => other.clone(),
    }
}

fn rename_vals(
    set: BTreeMap<String, Val>,
    renamed: &BTreeMap<String, String>,
) -> BTreeMap<String, Val> {
    set.into_iter()
        .map(|(f, v)| (f, rename_val(&v, renamed)))
        .collect()
}

/// Every combination of the values in `vals`, one value per field.
fn combos(vals: &Valuation) -> Vec<BTreeMap<String, String>> {
    let mut out = vec![BTreeMap::new()];
    for (field, values) in vals {
        let mut next = Vec::new();
        for c in &out {
            for v in values {
                let mut c = c.clone();
                c.insert(field.clone(), v.clone());
                next.push(c);
            }
        }
        out = next;
    }
    out
}

/// Whether a row with these values passes the term's filter.
fn holds(e: &Expr, row: &BTreeMap<String, String>) -> bool {
    match e {
        Expr::Cmp { left, op, right } => {
            let value = |t: &Term| match t {
                Term::Field { field, .. } => row.get(field).cloned(),
                Term::State(s) => Some(s.clone()),
                _ => None,
            };
            match (value(left), value(right)) {
                (Some(a), Some(b)) => match op {
                    CmpOp::Eq => a == b,
                    CmpOp::Ne => a != b,
                    _ => false,
                },
                _ => false,
            }
        }
        // A filter tests the related row as it is: the parser takes no
        // `ever` there.
        Expr::Outcome { .. } | Expr::Ever(_) => false,
        Expr::Not(x) => !holds(x, row),
        Expr::And(xs) => xs.iter().all(|x| holds(x, row)),
        Expr::Or(xs) => xs.iter().any(|x| holds(x, row)),
    }
}

fn term_passes(term: &RelatedRows, row: &BTreeMap<String, String>) -> bool {
    term.filter.as_ref().is_none_or(|f| holds(f, row))
}

/// The status and enum fields of `entity`, each with every value.
fn full(entity: &Entity) -> Valuation {
    let mut out = BTreeMap::new();
    if let Some(sf) = &entity.status {
        out.insert(sf.field.clone(), state_names(entity));
    }
    for f in &entity.fields {
        if !f.values.is_empty() {
            out.insert(f.name.clone(), f.values.clone());
        }
    }
    out
}

/// Completes `vals` with every value of the fields it leaves out.
fn completed(entity: &Entity, vals: &Valuation) -> Valuation {
    let mut out = full(entity);
    for (f, v) in vals {
        out.insert(f.clone(), v.clone());
    }
    out
}

/// Whether every row these values allow passes the term (`Some(true)`), none
/// does (`Some(false)`), or some do.
fn passes(term: &RelatedRows, entity: &Entity, vals: &Valuation) -> Option<bool> {
    let results: BTreeSet<bool> = combos(&completed(entity, vals))
        .iter()
        .map(|c| term_passes(term, c))
        .collect();
    match (results.contains(&true), results.contains(&false)) {
        (true, false) => Some(true),
        (false, true) => Some(false),
        _ => None,
    }
}

fn passes_all(term: &RelatedRows, entity: &Entity, vals: &Valuation) -> bool {
    passes(term, entity, vals) == Some(true)
}

fn passes_none(term: &RelatedRows, entity: &Entity, vals: &Valuation) -> bool {
    passes(term, entity, vals) == Some(false)
}

/// What a write does to how many rows pass the term: for each row it may
/// find, -1 (it leaves), 0, or 1 (it enters). Sorted, without repeats.
fn moves(
    term: &RelatedRows,
    entity: &Entity,
    before: &Valuation,
    to: &Option<To>,
    set: &BTreeMap<String, Update>,
) -> Vec<i64> {
    let status = entity.status.as_ref().map(|s| s.field.clone());
    let mut out = BTreeSet::new();
    for b in combos(&completed(entity, before)) {
        // The values after: the status it sets, the enum fields it sets.
        let mut after: Valuation = b
            .iter()
            .map(|(f, v)| (f.clone(), vec![v.clone()]))
            .collect();
        if let (Some(sf), Some(to)) = (&status, to) {
            after.insert(
                sf.clone(),
                match to {
                    To::State(s) => vec![s.clone()],
                    To::Unknown => state_names(entity),
                },
            );
        }
        for f in &entity.fields {
            if let Some(u) = set.get(&f.name)
                && !f.values.is_empty()
            {
                after.insert(
                    f.name.clone(),
                    match u {
                        Update::Set(Val::Label { label }) => vec![label.clone()],
                        _ => f.values.clone(),
                    },
                );
            }
        }
        let was = term_passes(term, &b);
        for a in combos(&after) {
            let is = term_passes(term, &a);
            out.insert(i64::from(is) - i64::from(was));
        }
    }
    out.into_iter().collect()
}

/// Whether an aggregate's filter (a status filter and enum comparisons)
/// counts exactly the rows the term's filter does.
fn same_rows(term: &RelatedRows, entity: &Entity, filter: &Where, enums: &[&FieldCmp]) -> bool {
    combos(&full(entity)).iter().all(|row| {
        let status_ok = entity.status.as_ref().is_none_or(|sf| {
            let s = &row[&sf.field];
            match filter {
                Where::Any => true,
                Where::In(states) => states.contains(s),
                Where::NotIn(states) => !states.contains(s),
                Where::SameAs(_) => false,
            }
        });
        let enums_ok = enums.iter().all(|m| match &m.value {
            Val::Label { label } => match m.op {
                CmpOp::Eq => row.get(&m.field) == Some(label),
                CmpOp::Ne => row.get(&m.field) != Some(label),
                _ => false,
            },
            _ => false,
        });
        (status_ok && enums_ok) == term_passes(term, row)
    })
}
