//! Specializing IR operations into [`SNode`] blocks under one assignment of
//! row classes.

use std::collections::BTreeMap;

use super::graph::any_stmt;
use super::names::{bind_field, listed_field, num_field, outcome_field, related_bind};
use super::proc::{Assign, BindInfo, BindKind, Body, Class, Named, ProcCompiler, SNode};
use super::{
    NExpr, NO_ROW, NOTHING, NUpdate, PCond, PRESENT, Stamp, Stmt, StmtKind, UNKNOWN, Vals,
};
use crate::ir::{
    CmpOp, Cond, CreateStatus, Isolation, LeaseKind, Loc, Lock, OnConflict, OnNoMatch, Op, Related,
    Row, Term, To, Update, Val, Where,
};

impl<'m> ProcCompiler<'m> {
    /// A statement on a row of the related entity: on `par` when the row it
    /// names is `par`.
    fn on_parent(&self, named: &Named, assign: &Assign, mut node: SNode, at: &Loc) -> Vec<SNode> {
        if let SNode::Stmt(stmt) = &mut node {
            stmt.parent = true;
        }
        match named.class.as_ref().map(|c| assign.get(c).copied()) {
            Some(Some(true)) => vec![node],
            Some(Some(false)) => vec![],
            // Maybe `par`, maybe another row.
            Some(None) | None => vec![SNode::If {
                cond: PCond::Opaque,
                at: at.clone(),
                then: vec![node],
                otherwise: vec![],
            }],
        }
    }

    /// The statuses in `states` that `filter` matches.
    fn filter_statuses(states: &[String], filter: &Where) -> Vec<String> {
        states
            .iter()
            .filter(|s| match filter {
                // Any status, as far as the filter alone says; for `SameAs`,
                // the write keeps the bind's (`StmtKind::Write::same_as`).
                Where::Any | Where::SameAs(_) => true,
                Where::In(set) => set.contains(s),
                Where::NotIn(set) => !set.contains(s),
            })
            .cloned()
            .collect()
    }

    /// The related entity's statuses a filter on it matches.
    fn parent_statuses(&self, filter: &Where) -> Vec<String> {
        self.mode
            .parent
            .map_or_else(Vec::new, |p| Self::filter_statuses(&p.states, filter))
    }

    fn parent_stmt(kind: StmtKind, at: &Loc, via: &[Loc]) -> SNode {
        let mut node = Self::stmt(kind, at, via);
        if let SNode::Stmt(stmt) = &mut node {
            stmt.parent = true;
        }
        node
    }

    fn statuses(&self, filter: &Where) -> Vec<String> {
        // A model without the status drops filters on it: they only match more
        // rows.
        if !self.mode.status {
            return self.states.to_vec();
        }
        Self::filter_statuses(self.states, filter)
    }

    /// Whether a read sees what is committed when its statement runs. A
    /// snapshot older than the statement (`repeatable_read`, `snapshot`, or
    /// a level nobody knows) may miss a row committed since the transaction
    /// began, even behind a lock.
    fn fresh_snapshot(&self) -> bool {
        self.tx_iso.first().is_none_or(|i| {
            matches!(
                i,
                Isolation::ReadCommitted | Isolation::ReadUncommitted | Isolation::Serializable
            )
        })
    }

    fn vals_list(vals: &Vals, states: &[String]) -> Vec<String> {
        match vals {
            Vals::One(s) => vec![s.clone()],
            Vals::Set(v) => v.clone(),
            Vals::Any | Vals::Keep => states.to_vec(),
        }
    }

    /// Whether a class names its row by a value made when the row was
    /// created, which no run can hold before that.
    fn made_at_create(&self, class: &Class) -> bool {
        match class {
            Class::Param { field, .. } | Class::LoopParam { field, .. } => {
                self.generated.contains(field)
            }
            Class::Picked { .. } | Class::Element { .. } | Class::Parent { .. } => false,
        }
    }

