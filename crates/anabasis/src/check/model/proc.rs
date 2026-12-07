//! Per-process compiler state ([`ProcCompiler`]), its intermediate nodes
//! ([`SNode`], [`G`]), bind indexing, and row-class resolution.

use std::collections::{BTreeMap, BTreeSet};
use std::rc::Rc;
use std::time::Instant;

use super::compile::Shared;
use super::names::{bind_field, input_field, key_label, listed_field, related_bind};
use super::summaries::walk_ops;
use super::units::Unit;
use super::{Counter, Heard, LeaseModel, Micro, NOTHING, OTHER_OUTCOME, PCond, ParentModel, Stmt};
use crate::check::run::{Budget, Over};
use crate::ir::{
    Callback, Delivery, Entity, Isolation, Key, KeyPart, Loc, Lock, Op, Provider, Related, Row,
    Term, Val,
};

/// Which row a statement names, as far as one process can tell.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Class {
    /// A row named by a value fixed for the whole run.
    Param { field: String, value: String },
    /// A row named by a value that is new in every iteration of loop `lp`.
    LoopParam {
        lp: usize,
        field: String,
        value: String,
    },
    /// Whatever row a read with no unique filter returned.
    Picked { bind: String, lp: Option<usize> },
    /// The element of loop `lp`, which walks a `read_many` of the entity.
    Element { lp: usize },
    /// A row of the related entity (`Model::parent`) named by a value fixed
    /// for the run: whether it is `par`.
    Parent { value: String },
}

impl Class {
    pub(super) fn loop_id(&self) -> Option<usize> {
        match self {
            Class::Param { .. } | Class::Parent { .. } => None,
            Class::LoopParam { lp, .. } | Class::Element { lp } => Some(*lp),
            Class::Picked { lp, .. } => *lp,
        }
    }
}

/// A resolved row name: a class (`None`: a row nobody can name again, chosen
/// afresh at the statement), and the bind it was read through, when the
/// statement uses a field of an earlier read's row (which may have found
/// nothing).
#[derive(Debug, Clone)]
pub(super) struct Named {
    pub(super) class: Option<Class>,
    pub(super) through: Option<String>,
}

#[derive(Debug, Clone)]
pub(super) enum BindKind {
    Create,
    Read {
        row: Row,
    },
    Write {
        row: Row,
    },
    ReadMany,
    Element {
        source: Option<String>,
    },
    /// What a call to a provider answered.
    Answer {
        provider: String,
    },
    /// A count or a sum of rows.
    Aggregate,
    /// Whether an insert that skips a duplicate inserted; `linked`: its key
    /// is the id of the message the run was delivered.
    Claim {
        linked: bool,
    },
}

#[derive(Debug, Clone)]
pub(super) struct BindInfo {
    pub(super) entity: String,
    pub(super) kind: BindKind,
    /// Innermost loop the bind is made in.
    pub(super) lp: Option<usize>,
}

pub(super) type Assign = BTreeMap<Class, bool>;

/// What the model being compiled tracks.
#[derive(Clone, Copy)]
pub(super) struct Mode<'m> {
    /// A user promise: no `known`, numeric tests and fields.
    pub(super) promise: bool,
    /// The status is tracked (always, for the built-in promises).
    pub(super) status: bool,
    /// The numeric fields tracked.
    pub(super) nums: &'m [String],
    /// The unit values count (see `Model::scale`).
    pub(super) unit: Unit,
    /// The relations tracked (several rows only).
    pub(super) refs: &'m [String],
    /// Several rows.
    pub(super) multi: bool,
    /// The tracked enum fields, with their values.
    pub(super) enums: &'m BTreeMap<String, Vec<String>>,
    /// The entity's `set_later` fields, when the model honours them.
    pub(super) set_later: &'m [String],
    /// The lease, for a lease's promise.
    pub(super) lease: Option<&'m LeaseModel>,
    /// The providers declared for the entity.
    pub(super) providers: &'m [&'m Provider],
    /// The statements that stand for statements on related rows.
    pub(super) rewritten: &'m BTreeSet<Loc>,
    /// The related row the promise reads.
    pub(super) parent: Option<&'m ParentModel>,
    /// The counts the promise reads.
    pub(super) counters: &'m [Counter],
    /// For each counter of related rows: the entity its rows are of, the
    /// foreign key, and the field of the tracked row it references.
    pub(super) children: &'m [(usize, String, String, String)],
    /// The outbox whose rows about the tracked row are messages: its entity,
    /// the foreign key naming the tracked row, the field that references,
    /// its unique fields, and the filters of the consumers fed by it.
    pub(super) outbox: Option<&'m Outbox>,
    /// How far building the model may go; `None` outside `check`.
    pub(super) bound: Option<Budget>,
}

/// An outbox the model holds messages of.
#[derive(Debug, Clone)]
pub(super) struct Outbox {
    pub(super) entity: String,
    pub(super) fk: String,
    pub(super) references: String,
    pub(super) unique: Vec<String>,
    pub(super) filters: Vec<BTreeMap<String, String>>,
}

impl Mode<'_> {
    /// Index of a tracked field in a row's record.
    pub(super) fn tracked(&self, field: &str) -> Option<usize> {
        self.nums.iter().chain(self.refs).position(|f| f == field)
    }

    pub(super) fn is_ref(&self, i: usize) -> bool {
        i >= self.nums.len()
    }
}

/// What makes two advisory keys equal: the function, then each part's text,
/// or the entity and field of the row it names.
pub(super) type KeyId = (
    Option<String>,
    Vec<(Option<String>, Option<(String, String)>)>,
);

pub(super) struct ProcCompiler<'m> {
    pub(super) mode: Mode<'m>,
    /// Building went over the budget inside a loop: `finish` stops there.
    pub(super) over: Option<Over>,
    pub(super) entities: &'m [Entity],
    pub(super) shared: &'m mut Shared,
    pub(super) mutable: &'m BTreeSet<(String, String)>,
    /// Several rows: the slot field of each row class, and the loop it is
    /// chosen in (`None`: when the run starts; picked classes are set by
    /// their read).
    pub(super) slots: BTreeMap<Class, (String, Option<usize>)>,
    /// Inputs that name rows (ids).
    pub(super) id_inputs: BTreeSet<String>,
    /// The isolation of each transaction around the statement being
    /// specialized, outermost first.
    pub(super) tx_iso: Vec<Isolation>,
    /// Input names the process uses: their field, and the loop they are new
    /// in (`None`: fixed for the run).
    pub(super) inputs: BTreeMap<String, (String, Option<usize>)>,
    /// Local fields holding numeric fields reads saw.
    pub(super) num_fields: BTreeSet<String>,
    pub(super) entity: &'m Entity,
    pub(super) generated: BTreeSet<String>,
    pub(super) states: &'m [String],
    keys: &'m mut Vec<(KeyId, String)>,
    pub(super) binds: BTreeMap<String, BindInfo>,
    loops: usize,
    /// Loop id of each `for_each`, by its location and element.
    pub(super) loop_ids: BTreeMap<(Loc, String), usize>,
    pub(super) stmts: Vec<Stmt>,
    pub(super) graph: Vec<G>,
    /// While a block is laid out: the node after it, by its label.
    pub(super) after_block: BTreeMap<u32, usize>,
    /// Values each field can hold right after the statement that sets it.
    pub(super) domains: BTreeMap<String, Vec<String>>,
    /// The process's callback link, when the provider calls it.
    pub(super) callback: Option<&'m Callback>,
    /// Fields holding what a provider said, by the name of the value.
    pub(super) heard: BTreeMap<String, String>,
    /// For a write of another entity with a filter on a row of this one
    /// (`queue: { status: ACTIVE }`), by the write's bind: the read that
    /// stands for the filter's look at that row, and the filter.
    pub(super) related: BTreeMap<String, Vec<(String, Related)>>,
    /// The outbox the process is fed by, when the model holds its messages.
    pub(super) delivery: Option<&'m Delivery>,
}

#[derive(Debug, Clone)]
pub(super) enum SNode {
    Stmt(Stmt),
    If {
        cond: PCond,
        at: Loc,
        then: Vec<SNode>,
        otherwise: Vec<SNode>,
    },
    Loop {
        resets: Vec<String>,
        choose: Vec<String>,
        untracked: Vec<Body>,
        /// Iterations whose element is the tracked row: at most one per run
        /// of the loop, and only when the `read_many` listed it.
        tracked: Option<(String, Vec<String>, Vec<Body>)>,
    },
    Tx {
        atomic: bool,
        body: Vec<SNode>,
    },
    Throw,
    /// A provider's word lands in `field` (not a statement).
    Hear {
        field: String,
        from: Heard,
    },
    /// `body`, which a `Leave(label)` in it leaves for what follows.
    Block {
        label: u32,
        body: Vec<SNode>,
    },
    Leave(u32),
}