    /// The tracked field a value names, when it is a field of a read
    /// (`entry.type` gives `type`).
    fn field_named<'v>(&self, val: &'v Val) -> Option<&'v str> {
        let Val::Name(name) = val else {
            return None;
        };
        let (_, rest) = name.rsplit_once('.')?;
        self.mode.nums.iter().any(|f| f == rest).then_some(rest)
    }

    /// The integer a value of the IR is in this variant.
    fn nexpr(&mut self, val: &Val, assign: &Assign) -> NExpr {
        let name = match val {
            Val::Int(n) => {
                return self.mode.unit.int(*n).map_or(NExpr::Any, NExpr::Lit);
            }
            Val::Dec { dec } => return self.mode.unit.dec(dec).map_or(NExpr::Any, NExpr::Lit),
            // A label without the field it is a value of: any value.
            Val::Label { .. } => return NExpr::Any,
            Val::Name(n) if n == "?" => return NExpr::Any,
            Val::Plus { plus: ab } | Val::Minus { minus: ab } => {
                let a = self.nexpr(&ab[0], assign);
                let b = self.nexpr(&ab[1], assign);
                if a == NExpr::Any || b == NExpr::Any {
                    return NExpr::Any;
                }
                let ab = Box::new([a, b]);
                return if matches!(val, Val::Plus { .. }) {
                    NExpr::Plus(ab)
                } else {
                    NExpr::Minus(ab)
                };
            }
            Val::Name(n) => n,
            // Instants are not integers.
            Val::Now(_) | Val::Null => return NExpr::Any,
        };
        let Some(root) = self.root_bind(name).cloned() else {
            return NExpr::Input(self.input(name, None));
        };
        let info = self.binds[&root].clone();
        let rest = name.get(root.len() + 1..).unwrap_or("");
        match &info.kind {
            BindKind::Read { .. } if self.mine(&info.entity) => {
                if !self.mode.nums.iter().any(|f| f == rest) {
                    return NExpr::Any;
                }
                match self.field_of(&root, assign) {
                    Some(hit) => NExpr::BindNum {
                        hit,
                        value: num_field(&root, rest),
                    },
                    None => NExpr::Any,
                }
            }
            // An element of a list the model does not hold: a new value in
            // every iteration.
            BindKind::Element { .. } if self.listed_source(&root).is_none() => {
                NExpr::Input(self.input(name, info.lp))
            }
            _ => NExpr::Any,
        }
    }

    /// The integer a value is, as a value of `field` (which gives a label
    /// its index).
    fn nexpr_of(&mut self, val: &Val, field: Option<&str>, assign: &Assign) -> NExpr {
        match val {
            // The value of a label of enum `field`: its index.
            Val::Label { label } => field
                .and_then(|f| self.mode.enums.get(f))
                .and_then(|values| values.iter().position(|v| v == label))
                .map_or(NExpr::Any, |i| NExpr::Lit(i as i64)),
            other => self.nexpr(other, assign),
        }
    }

    /// A value of a tracked field of the row (`fields` index `i`).
    fn field_expr(&mut self, i: usize, field: &str, val: &Val, assign: &Assign) -> NExpr {
        if self.mode.is_ref(i) {
            self.id_expr(val, assign)
        } else {
            self.nexpr_of(val, Some(field), assign)
        }
    }

    /// The id a value of the IR names (several rows): an input, a relation
    /// of a read of this entity, the id or an unchanging relation of a read
    /// of another entity, or any id.
    fn id_expr(&mut self, val: &Val, assign: &Assign) -> NExpr {
        let name = match val {
            Val::Name(n) if n != "?" => n,
            _ => return NExpr::AnyId,
        };
        let Some(root) = self.root_bind(name).cloned() else {
            let f = self.input(name, None);
            self.id_inputs.insert(f.clone());
            return NExpr::Input(f);
        };
        let info = self.binds[&root].clone();
        let rest = name.get(root.len() + 1..).unwrap_or("").to_owned();
        match &info.kind {
            BindKind::Read { .. } if self.mine(&info.entity) => {
                if !self.mode.refs.contains(&rest) {
                    return NExpr::AnyId;
                }
                match self.field_of(&root, assign) {
                    Some(hit) => NExpr::BindNum {
                        hit,
                        value: num_field(&root, &rest),
                    },
                    None => NExpr::AnyId,
                }
            }
            BindKind::Read {
                row: Row::Unique { field, value },
            } => {
                let Some(other) = self.entities.iter().find(|e| e.name == info.entity) else {
                    return NExpr::AnyId;
                };
                if rest == *field {
                    return self.id_expr(&Val::Name(value.clone()), assign);
                }
                let fixed = other.relations.iter().any(|r| r.field == rest)
                    && !self.mutable.contains(&(other.name.clone(), rest.clone()))
                    && !self.mutable.contains(&(other.name.clone(), "*".into()));
                if !fixed || !other.generated.contains(field) && field != "id" {
                    return NExpr::AnyId;
                }
                let of = self.id_expr(&Val::Name(value.clone()), assign);
                if of == NExpr::AnyId {
                    return NExpr::AnyId;
                }
                let key = (other.name.clone(), rest.clone());
                let func = match self.shared.ref_fns.iter().position(|k| *k == key) {
                    Some(i) => i,
                    None => {
                        self.shared.ref_fns.push(key);
                        self.shared.ref_fns.len() - 1
                    }
                };
                NExpr::Ref {
                    func,
                    of: Box::new(of),
                }
            }
            BindKind::Element { .. } if self.listed_source(&root).is_none() => {
                let f = self.input(name, info.lp);
                self.id_inputs.insert(f.clone());
                NExpr::Input(f)
            }
            _ => NExpr::AnyId,
        }
    }

    fn cond(&mut self, cond: &Cond, assign: &Assign) -> PCond {
        match cond {
            Cond::Opaque => PCond::Opaque,
            Cond::Status { .. } if !self.mode.status => PCond::Opaque,
            Cond::Cmp { .. } if !self.mode.promise => PCond::Opaque,
            Cond::Cmp { left, op, right } => {
                let field = self.field_named(left).or_else(|| self.field_named(right));
                let left = self.nexpr_of(left, field, assign);
                let right = self.nexpr_of(right, field, assign);
                if left == NExpr::Any || right == NExpr::Any {
                    PCond::Opaque
                } else {
                    PCond::Cmp {
                        left,
                        op: *op,
                        right,
                    }
                }
            }
            Cond::Status {
                bind,
                negated,
                states,
            } => match self.field_of(bind, assign) {
                Some(field) => PCond::Status {
                    field,
                    negated: *negated,
                    states: states.clone(),
                },
                None => PCond::Opaque,
            },
            Cond::Matched(bind) => match self.field_of(bind, assign) {
                Some(field) => PCond::Matched(field),
                None => match self.related.get(bind).cloned() {
                    // A write of another entity matched only if the related
                    // row it saw passed the filter; and then maybe not (its
                    // own row is not in this model).
                    Some(reads) => {
                        let mut all: Vec<PCond> = reads
                            .iter()
                            .map(|(read, r)| self.related_cond(read, r, assign))
                            .collect();
                        all.push(PCond::Opaque);
                        PCond::And(all)
                    }
                    None => PCond::Opaque,
                },
            },
            Cond::Elapsed { stamp, ms } => self.elapsed(stamp, *ms, assign),
            // Some listed row has one of `states`: true when the tracked row
            // is in the list with one; otherwise the rows the model does not
            // hold decide.
            Cond::Some { list, states } => match self.binds.get(list) {
                Some(info)
                    if matches!(info.kind, BindKind::ReadMany)
                        && self.mine(&info.entity)
                        && self.mode.status =>
                {
                    PCond::Or(vec![
                        PCond::Status {
                            field: listed_field(list),
                            negated: false,
                            states: states.clone(),
                        },
                        PCond::Opaque,
                    ])
                }
                _ => PCond::Opaque,
            },
            Cond::Outcome {
                value,
                negated,
                outcomes,
            } => match self.word_of(value) {
                // A value the provider does not declare: the model cannot
                // tell it from other undeclared values, so both branches.
                Some(p) if outcomes.iter().flatten().any(|o| !p.outcomes.contains(o)) => {
                    PCond::Opaque
                }
                Some(_) => {
                    // The field holding what a provider said, by the
                    // value's name.
                    let field = outcome_field(value);
                    self.heard.insert(value.into(), field.clone());
                    PCond::Outcome {
                        field,
                        negated: *negated,
                        values: outcomes
                            .iter()
                            .map(|o| o.clone().unwrap_or_else(|| NOTHING.into()))
                            .collect(),
                    }
                }
                // A value no declared provider says: both branches.
                None => PCond::Opaque,
            },
            Cond::Not(c) => PCond::Not(Box::new(self.cond(c, assign))),
            Cond::And(cs) => PCond::And(cs.iter().map(|c| self.cond(c, assign)).collect()),
            Cond::Or(cs) => PCond::Or(cs.iter().map(|c| self.cond(c, assign)).collect()),
        }
    }

    /// Whether the related row a relation filter looked at (through the read
    /// `read`) passed it: its status, and its numbers when tracked. Opaque
    /// when the read is not of a row this model holds.
    fn related_cond(&mut self, read: &str, r: &Related, assign: &Assign) -> PCond {
        let Some(field) = self.field_of(read, assign) else {
            return PCond::Opaque;
        };
        let mut all = Vec::new();
        if r.filter != Where::Any {
            all.push(match self.mode.status {
                true => PCond::Status {
                    field,
                    negated: false,
                    states: self.statuses(&r.filter),
                },
                false => PCond::Opaque,
            });
        }
        for m in &r.matches {
            all.push(self.cond(
                &Cond::Cmp {
                    left: Val::Name(format!("{read}.{}", m.field)),
                    op: m.op,
                    right: m.value.clone(),
                },
                assign,
            ));
        }
        PCond::And(all)
    }

    /// A wait on a stamp a read saw: exact on the lease's time field of a read
    /// that may be the tracked row; opaque on anything else (another time
    /// field, a row that is not the tracked one, a model without the lease).
    fn elapsed(&self, stamp: &str, ms: i64, assign: &Assign) -> PCond {
        let Some(lease) = self.mode.lease else {
            return PCond::Opaque;
        };
        let field = &self.mode.nums[lease.field];
        let Some(bind) = stamp.strip_suffix(&format!(".{field}")) else {
            return PCond::Opaque;
        };
        match self.binds.get(bind) {
            Some(BindInfo {
                entity,
                kind: BindKind::Read { .. },
                ..
            }) if self.mine(entity) => match self.field_of(bind, assign) {
                Some(hit) => PCond::Elapsed {
                    hit,
                    level: num_field(bind, field),
                    need: lease.level(ms),
                },
                None => PCond::Opaque,
            },
            _ => PCond::Opaque,
        }
    }

    /// The level and the lease's effect of a value written into the time field.
    fn stamp(&self, val: Option<&Val>) -> (NExpr, Stamp) {
        let lease = self.mode.lease.expect("a lease's model");
        match val {
            Some(Val::Now(_)) => (NExpr::Lit(lease.now), Stamp::Now),
            Some(Val::Null) => (NExpr::Lit(lease.max), Stamp::Null),
            _ => (NExpr::Any, Stamp::Any),
        }
    }

    /// A statement on a named row: kept when the row is tracked, dropped when
    /// it is not, and optional when it may be (a row chosen afresh, or a field
    /// of a read that may have found nothing).
    fn on_row(&mut self, named: &Named, assign: &Assign, mut node: SNode, at: &Loc) -> Vec<SNode> {
        if let (SNode::Stmt(stmt), Some(class)) = (&mut node, &named.class) {
            stmt.needs_born = self.made_at_create(class);
            if self.mode.multi && assign.get(class).copied().unwrap_or(false) {
                let f = self.slot_field(class);
                match &mut stmt.kind {
                    StmtKind::Read { slot, .. }
                    | StmtKind::Write { slot, .. }
                    | StmtKind::LockRow { slot, .. }
                    | StmtKind::LockKey { slot, .. } => *slot = Some(f),
                    _ => {}
                }
            }
            // The `set_later` field a class finds its row by, if any.
            stmt.needs_set = match class {
                Class::Param { field, .. } | Class::LoopParam { field, .. } => {
                    self.mode.set_later.iter().position(|f| f == field)
                }
                Class::Picked { .. } | Class::Element { .. } | Class::Parent { .. } => None,
            };
        }
        let maybe = |cond: PCond| {
            vec![SNode::If {
                cond,
                at: at.clone(),
                then: vec![node.clone()],
                otherwise: vec![],
            }]
        };
        match Self::tracked(assign, named) {
            Some(false) => vec![],
            None => maybe(PCond::Opaque),
            Some(true) => match named
                .through
                .as_ref()
                .and_then(|b| self.field_of(b, assign))
            {
                // Several rows: the row a read picked is known only when it
                // found one.
                Some(field)
                    if self.mode.multi && matches!(named.class, Some(Class::Picked { .. })) =>
                {
                    maybe(PCond::Matched(field))
                }
                Some(field) => maybe(PCond::Or(vec![PCond::Matched(field), PCond::Opaque])),
                None => vec![node.clone()],
            },
        }
    }

    fn stmt(kind: StmtKind, at: &Loc, via: &[Loc]) -> SNode {
        SNode::Stmt(Stmt {
            kind,
            at: at.clone(),
            via: via.to_vec(),
            in_tx: false,
            atomic: false,
            needs_born: false,
            needs_set: None,
            parent: false,
            in_loop: false,
            places: Vec::new(),
        })
    }

    pub(super) fn specialize(&mut self, ops: &[Op], assign: &Assign) -> Vec<SNode> {
        let mut out = Vec::new();
        for op in ops {
            // A write of another entity whose filter asks a row of this one
            // (`queue: { status: ACTIVE }`): Postgres reads that row at the
            // statement's snapshot, without locking it. A read of the row at
            // the statement stands for that look; whether the write matched
            // then depends on what it saw (`cond`).
            if let Op::Write {
                bind: Some(bind),
                at,
                via,
                ..
            } = op
                && let Some(reads) = self.related.get(bind).cloned()
            {
                let reads: Vec<Op> = reads
                    .into_iter()
                    .map(|(read, r)| Op::Read {
                        entity: r.entity,
                        row: r.row,
                        filter: Where::Any,
                        matches: Vec::new(),
                        exact: false,
                        bind: read,
                        on_no_match: OnNoMatch::Noop,
                        at: at.clone(),
                        via: via.clone(),
                    })
                    .collect();
                out.extend(self.specialize(&reads, assign));
            }
            // A write that may change the tracked row's foreign key to `par`
            // (`data: { queueId }`, `queue: { connect }`, raw SQL), or code
            // the extractor cannot follow on the entity: the row may now
            // relate to another row, of any status. `par` takes any status,
            // or none, there.
            if let Some(p) = self.mode.parent {
                let moves = match op {
                    Op::Write { entity, set, .. } => self.mine(entity) && set.contains_key(&p.fk),
                    Op::Havoc { entity, .. } => self.mine(entity),
                    _ => false,
                };
                if moves {
                    let (at, via) = match op {
                        Op::Write { at, via, .. } | Op::Havoc { at, via, .. } => (at, via),
                        _ => unreachable!("matched above"),
                    };
                    out.push(Self::parent_stmt(StmtKind::Havoc, at, via));
                }
            }
            match op {
                // The related row the promise reads (`Model::parent`): its
                // status, lock and existence, no numbers.
                Op::Create {
                    entity,
                    status,
                    at,
                    via,
                    ..
                } if self.is_parent(entity) => {
                    let p = self.mode.parent.expect("a related row");
                    let status = match status {
                        CreateStatus::State(s) => Vals::One(s.clone()),
                        CreateStatus::Default => match &p.default {
                            Some(d) => Vals::One(d.clone()),
                            None => Vals::Set(p.states.clone()),
                        },
                        CreateStatus::Unknown => Vals::Set(p.states.clone()),
                    };
                    let kind = StmtKind::Create {
                        status,
                        set: Vec::new(),
                        stamp: None,
                        slot: None,
                        must_hit: false,
                    };
                    out.push(Self::parent_stmt(kind, at, via));
                }
                Op::Read {
                    entity,
                    row: row @ Row::Unique { .. },
                    filter,
                    bind,
                    on_no_match,
                    at,
                    via,
                    ..
                } if self.is_parent(entity) => {
                    let statuses = self.parent_statuses(filter);
                    let field = bind_field(bind);
                    let mut domain = statuses.clone();
                    domain.push(NO_ROW.into());
                    self.domains.insert(field.clone(), domain);
                    let kind = StmtKind::Read {
                        field: Some(field),
                        nums: Vec::new(),
                        filter: statuses,
                        throws: *on_no_match == OnNoMatch::Throw,
                        slot: None,
                        pick: false,
                        matches: Vec::new(),
                        exact: false,
                        other: false,
                        rewritten: false,
                    };
                    let named = self.related_named(row);
                    let node = Self::stmt(kind, at, via);
                    out.extend(self.on_parent(&named, assign, node, at));
                }
                Op::Write {
                    entity,
                    row,
                    filter,
                    to,
                    on_no_match,
                    bind,
                    at,
                    via,
                    ..
                } if self.is_parent(entity) => {
                    let p = self.mode.parent.expect("a related row");
                    let to = match to {
                        Some(To::State(s)) => Vals::One(s.clone()),
                        Some(To::Unknown) => Vals::Set(p.states.clone()),
                        None => Vals::Keep,
                    };
                    let bulk = *row == Row::All;
                    let field = bind.as_ref().filter(|_| !bulk).map(|b| bind_field(b));
                    if let Some(field) = &field {
                        let mut domain = Self::vals_list(&to, &p.states);
                        domain.push(NO_ROW.into());
                        self.domains.insert(field.clone(), domain);
                    }
                    let kind = StmtKind::Write {
                        field,
                        filter: self.parent_statuses(filter),
                        same_as: None,
                        matches: Vec::new(),
                        to,
                        set: Vec::new(),
                        sets: Vec::new(),
                        stamp: None,
                        throws: *on_no_match == OnNoMatch::Throw && !bulk,
                        bulk: false,
                        slot: None,
                        rewritten: false,
                    };
                    let node = Self::stmt(kind, at, via);
                    // A write of no one row may or may not include it.
                    let named = if bulk {
                        Named {
                            class: None,
                            through: None,
                        }
                    } else {
                        self.related_named(row)
                    };
                    out.extend(self.on_parent(&named, assign, node, at));
                }
                Op::Lock {
                    lock: Lock::Row { entity, row },
                    throws,
                    at,
                    via,
                } if self.is_parent(entity) => {
                    let kind = StmtKind::LockRow {
                        slot: None,
                        throws: *throws,
                    };
                    let node = Self::stmt(kind, at, via);
                    let named = self.related_named(row);
                    out.extend(self.on_parent(&named, assign, node, at));
                }
                Op::Havoc {
                    entity, at, via, ..
                } if self.is_parent(entity) => {
                    out.push(Self::parent_stmt(StmtKind::Havoc, at, via));
                }
                Op::Create {
                    entity,
                    status,
                    set,
                    bind,
                    at,
                    via,
                    ..
                } if self.mine(entity) => {
                    let status = match status {
                        _ if !self.mode.status => Vals::One(PRESENT.into()),
                        CreateStatus::State(s) => Vals::One(s.clone()),
                        CreateStatus::Default => match &self.entity.default {
                            Some(d) => Vals::One(d.clone()),
                            None => Vals::Any,
                        },
                        CreateStatus::Unknown => Vals::Any,
                    };
                    let mode = self.mode;
                    let time = self.mode.lease.map(|l| l.field);
                    let mut stamp = None;
                    let set = mode
                        .nums
                        .iter()
                        .chain(mode.refs)
                        .enumerate()
                        .map(|(i, f)| {
                            let e = if Some(i) == time {
                                let (e, s) = self.stamp(set.get(f));
                                stamp = Some(s);
                                e
                            } else {
                                match set.get(f) {
                                    Some(v) => self.field_expr(i, f, v, assign),
                                    None if mode.is_ref(i) => NExpr::AnyId,
                                    None => NExpr::Any,
                                }
                            };
                            (i, e)
                        })
                        .collect();
                    if let Some(bind) = bind {
                        let picked = Class::Picked {
                            bind: bind.clone(),
                            lp: self.binds[bind].lp,
                        };
                        if assign.get(&picked).copied().unwrap_or(false) {
                            let slot = mode.multi.then(|| self.slot_field(&picked));
                            out.push(Self::stmt(
                                StmtKind::Create {
                                    status,
                                    set,
                                    stamp,
                                    slot,
                                    must_hit: true,
                                },
                                at,
                                via,
                            ));
                        }
                    } else {
                        out.push(Self::stmt(
                            StmtKind::Create {
                                status,
                                set,
                                stamp,
                                slot: None,
                                must_hit: false,
                            },
                            at,
                            via,
                        ));
                    }
                }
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
                } if self.mine(entity) => {
                    let statuses = self.statuses(filter);
                    let field = bind_field(bind);
                    let mut domain = statuses.clone();
                    domain.push(NO_ROW.into());
                    self.domains.insert(field.clone(), domain);
                    let mode = self.mode;
                    let nums = mode
                        .nums
                        .iter()
                        .chain(mode.refs)
                        .enumerate()
                        .map(|(i, f)| (i, num_field(bind, f)))
                        .collect::<Vec<_>>();
                    self.num_fields
                        .extend(nums.iter().map(|(_, f): &(usize, String)| f.clone()));
                    // Several rows: the filter the read keeps, and whether it
                    // is all of it (a filter on the status a model without
                    // the status drops, or a comparison it cannot evaluate,
                    // makes the read inexact).
                    let mut atoms = Vec::new();
                    let mut whole = *exact
                        && self.fresh_snapshot()
                        && mode.multi
                        && (mode.status || *filter == Where::Any);
                    if mode.multi {
                        for m in matches {
                            let Some(i) = mode.tracked(&m.field) else {
                                whole = false;
                                continue;
                            };
                            let e = self.field_expr(i, &m.field, &m.value, assign);
                            if matches!(e, NExpr::Any | NExpr::AnyId) {
                                whole = false;
                            } else {
                                atoms.push((i, m.op, e));
                            }
                        }
                    }
                    let rewritten = mode.rewritten.contains(at);
                    let read = |slot, pick, other| StmtKind::Read {
                        field: Some(field.clone()),
                        nums: nums.clone(),
                        filter: statuses.clone(),
                        throws: *on_no_match == OnNoMatch::Throw,
                        slot,
                        pick,
                        matches: atoms.clone(),
                        exact: whole,
                        other,
                        rewritten,
                    };
                    match self.named_row(row) {
                        Some(named) => {
                            let node = Self::stmt(read(None, false, false), at, via);
                            out.extend(self.on_row(&named, assign, node, at))
                        }
                        None => {
                            let picked = Class::Picked {
                                bind: bind.clone(),
                                lp: self.binds[bind].lp,
                            };
                            if assign.get(&picked).copied().unwrap_or(false) {
                                let slot = mode.multi.then(|| self.slot_field(&picked));
                                out.push(Self::stmt(read(slot, mode.multi, false), at, via));
                            } else if mode.multi {
                                // It may find a row that is none of the
                                // model's, or nothing.
                                out.push(Self::stmt(read(None, false, true), at, via));
                            }
                        }
                    }
                }
                Op::ReadMany {
                    entity,
                    filter,
                    matches,
                    exact,
                    bind,
                    at,
                    via,
                } if self.mine(entity) => {
                    let mut statuses = self.statuses(filter);
                    // Filtered on the foreign key of the related row the
                    // promise reads, and on nothing the IR leaves out: the
                    // tracked row, whose related row is `par`, is listed
                    // exactly when it matches and the key names `par`. A
                    // snapshot older than the statement may miss it.
                    let mut whole = false;
                    if let Some(p) = self.mode.parent
                        && let [m] = matches.as_slice()
                        && m.field == p.fk
                        && m.op == CmpOp::Eq
                        && let Val::Name(v) = &m.value
                    {
                        let named = self.related_named(&Row::Unique {
                            field: "id".into(),
                            value: v.clone(),
                        });
                        match named.class.as_ref().and_then(|c| assign.get(c).copied()) {
                            // Another row's: the tracked row is not listed.
                            Some(false) => statuses.clear(),
                            Some(true) => {
                                whole = *exact && self.fresh_snapshot() && self.mode.status
                            }
                            None => {}
                        }
                    }
                    let field = listed_field(bind);
                    self.domains.insert(field.clone(), statuses.clone());
                    let kind = StmtKind::ReadMany {
                        field: Some(field),
                        filter: statuses,
                        exact: whole,
                    };
                    out.push(Self::stmt(kind, at, via));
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
                } if self.mine(entity) => {
                    let to = match to {
                        Some(To::State(s)) if self.mode.status => Some(Vals::One(s.clone())),
                        Some(To::Unknown) if self.mode.status => Some(Vals::Any),
                        _ => None,
                    };
                    let mode = self.mode;
                    let time = self.mode.lease.map(|l| l.field);
                    let mut stamp = None;
                    let mut updates = Vec::new();
                    for (i, f) in mode.nums.iter().chain(mode.refs).enumerate() {
                        if let Some(u) = set.get(f) {
                            if Some(i) == time {
                                let v = match u {
                                    Update::Set(v) => Some(v),
                                    Update::Add(_) | Update::Sub(_) => None,
                                };
                                let (e, s) = self.stamp(v);
                                stamp = Some(s);
                                updates.push((i, NUpdate::Set(e)));
                                continue;
                            }
                            let u = match u {
                                Update::Set(v) => NUpdate::Set(self.field_expr(i, f, v, assign)),
                                // Ids are only set: an `increment` of one
                                // is any id.
                                _ if mode.is_ref(i) => NUpdate::Set(NExpr::AnyId),
                                Update::Add(v) => NUpdate::Add(self.nexpr(v, assign)),
                                Update::Sub(v) => NUpdate::Sub(self.nexpr(v, assign)),
                            };
                            updates.push((i, u));
                        }
                    }
                    // A write that touches nothing this model tracks leaves
                    // it (for the built-in promises, one that leaves the
                    // status alone: the lock it takes is left out, which only
                    // adds interleavings).
                    let sets: Vec<usize> = sets
                        .iter()
                        .filter_map(|f| self.mode.set_later.iter().position(|g| g == f))
                        .collect();
                    // A fenced lease keeps every write: it asks each whether
                    // its run lost the lease.
                    let fenced = self.mode.lease.is_some_and(|l| l.kind == LeaseKind::Fenced);
                    if to.is_none() && updates.is_empty() && sets.is_empty() && !fenced {
                        continue;
                    }
                    let to = to.unwrap_or(Vals::Keep);
                    let mut atoms = Vec::new();
                    for m in matches {
                        if let Some(i) = mode.tracked(&m.field)
                            && Some(i) != time
                        {
                            let e = self.field_expr(i, &m.field, &m.value, assign);
                            // A filter the model cannot evaluate is dropped:
                            // it only matches more rows.
                            if !matches!(e, NExpr::Any | NExpr::AnyId) {
                                atoms.push((i, m.op, e));
                            }
                        }
                    }
                    let bulk = *row == Row::All;
                    let rewritten = mode.rewritten.contains(at);
                    let field = bind.as_ref().map(|b| bind_field(b));
                    if let Some(field) = &field {
                        let mut domain = Self::vals_list(&to, self.states);
                        domain.push(if bulk || rewritten { UNKNOWN } else { NO_ROW }.into());
                        self.domains.insert(field.clone(), domain);
                    }
                    let same_as = match filter {
                        Where::SameAs(b) if self.mode.status => self.field_of(b, assign),
                        _ => None,
                    };
                    let kind = StmtKind::Write {
                        field,
                        filter: self.statuses(filter),
                        same_as,
                        matches: atoms,
                        to,
                        set: updates,
                        sets,
                        stamp,
                        throws: *on_no_match == OnNoMatch::Throw && !bulk,
                        bulk,
                        slot: None,
                        rewritten,
                    };
                    let node = Self::stmt(kind, at, via);
                    let place = |me: &mut Self, node: SNode| match me.named_row(row) {
                        Some(named) => me.on_row(&named, assign, node, at),
                        None => vec![node],
                    };
                    // Only a filter through the foreign key that names `par`;
                    // one through another relation to the same entity
                    // (`origin: {...}`) is another row's, and left out.
                    let rel: Vec<&Related> = related
                        .iter()
                        .filter(|r| self.mode.parent.is_some_and(|p| p.fk == r.fk))
                        .collect();
                    if rel.is_empty() {
                        out.extend(place(self, node));
                        continue;
                    }
                    // A filter on the related row (`queue: { status: ACTIVE
                    // }`): Postgres reads it at the statement's snapshot,
                    // without locking it. A read of `par`, the tracked row's
                    // related row, stands for that look; the write then
                    // matches only if what it saw passes. The same write with
                    // a filter nothing passes stands for the other case.
                    let mut none = node.clone();
                    if let SNode::Stmt(Stmt {
                        kind: StmtKind::Write { filter, .. },
                        ..
                    }) = &mut none
                    {
                        filter.clear();
                    }
                    let p = self.mode.parent.expect("a related row");
                    let mut conds = Vec::new();
                    // The foreign key in the same `where` names another row
                    // than `par`: the tracked row does not match.
                    let mut elsewhere = false;
                    for (k, r) in rel.iter().enumerate() {
                        let read = related_bind(&at.to_string(), k);
                        let field = bind_field(&read);
                        let mut domain = p.states.clone();
                        domain.push(NO_ROW.into());
                        self.domains.insert(field.clone(), domain);
                        let kind = StmtKind::Read {
                            field: Some(field.clone()),
                            nums: Vec::new(),
                            filter: p.states.clone(),
                            throws: false,
                            slot: None,
                            pick: false,
                            matches: Vec::new(),
                            exact: false,
                            other: false,
                            rewritten: false,
                        };
                        out.push(Self::parent_stmt(kind, at, via));
                        conds.push(PCond::Status {
                            field,
                            negated: false,
                            states: self.parent_statuses(&r.filter),
                        });
                        if let Some(class) = self.related_named(&r.row).class
                            && assign.get(&class) == Some(&false)
                        {
                            elsewhere = true;
                        }
                    }
                    if elsewhere {
                        out.extend(place(self, none));
                    } else {
                        let then = place(self, node);
                        let otherwise = place(self, none);
                        out.push(SNode::If {
                            cond: PCond::And(conds),
                            at: at.clone(),
                            then,
                            otherwise,
                        });
                    }
                }
                Op::Lock {
                    lock: Lock::Row { entity, row },
                    throws,
                    at,
                    via,
                } if self.mine(entity) => {
                    // A lock on a row nobody can name protects nothing: left out.
                    if let Some(named) = self.named_row(row)
                        && named.class.is_some()
                    {
                        let kind = StmtKind::LockRow {
                            slot: None,
                            throws: *throws,
                        };
                        let node = Self::stmt(kind, at, via);
                        out.extend(self.on_row(&named, assign, node, at));
                    }
                }
                // Several rows: a lock on another entity's row by its id
                // (a parent row, `seat.showId`). With one row it is left out,
                // as any lock on a row the model does not hold.
                Op::Lock {
                    lock:
                        Lock::Row {
                            entity,
                            row: Row::Unique { field, value },
                        },
                    at,
                    via,
                    ..
                } if self.mode.multi && !self.mine(entity) => {
                    let Some(target) = self.entities.iter().find(|e| e.name == *entity) else {
                        continue;
                    };
                    if field != "id" && !target.generated.contains(field) {
                        continue;
                    }
                    let value = self.id_expr(&Val::Name(value.clone()), assign);
                    if value == NExpr::AnyId {
                        continue;
                    }
                    // A foreign key names a row that exists, unless code the
                    // extractor cannot follow may delete it.
                    // A foreign key that may be null names no row.
                    let sure = match &value {
                        NExpr::Ref { func, .. } => {
                            let (owner, field) = &self.shared.ref_fns[*func];
                            self.entities.iter().any(|e| {
                                e.name == *owner
                                    && e.relations.iter().any(|r| r.field == *field && !r.optional)
                            })
                        }
                        _ => false,
                    } && !self.mutable.contains(&(entity.clone(), "*".into()));
                    let family = match self.shared.vlocks.iter().position(|e| e == entity) {
                        Some(i) => i,
                        None => {
                            self.shared.vlocks.push(entity.clone());
                            self.shared.vlocks.len() - 1
                        }
                    };
                    out.push(Self::stmt(
                        StmtKind::LockVal {
                            family,
                            value,
                            sure,
                        },
                        at,
                        via,
                    ));
                }
                Op::Lock {
                    lock: Lock::Key { key },
                    at,
                    via,
                    ..
                } => {
                    let Some(rows) = self.key_rows(key) else {
                        continue;
                    };
                    let mut through = Vec::new();
                    let mut mine = true;
                    for named in &rows {
                        if Self::tracked(assign, named) != Some(true) {
                            mine = false;
                        } else if let Some(f) = named
                            .through
                            .as_ref()
                            .and_then(|b| self.field_of(b, assign))
                        {
                            through.push(PCond::Matched(f));
                        }
                    }
                    if !mine {
                        continue;
                    }
                    let born = rows
                        .iter()
                        .any(|n| n.class.as_ref().is_some_and(|c| self.made_at_create(c)));
                    // Several rows: a key naming one row of the entity is a
                    // key per row; one naming more is left out.
                    let slot = if self.mode.multi {
                        match rows.as_slice() {
                            [] => None,
                            [n] => match &n.class {
                                Some(c) => Some(self.slot_field(c)),
                                None => continue,
                            },
                            _ => continue,
                        }
                    } else {
                        None
                    };
                    let key = self.key_index(key);
                    if slot.is_some() {
                        self.shared.slot_keys.insert(key);
                    }
                    let mut node = Self::stmt(StmtKind::LockKey { key, slot }, at, via);
                    if let SNode::Stmt(stmt) = &mut node {
                        stmt.needs_born = born;
                    }
                    if through.is_empty() {
                        out.push(node);
                    } else {
                        out.push(SNode::If {
                            cond: PCond::And(through),
                            at: at.clone(),
                            then: vec![node],
                            otherwise: vec![],
                        });
                    }
                }
                Op::Havoc {
                    entity, at, via, ..
                } if self.mine(entity) => {
                    out.push(Self::stmt(StmtKind::Havoc, at, via));
                }
                Op::Create {
                    entity,
                    set,
                    tags,
                    on_conflict,
                    at,
                    via,
                    ..
                } => {
                    // One step per counter of its rows (each through its own
                    // foreign key), and one as a message. A create that may
                    // skip a taken key (#41) counts in all of them or in none.
                    let mut counted = Vec::new();
                    for (counter, named) in self.parent_named(entity, set) {
                        let kind = match counter {
                            Some(counter) => StmtKind::Child { counter },
                            // A row no consumer's filter can match is no
                            // message of theirs.
                            None if self.mode.outbox.is_some_and(|ob| {
                                ob.filters.iter().any(|f| {
                                    f.iter().all(|(k, v)| tags.get(k).is_none_or(|t| t == v))
                                })
                            }) =>
                            {
                                StmtKind::Message
                            }
                            None => continue,
                        };
                        let node = Self::stmt(kind, at, via);
                        counted.extend(self.on_row(&named, assign, node, at));
                    }
                    if *on_conflict == OnConflict::Skip && !counted.is_empty() {
                        out.push(SNode::If {
                            cond: PCond::Opaque,
                            at: at.clone(),
                            then: counted,
                            otherwise: vec![],
                        });
                    } else {
                        out.extend(counted);
                    }
                }
                Op::Call {
                    target,
                    args,
                    at,
                    via,
                } => {
                    for (counter, named) in self.call_named(target, args) {
                        let key = match &self.mode.counters[counter].term {
                            Term::Calls { calls } => calls.matches.first().map(|m| {
                                let v = args.get(&m.arg).cloned().unwrap_or(Val::unknown());
                                self.nexpr(&v, assign)
                            }),
                            _ => None,
                        };
                        let node = Self::stmt(StmtKind::Event { counter, key }, at, via);
                        out.extend(self.on_row(&named, assign, node, at));
                    }
                }
                Op::Claim { bind, at, via, .. } => {
                    if matches!(
                        self.binds.get(bind).map(|b| &b.kind),
                        Some(BindKind::Claim { linked: true })
                    ) && self.delivered_here(assign)
                    {
                        let kind = StmtKind::Claim {
                            field: Some(bind_field(bind)),
                        };
                        let field = bind_field(bind);
                        self.domains
                            .insert(field, vec![PRESENT.to_owned(), NO_ROW.to_owned()]);
                        out.push(Self::stmt(kind, at, via));
                    }
                }
                Op::Havoc {
                    entity, at, via, ..
                } => {
                    for (counter, ..) in self.mode.children.iter().filter(|(_, e, ..)| e == entity)
                    {
                        let kind = StmtKind::CountHavoc { counter: *counter };
                        out.push(Self::stmt(kind, at, via));
                    }
                    if self.mode.outbox.is_some_and(|o| o.entity == *entity) {
                        out.push(Self::stmt(StmtKind::MsgHavoc, at, via));
                    }
                }
                Op::Write {
                    entity,
                    set,
                    at,
                    via,
                    ..
                } if !self.mine(entity) => {
                    // A write that moves a counted row or a message to another
                    // row (its foreign key) changes the count: any.
                    for (counter, _, fk, _) in
                        self.mode.children.iter().filter(|(_, e, ..)| e == entity)
                    {
                        if set.contains_key(fk) {
                            let kind = StmtKind::CountHavoc { counter: *counter };
                            out.push(Self::stmt(kind, at, via));
                        }
                    }
                    if let Some(ob) = self.mode.outbox.filter(|o| o.entity == *entity)
                        && (set.contains_key(&ob.fk) || set.is_empty())
                    {
                        out.push(Self::stmt(StmtKind::MsgHavoc, at, via));
                    }
                }
                Op::Transaction {
                    isolation, body, ..
                } => {
                    self.tx_iso.push(*isolation);
                    let body = self.specialize(body, assign);
                    self.tx_iso.pop();
                    if any_stmt(&body, &|_| true) {
                        out.push(SNode::Tx {
                            atomic: *isolation == Isolation::Serializable,
                            body,
                        });
                    } else {
                        out.extend(body);
                    }
                }
                Op::If {
                    cond,
                    at,
                    then,
                    otherwise,
                    ..
                } => {
                    let then = self.specialize(then, assign);
                    let otherwise = self.specialize(otherwise, assign);
                    if !then.is_empty() || !otherwise.is_empty() {
                        out.push(SNode::If {
                            cond: self.cond(cond, assign),
                            at: at.clone(),
                            then,
                            otherwise,
                        });
                    }
                }
                Op::ForEach {
                    source,
                    bind,
                    at,
                    body,
                    ..
                } => {
                    if let Some(node) = self.specialize_loop(source, bind, at, body, assign) {
                        out.push(node);
                    }
                }
                Op::Throw { .. } => out.push(SNode::Throw),
                Op::Block { label, body, .. } => {
                    let body = self.specialize(body, assign);
                    if !body.is_empty() {
                        out.push(SNode::Block {
                            label: *label,
                            body,
                        });
                    }
                }
                Op::Leave { label, .. } => out.push(SNode::Leave(*label)),
                Op::Ask {
                    provider,
                    row,
                    bind,
                    ..
                } => {
                    if let Some(p) = self.provider(provider) {
                        let from = self.source(p, row, assign, true);
                        let field = outcome_field(bind);
                        out.push(SNode::Hear { field, from });
                    }
                }
                _ => {}
            }
        }
        out
    }

    fn specialize_loop(
        &mut self,
        source: &Option<String>,
        bind: &str,
        at: &Loc,
        body: &[Op],
        assign: &Assign,
    ) -> Option<SNode> {
        let lp = self.loop_ids[&(at.clone(), bind.to_owned())];
        let mut by_loop = BTreeMap::new();
        self.classes(body, &mut by_loop);
        let own: Vec<Class> = by_loop
            .remove(&Some(lp))
            .unwrap_or_default()
            .into_iter()
            .filter(|c| *c != Class::Element { lp })
            .collect();
        let listed = source
            .as_ref()
            .filter(|_| self.listed_source(bind).is_some())
            .map(|s| listed_field(s));
        let mut resets: Vec<String> = Vec::new();
        for (name, info) in &self.binds {
            if info.lp != Some(lp) || matches!(info.kind, BindKind::Element { .. }) {
                continue;
            }
            match info.kind {
                BindKind::Create => {}
                BindKind::ReadMany => resets.push(listed_field(name)),
                BindKind::Read { .. } => {
                    resets.push(bind_field(name));
                    resets.extend(self.mode.nums.iter().map(|f| num_field(name, f)));
                }
                _ => resets.push(bind_field(name)),
            }
        }
        if let Err(over) = self.within(own.len()) {
            self.over = Some(over);
            return None;
        }
        let mut untracked = Vec::new();
        let mut tracked = Vec::new();
        for element in [false, true] {
            if element && listed.is_none() {
                continue;
            }
            for bits in 0..(1u64 << own.len()) {
                if let Err(over) = self.within(own.len()) {
                    self.over = Some(over);
                    return None;
                }
                let mut inner = assign.clone();
                for (i, class) in own.iter().enumerate() {
                    inner.insert(class.clone(), bits & (1 << i) != 0);
                }
                inner.insert(Class::Element { lp }, element);
                let nodes = self.specialize(body, &inner);
                if self.over.is_some() {
                    return None;
                }
                if nodes.is_empty() {
                    continue;
                }
                let body = Body { nodes };
                if element {
                    tracked.push(body);
                } else {
                    untracked.push(body);
                }
            }
        }
        if untracked.is_empty() && tracked.is_empty() {
            return None;
        }
        let mut choose: Vec<String> = self
            .inputs
            .values()
            .filter(|(_, l)| *l == Some(lp))
            .map(|(f, _)| f.clone())
            .collect();
        choose.extend(self.slots_chosen_in(Some(lp)));
        let tracked = listed.filter(|_| !tracked.is_empty()).map(|field| {
            let filter = self.domains.get(&field).cloned().unwrap_or_default();
            (field, filter, tracked)
        });
        Some(SNode::Loop {
            resets,
            choose,
            untracked,
            tracked,
        })
    }
}