/// One way an iteration can go.
#[derive(Debug, Clone)]
pub(super) struct Body {
    pub(super) nodes: Vec<SNode>,
}

#[derive(Debug, Clone)]
pub(super) enum G {
    Stmt {
        stmt: usize,
        next: usize,
    },
    Branch {
        cond: PCond,
        at: Loc,
        then: usize,
        otherwise: usize,
    },
    TxEnd {
        atomic: bool,
        next: usize,
    },
    Throw {
        tx: Option<bool>,
    },
    LoopHead {
        iterate: Vec<usize>,
        exit: usize,
    },
    IterStart {
        resets: Vec<String>,
        choose: Vec<String>,
        element: Option<(String, Vec<String>)>,
        next: usize,
    },
    Choice {
        options: Vec<usize>,
    },
    Hear {
        field: String,
        from: Heard,
        next: usize,
    },
    End,
}

pub(super) const END: usize = 0;

pub(super) type Path = (Vec<Micro>, Option<usize>);

/// The paths from a node, by the node and the loop heads around it.
pub(super) type Memo = BTreeMap<(usize, Vec<usize>), Rc<Vec<Path>>>;

/// A step before ids and resets: (from, statement, micro, to).
pub(super) type RawStep = (Option<usize>, usize, Vec<Micro>, Option<usize>);

impl<'m> ProcCompiler<'m> {
    pub(super) fn new(
        entities: &'m [Entity],
        entity: &'m Entity,
        states: &'m [String],
        keys: &'m mut Vec<(KeyId, String)>,
        shared: &'m mut Shared,
        mutable: &'m BTreeSet<(String, String)>,
        mode: Mode<'m>,
    ) -> Self {
        ProcCompiler {
            over: None,
            mode,
            entities,
            shared,
            mutable,
            slots: BTreeMap::new(),
            id_inputs: BTreeSet::new(),
            tx_iso: Vec::new(),
            inputs: BTreeMap::new(),
            num_fields: BTreeSet::new(),
            entity,
            generated: entity.generated.iter().cloned().collect(),
            states,
            keys,
            binds: BTreeMap::new(),
            loops: 0,
            loop_ids: BTreeMap::new(),
            stmts: Vec::new(),
            graph: vec![G::End],
            after_block: BTreeMap::new(),
            domains: BTreeMap::new(),
            callback: None,
            heard: BTreeMap::new(),
            related: BTreeMap::new(),
            delivery: None,
        }
    }

    /// The row the delivered message is about, as a class of names.
    pub(super) fn delivered_class(&self) -> Option<Class> {
        let (d, ob) = (self.delivery?, self.mode.outbox?);
        Some(Class::Param {
            field: ob.references.clone(),
            value: format!("{}.{}", d.param, ob.fk),
        })
    }

    /// Whether the run is for a message about the tracked row.
    pub(super) fn delivered_here(&self, assign: &Assign) -> bool {
        self.delivered_class()
            .is_some_and(|c| assign.get(&c).copied().unwrap_or(false))
    }

    pub(super) fn provider(&self, name: &str) -> Option<&'m Provider> {
        self.mode.providers.iter().copied().find(|p| p.name == name)
    }

    /// The provider whose answer or callback outcome `value` is, if any.
    pub(super) fn word_of(&self, value: &str) -> Option<&'m Provider> {
        if let Some(cb) = self.callback
            && cb.outcome == value
        {
            return self.provider(&cb.provider);
        }
        self.binds.get(value).and_then(|b| match &b.kind {
            BindKind::Answer { provider, .. } => self.provider(provider),
            _ => None,
        })
    }

    /// Where the word in `field` comes from under `assign`: honest about
    /// the tracked row, or any value.
    pub(super) fn source(
        &self,
        provider: &Provider,
        row: &Row,
        assign: &Assign,
        answer: bool,
    ) -> Heard {
        let tracked = self
            .named_row(row)
            .and_then(|n| Self::tracked(assign, &n))
            .unwrap_or(false);
        if provider.honest && tracked {
            if answer {
                Heard::Answer {
                    provider: provider.name.clone(),
                }
            } else {
                Heard::Callback {
                    provider: provider.name.clone(),
                }
            }
        } else {
            // Every value a provider's word can be when nothing is trusted.
            let mut values = provider.outcomes.clone();
            values.push(NOTHING.into());
            values.push(OTHER_OUTCOME.into());
            Heard::Any { values }
        }
    }

    pub(super) fn mine(&self, entity: &str) -> bool {
        entity == self.entity.name
    }

    /// The entity of the related row the promise reads (`Model::parent`).
    pub(super) fn is_parent(&self, entity: &str) -> bool {
        self.mode.parent.is_some_and(|p| p.entity == entity)
    }

    /// Longest bind name that `name` equals or accesses a field of.
    pub(super) fn root_bind(&self, name: &str) -> Option<&String> {
        self.binds
            .keys()
            .filter(|b| name == b.as_str() || name.starts_with(&format!("{b}.")))
            .max_by_key(|b| b.len())
    }

    /// A row of the related entity a statement names: `par` or not, a
    /// choice per name fixed for the run. A name nobody can name again
    /// (`"?"`, or rooted at a bind made in a loop) is no class: chosen at
    /// the statement.
    pub(super) fn related_named(&self, row: &Row) -> Named {
        let none = Named {
            class: None,
            through: None,
        };
        let Row::Unique { value, .. } = row else {
            return none;
        };
        if value == "?"
            || self
                .root_bind(value)
                .is_some_and(|b| self.binds[b].lp.is_some())
        {
            return none;
        }
        Named {
            class: Some(Class::Parent {
                value: value.clone(),
            }),
            through: None,
        }
    }

    /// Records every bind and loop of the body.
    pub(super) fn index(&mut self, ops: &[Op], lp: Option<usize>) {
        for op in ops {
            match op {
                Op::Create {
                    entity,
                    bind: Some(bind),
                    ..
                } => {
                    self.add_bind(bind, entity, BindKind::Create, lp);
                }
                Op::Read {
                    entity, row, bind, ..
                } => {
                    let kind = BindKind::Read { row: row.clone() };
                    self.add_bind(bind, entity, kind, lp);
                }
                Op::ReadMany { entity, bind, .. } => {
                    self.add_bind(bind, entity, BindKind::ReadMany, lp);
                }
                Op::Write {
                    entity,
                    row,
                    bind: Some(bind),
                    related,
                    ..
                } => {
                    let kind = BindKind::Write { row: row.clone() };
                    self.add_bind(bind, entity, kind, lp);
                    if !self.mine(entity) {
                        let mut reads = Vec::new();
                        let mine: Vec<&Related> =
                            related.iter().filter(|r| self.mine(&r.entity)).collect();
                        for r in mine {
                            let read = related_bind(bind, reads.len());
                            let kind = BindKind::Read { row: r.row.clone() };
                            self.add_bind(&read, &r.entity, kind, lp);
                            reads.push((read, r.clone()));
                        }
                        if !reads.is_empty() {
                            self.related.insert(bind.clone(), reads);
                        }
                    }
                }
                Op::ForEach {
                    source,
                    bind,
                    at,
                    body,
                    ..
                } => {
                    self.loops += 1;
                    let id = self.loops;
                    self.loop_ids.insert((at.clone(), bind.clone()), id);
                    let kind = BindKind::Element {
                        source: source.clone(),
                    };
                    self.add_bind(bind, "", kind, Some(id));
                    self.index(body, Some(id));
                }
                Op::If {
                    then, otherwise, ..
                } => {
                    self.index(then, lp);
                    self.index(otherwise, lp);
                }
                Op::Transaction { body, .. } | Op::Block { body, .. } => self.index(body, lp),
                // A count or a sum this model does not stand for: a number
                // nobody knows (in every iteration of a loop it is in).
                Op::Aggregate { entity, bind, .. } => {
                    self.add_bind(bind, entity, BindKind::Aggregate, lp);
                }
                Op::Ask { provider, bind, .. } => {
                    let kind = BindKind::Answer {
                        provider: provider.clone(),
                    };
                    self.add_bind(bind, "", kind, lp);
                }
                Op::Claim { key, bind, .. } => {
                    let linked = match (self.delivery, self.mode.outbox) {
                        (Some(d), Some(ob)) => {
                            key.len() == 1
                                && key.iter().all(|(f, v)| {
                                    ob.unique.iter().any(|u| *v == format!("{}.{u}", d.param))
                                        && !f.is_empty()
                                })
                        }
                        _ => false,
                    };
                    self.add_bind(bind, "", BindKind::Claim { linked }, lp);
                }
                _ => {}
            }
        }
    }

    fn add_bind(&mut self, bind: &str, entity: &str, kind: BindKind, lp: Option<usize>) {
        self.binds.insert(
            bind.into(),
            BindInfo {
                entity: entity.into(),
                kind,
                lp,
            },
        );
    }

    /// The `read_many` of this entity a loop element comes from.
    pub(super) fn listed_source(&self, element: &str) -> Option<&str> {
        let info = self.binds.get(element)?;
        let BindKind::Element {
            source: Some(source),
        } = &info.kind
        else {
            return None;
        };
        let src = self.binds.get(source)?;
        (matches!(src.kind, BindKind::ReadMany) && self.mine(&src.entity))
            .then_some(source.as_str())
    }

    fn resolve(&self, field: &str, value: &str) -> Named {
        let fresh = Named {
            class: None,
            through: None,
        };
        if value == "?" {
            return fresh;
        }
        let Some(root) = self.root_bind(value) else {
            return Named {
                class: Some(Class::Param {
                    field: field.into(),
                    value: value.into(),
                }),
                through: None,
            };
        };
        let info = &self.binds[root];
        let exact = value.len() > root.len() && &value[root.len() + 1..] == field;
        if exact && self.mine(&info.entity) {
            match &info.kind {
                BindKind::Read {
                    row: Row::Unique { field, value },
                }
                | BindKind::Write {
                    row: Row::Unique { field, value },
                } => {
                    let base = self.resolve(field, value);
                    return Named {
                        class: base.class,
                        through: Some(root.clone()),
                    };
                }
                BindKind::Read { row: Row::All } => {
                    return Named {
                        class: Some(Class::Picked {
                            bind: root.clone(),
                            lp: info.lp,
                        }),
                        through: Some(root.clone()),
                    };
                }
                BindKind::Create => {
                    return Named {
                        class: Some(Class::Picked {
                            bind: root.clone(),
                            lp: info.lp,
                        }),
                        through: None,
                    };
                }
                _ => {}
            }
        }
        if exact && self.listed_source(root).is_some() {
            let lp = info.lp.expect("an element is made by its loop");
            return Named {
                class: Some(Class::Element { lp }),
                through: None,
            };
        }
        if matches!(
            info.kind,
            BindKind::Write { row: Row::All } | BindKind::ReadMany
        ) {
            // A write of every matching row and a read of many rows name no single row.
            return fresh;
        }
        let class = match info.lp {
            Some(lp) => Class::LoopParam {
                lp,
                field: field.into(),
                value: value.into(),
            },
            None => Class::Param {
                field: field.into(),
                value: value.into(),
            },
        };
        Named {
            class: Some(class),
            through: None,
        }
    }

    pub(super) fn named_row(&self, row: &Row) -> Option<Named> {
        match row {
            Row::All => None,
            Row::Unique { field, value } => Some(self.resolve(field, value)),
        }
    }

    /// Every class the statements on this entity name, by loop (`None`: the
    /// whole run).
    pub(super) fn classes(&self, ops: &[Op], out: &mut BTreeMap<Option<usize>, BTreeSet<Class>>) {
        walk_ops(ops, &mut |op| {
            let mut named = Vec::new();
            match op {
                Op::Read {
                    entity, row, bind, ..
                } if self.mine(entity) => match self.named_row(row) {
                    Some(n) => named.push(n),
                    None => named.push(Named {
                        class: Some(Class::Picked {
                            bind: bind.clone(),
                            lp: self.binds[bind].lp,
                        }),
                        through: None,
                    }),
                },
                Op::Write {
                    entity,
                    row,
                    related,
                    ..
                } if self.mine(entity) => {
                    named.extend(self.named_row(row));
                    for r in related
                        .iter()
                        .filter(|r| self.mode.parent.is_some_and(|p| p.fk == r.fk))
                    {
                        named.push(self.related_named(&r.row));
                    }
                }
                Op::Read { entity, row, .. }
                | Op::Write { entity, row, .. }
                | Op::Lock {
                    lock: Lock::Row { entity, row },
                    ..
                } if self.is_parent(entity) => named.push(self.related_named(row)),
                Op::ReadMany {
                    entity, matches, ..
                } if self.mine(entity) => {
                    if let Some(p) = self.mode.parent {
                        for m in matches.iter().filter(|m| m.field == p.fk) {
                            if let Val::Name(v) = &m.value {
                                named.push(self.related_named(&Row::Unique {
                                    field: "id".into(),
                                    value: v.clone(),
                                }));
                            }
                        }
                    }
                }
                // The look a relation filter takes at a row of this entity.
                Op::Write {
                    bind: Some(bind), ..
                } if self.related.contains_key(bind) => {
                    for (read, r) in &self.related[bind] {
                        named.push(self.named_row(&r.row).unwrap_or(Named {
                            class: Some(Class::Picked {
                                bind: read.clone(),
                                lp: self.binds[read].lp,
                            }),
                            through: None,
                        }));
                    }
                }
                Op::Lock {
                    lock: Lock::Row { entity, row },
                    ..
                } if self.mine(entity) => named.extend(self.named_row(row)),
                Op::Create {
                    entity, set, bind, ..
                } => {
                    if self.mine(entity)
                        && let Some(bind) = bind
                    {
                        named.push(Named {
                            class: Some(Class::Picked {
                                bind: bind.clone(),
                                lp: self.binds[bind].lp,
                            }),
                            through: None,
                        });
                    }
                    named.extend(self.parent_named(entity, set).into_iter().map(|(_, n)| n));
                }
                Op::Call { target, args, .. } => {
                    named.extend(self.call_named(target, args).into_iter().map(|(_, n)| n));
                }
                Op::Lock {
                    lock: Lock::Key { key },
                    ..
                } => named.extend(self.key_rows(key).unwrap_or_default()),
                _ => {}
            }
            for n in named {
                if let Some(class) = n.class {
                    out.entry(class.loop_id()).or_default().insert(class);
                }
            }
        });
    }

    /// The rows a create names through foreign keys the model follows: per
    /// counter of rows of its entity (`Some(counter)`), and as an outbox row
    /// (`None`).
    pub(super) fn parent_named(
        &self,
        entity: &str,
        set: &BTreeMap<String, Val>,
    ) -> Vec<(Option<usize>, Named)> {
        let value = |fk: &str| match set.get(fk) {
            Some(Val::Name(n)) => n.clone(),
            _ => "?".into(),
        };
        let mut out: Vec<(Option<usize>, Named)> = self
            .mode
            .children
            .iter()
            .filter(|(_, e, ..)| e == entity)
            .map(|(i, _, fk, r)| (Some(*i), self.resolve(r, &value(fk))))
            .collect();
        if let Some(ob) = self.mode.outbox.filter(|o| o.entity == entity) {
            out.push((None, self.resolve(&ob.references, &value(&ob.fk))));
        }
        out
    }

    /// Each counter of calls to `target`, and the row its call names.
    pub(super) fn call_named(
        &self,
        target: &str,
        args: &BTreeMap<String, Val>,
    ) -> Vec<(usize, Named)> {
        let id = self.entity.generated.first().map_or("id", String::as_str);
        self.mode
            .counters
            .iter()
            .enumerate()
            .filter_map(|(i, c)| match &c.term {
                Term::Calls { calls } if calls.target == target => {
                    let value = match args.get(&calls.row) {
                        Some(Val::Name(n)) => n.clone(),
                        _ => "?".into(),
                    };
                    Some((i, self.resolve(id, &value)))
                }
                _ => None,
            })
            .collect()
    }

    /// The rows an advisory key names, when every row part is a row of this
    /// entity; `None` when the key can never be shown equal to another
    /// (unknown, or naming another entity's row).
    pub(super) fn key_rows(&self, key: &Key) -> Option<Vec<Named>> {
        let Key::Known { parts, .. } = key else {
            return None;
        };
        let mut rows = Vec::new();
        for part in parts {
            if let KeyPart::Row { row, field, value } = part {
                if !self.mine(row) {
                    return None;
                }
                rows.push(self.resolve(field, value));
            }
        }
        Some(rows)
    }

    pub(super) fn key_index(&mut self, key: &Key) -> usize {
        let Key::Known { func, parts } = key else {
            unreachable!("only known keys are modeled")
        };
        // Equal keys: the same function, texts, and (entity, field) of each
        // row part; the rows themselves are the tracked one by construction.
        let id = (
            func.clone(),
            parts
                .iter()
                .map(|p| match p {
                    KeyPart::Text(t) => (Some(t.clone()), None),
                    KeyPart::Row { row, field, .. } => (None, Some((row.clone(), field.clone()))),
                })
                .collect::<Vec<_>>(),
        );
        match self.keys.iter().position(|(k, _)| *k == id) {
            Some(i) => i,
            None => {
                self.keys.push((id, key_label(key)));
                self.keys.len() - 1
            }
        }
    }

    /// Whether a row class is the tracked row under `assign` (`None`: the
    /// row is chosen afresh at the statement).
    pub(super) fn tracked(assign: &Assign, named: &Named) -> Option<bool> {
        named
            .class
            .as_ref()
            .map(|c| assign.get(c).copied().unwrap_or(false))
    }

    /// The field holding what a bind saw of the tracked row, when the bind
    /// can be the tracked row under `assign`.
    pub(super) fn field_of(&self, bind: &str, assign: &Assign) -> Option<String> {
        let info = self.binds.get(bind)?;
        match &info.kind {
            // A read or write of the related row: known when it names `par`.
            BindKind::Read { row } | BindKind::Write { row } if self.is_parent(&info.entity) => {
                let class = self.related_named(row).class?;
                (assign.get(&class) == Some(&true)).then(|| bind_field(bind))
            }
            BindKind::Read { row } if self.mine(&info.entity) => {
                let tracked = match self.named_row(row) {
                    Some(named) => Self::tracked(assign, &named) != Some(false),
                    // Several rows: the read stays when its row is none of
                    // the model's, and says whether it found one.
                    None if self.mode.multi => true,
                    None => {
                        let picked = Class::Picked {
                            bind: bind.into(),
                            lp: info.lp,
                        };
                        assign.get(&picked).copied().unwrap_or(false)
                    }
                };
                tracked.then(|| bind_field(bind))
            }
            BindKind::Write { row } if self.mine(&info.entity) => {
                let tracked = match self.named_row(row) {
                    Some(named) => Self::tracked(assign, &named) != Some(false),
                    None => true,
                };
                tracked.then(|| bind_field(bind))
            }
            BindKind::Element { .. } => {
                let source = self.listed_source(bind)?;
                let lp = info.lp?;
                assign
                    .get(&Class::Element { lp })
                    .copied()
                    .unwrap_or(false)
                    .then(|| listed_field(source))
            }
            BindKind::Claim { linked: true } if self.delivered_here(assign) => {
                Some(bind_field(bind))
            }
            _ => None,
        }
    }

    pub(super) fn input(&mut self, name: &str, lp: Option<usize>) -> String {
        let field = input_field(name);
        self.inputs.insert(name.into(), (field.clone(), lp));
        field
    }

    /// Several rows: the local field saying which row `class` is.
    pub(super) fn slot_field(&mut self, class: &Class) -> String {
        if let Some((f, _)) = self.slots.get(class) {
            return f.clone();
        }
        let field = format!("r_{}", self.slots.len() + 1);
        let lp = match class {
            Class::Picked { .. } => Some(usize::MAX),
            other => other.loop_id(),
        };
        self.slots.insert(class.clone(), (field.clone(), lp));
        field
    }

    /// Slot fields chosen when the run starts (`None`) or an iteration of
    /// loop `lp` starts.
    pub(super) fn slots_chosen_in(&self, lp: Option<usize>) -> Vec<String> {
        self.slots
            .values()
            .filter(|(_, l)| *l == lp)
            .map(|(f, _)| f.clone())
            .collect()
    }

    /// Whether building may go on, at a choice among `classes` classes of
    /// rows: one case per choice, each starting in a state of its own, so
    /// more cases than the budget's states is a model too large to build;
    /// so is one whose deadline passed.
    pub(super) fn within(&self, classes: usize) -> Result<(), Over> {
        let Some(bound) = self.mode.bound else {
            return Ok(());
        };
        let cases = 1u64.checked_shl(classes as u32).unwrap_or(u64::MAX);
        if classes >= 64 || cases > bound.states {
            return Err(Over::Cases(cases));
        }
        if Instant::now() >= bound.deadline {
            return Err(Over::Building);
        }
        Ok(())
    }
}
