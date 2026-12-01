//! The extractor's own operation tree. It is the IR before clean-up: binds
//! are ids, names are structured, early exits are still there, and nothing
//! has been pruned yet. `finalize` turns it into `ir::Op`.

use std::collections::BTreeSet;

use crate::ir::{CmpOp, CreateStatus, Isolation, Loc, OnNoMatch, To, Where};

pub type BindId = usize;
pub type ExitId = u32;

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum Root {
    /// A parameter of the process handler.
    Param(String),
    Bind(BindId),
}

/// A value derived from the process inputs or a bind by property access.
/// Within one run of a process, equal names are equal values.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Name {
    pub root: Root,
    pub path: Vec<String>,
}

impl Name {
    pub fn param(name: &str) -> Name {
        Name {
            root: Root::Param(name.into()),
            path: Vec::new(),
        }
    }

    pub fn bind(bind: BindId) -> Name {
        Name {
            root: Root::Bind(bind),
            path: Vec::new(),
        }
    }

    pub fn child(&self, key: &str) -> Name {
        let mut path = self.path.clone();
        path.push(key.into());
        Name {
            root: self.root.clone(),
            path,
        }
    }
}

/// An integer as the extractor knows it, or, for a time field, the clock
/// or no instant.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IVal {
    Int(i64),
    /// A literal that is not an integer, exact.
    Dec(crate::ir::Dec),
    Name(Name),
    /// `a + b`, exact (never with `Unknown` inside).
    Plus(Box<[IVal; 2]>),
    /// `a - b`, exact (never with `Unknown` inside).
    Minus(Box<[IVal; 2]>),
    /// A value of a tracked enum field.
    Label(String),
    Unknown,
    /// The instant the clock gives when the statement runs.
    Now,
    /// No instant (`null`).
    Null,
}

impl IVal {
    fn binds(&self, out: &mut Vec<BindId>) {
        match self {
            IVal::Name(Name {
                root: Root::Bind(b),
                ..
            }) => out.push(*b),
            IVal::Plus(ab) | IVal::Minus(ab) => ab.iter().for_each(|v| v.binds(out)),
            _ => {}
        }
    }
}

/// What a write does to a tracked numeric field.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IUpdate {
    Set(IVal),
    Add(IVal),
    Sub(IVal),
}

impl IUpdate {
    pub fn val(&self) -> &IVal {
        match self {
            IUpdate::Set(v) | IUpdate::Add(v) | IUpdate::Sub(v) => v,
        }
    }
}

/// The binds the values of a create, a write or a filter use.
pub fn val_binds<'v>(vals: impl IntoIterator<Item = &'v IVal>, out: &mut Vec<BindId>) {
    for v in vals {
        v.binds(out);
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IRow {
    All,
    Unique { field: String, value: Option<Name> },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ICond {
    Opaque,
    Status {
        bind: BindId,
        negated: bool,
        states: Vec<String>,
    },
    Matched(BindId),
    /// At least `ms` milliseconds passed since the instant a time field of a
    /// read holds (`stamp`), by a clock read after the last statement.
    Elapsed {
        stamp: Name,
        ms: i64,
    },
    /// Two integers compare so; never `IVal::Unknown`.
    Cmp {
        left: IVal,
        op: CmpOp,
        right: IVal,
    },
    /// What a provider said (an answer bind, or a callback's outcome input)
    /// is in / not in `outcomes`; `None` is no answer.
    Outcome {
        value: Name,
        negated: bool,
        outcomes: Vec<Option<String>>,
    },
    /// Some row of the list a `findMany` returned has its status in
    /// `states`.
    Some {
        list: BindId,
        states: Vec<String>,
    },
    Not(Box<ICond>),
    And(Vec<ICond>),
    Or(Vec<ICond>),
}

impl ICond {
    pub fn not(self) -> ICond {
        ICond::Not(Box::new(self))
    }

    pub fn binds(&self, out: &mut Vec<BindId>) {
        match self {
            ICond::Opaque => {}
            ICond::Status { bind, .. } | ICond::Matched(bind) | ICond::Some { list: bind, .. } => {
                out.push(*bind)
            }
            ICond::Elapsed { stamp: name, .. } | ICond::Outcome { value: name, .. } => {
                if let Root::Bind(b) = name.root {
                    out.push(b);
                }
            }
            ICond::Cmp { left, right, .. } => {
                left.binds(out);
                right.binds(out);
            }
            ICond::Not(c) => c.binds(out),
            ICond::And(cs) | ICond::Or(cs) => cs.iter().for_each(|c| c.binds(out)),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IKeyPart {
    Text(String),
    /// A runtime value; it becomes a row part if some statement of the same
    /// process selects a row by it.
    Value(Option<Name>),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IKey {
    Unknown,
    Known {
        func: Option<String>,
        parts: Vec<IKeyPart>,
    },
}

#[derive(Debug, Clone)]
pub struct Site {
    pub at: Loc,
    pub via: Vec<Loc>,
}

/// A write's filter on a row of another entity it relates to by a foreign
/// key: see `ir::Related`.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct IRelated {
    pub entity: usize,
    /// The foreign key of the written row the filter goes through.
    pub fk: String,
    pub row: IRow,
    pub filter: Where,
    pub matches: Vec<(String, CmpOp, IVal)>,
}

#[derive(Debug, Clone)]
pub enum IOp {
    Create {
        entity: usize,
        status: CreateStatus,
        /// Every tracked numeric field of the new row.
        set: Vec<(String, IVal)>,
        /// For an outbox row: text fields a delivery filters on, set to a literal.
        tags: Vec<(String, String)>,
        on_conflict: crate::ir::OnConflict,
        site: Site,
    },
    Read {
        entity: usize,
        row: IRow,
        filter: Where,
        /// Comparisons on tracked numeric fields and relations.
        matches: Vec<(String, CmpOp, IVal)>,
        /// The whole filter is in `filter` and `matches`.
        exact: bool,
        bind: BindId,
        on_no_match: OnNoMatch,
        site: Site,
    },
    ReadMany {
        entity: usize,
        filter: Where,
        matches: Vec<(String, CmpOp, IVal)>,
        /// The whole filter is in `filter` and `matches`.
        exact: bool,
        bind: BindId,
        site: Site,
    },
    /// `count` or `aggregate({ _sum })` whose whole filter is in `filter`
    /// and `matches`; `bind` is the number.
    Aggregate {
        entity: usize,
        filter: Where,
        matches: Vec<(String, CmpOp, IVal)>,
        sum: Option<String>,
        bind: BindId,
        site: Site,
    },
    Write {
        entity: usize,
        row: IRow,
        filter: Where,
        matches: Vec<(String, CmpOp, IVal)>,
        to: Option<To>,
        set: Vec<(String, IUpdate)>,
        /// The `set_later` candidates of the entity it gives a value.
        sets: Vec<String>,
        /// A compare-and-set against the status this read saw.
        same_as: Option<BindId>,
        /// Filters on related rows (`queue: { status: ACTIVE }`).
        related: Vec<IRelated>,
        on_no_match: OnNoMatch,
        bind: BindId,
        site: Site,
    },
    LockRow {
        entity: usize,
        row: IRow,
        /// It throws when it finds no row (`update`).
        throws: bool,
        site: Site,
    },
    LockKey {
        key: IKey,
        site: Site,
    },
    Tx {
        isolation: Isolation,
        wrapper: Option<String>,
        site: Site,
        body: Vec<IOp>,
    },
    If {
        cond: ICond,
        site: Site,
        then: Vec<IOp>,
        otherwise: Vec<IOp>,
    },
    ForEach {
        source: Option<BindId>,
        bind: BindId,
        site: Site,
        body: Vec<IOp>,
    },
    Throw {
        site: Site,
    },
    Havoc {
        entity: usize,
        site: Site,
    },
    /// A call that asks a provider about a row; `bind` is its answer.
    Ask {
        provider: String,
        row: IRow,
        bind: BindId,
        site: Site,
    },
    /// An insert of one row of `model` (a schema model name) that skips a
    /// duplicate of its unique fields `key`; `bind` says whether it inserted.
    Claim {
        model: String,
        key: Vec<(String, Option<Name>)>,
        bind: BindId,
        site: Site,
    },
    /// A call to a function a promise counts the calls of.
    Call {
        target: String,
        args: Vec<(String, IVal)>,
        site: Site,
    },
    /// `return`, `break` or `continue`: leaves the frame, switch or loop
    /// body with this id. Eliminated before the IR is emitted.
    Exit(ExitId),
}

impl IOp {
    /// Whether an `Exit(target)` can be reached inside this op.
    pub fn may_exit(&self, target: ExitId) -> bool {
        match self {
            IOp::Exit(t) => *t == target,
            IOp::If {
                then, otherwise, ..
            } => block_may_exit(then, target) || block_may_exit(otherwise, target),
            IOp::ForEach { body, .. } => block_may_exit(body, target),
            _ => false,
        }
    }
}

pub fn block_may_exit(block: &[IOp], target: ExitId) -> bool {
    block.iter().any(|op| op.may_exit(target))
}

/// Restructures `block` so that no `Exit(target)` is left: whatever follows
/// a branch that may exit moves into the branches that do not.
pub fn eliminate_exits(block: Vec<IOp>, target: ExitId) -> Vec<IOp> {
    let mut out = Vec::with_capacity(block.len());
    let mut rest = block.into_iter();
    while let Some(op) = rest.next() {
        match op {
            IOp::Exit(t) if t == target => return out,
            IOp::Throw { .. } => {
                out.push(op);
                return out;
            }
            IOp::If {
                cond,
                site,
                then,
                otherwise,
            } if block_may_exit(&then, target) || block_may_exit(&otherwise, target) => {
                let tail: Vec<IOp> = rest.collect();
                let mut then = then;
                then.extend(tail.iter().cloned());
                let mut otherwise = otherwise;
                otherwise.extend(tail);
                out.push(IOp::If {
                    cond,
                    site,
                    then: eliminate_exits(then, target),
                    otherwise: eliminate_exits(otherwise, target),
                });
                return out;
            }
            IOp::ForEach {
                source,
                bind,
                site,
                body,
            } if block_may_exit(&body, target) => {
                // An exit inside the loop ends this iteration; the loop may
                // stop after any iteration anyway. What follows the loop runs
                // only if no iteration exited, which the model cannot know.
                let tail = eliminate_exits(rest.collect(), target);
                let loop_site = site.clone();
                out.push(IOp::ForEach {
                    source,
                    bind,
                    site,
                    body: eliminate_exits(body, target),
                });
                if !tail.is_empty() {
                    out.push(IOp::If {
                        cond: ICond::Opaque,
                        site: loop_site,
                        then: Vec::new(),
                        otherwise: tail,
                    });
                }
                return out;
            }
            other => out.push(other),
        }
    }
    out
}

/// A status filter while it is being built.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Filter {
    Any,
    In(BTreeSet<String>),
    NotIn(BTreeSet<String>),
}

impl Filter {
    pub fn and(self, other: Filter) -> Filter {
        match (self, other) {
            (Filter::Any, f) | (f, Filter::Any) => f,
            (Filter::In(a), Filter::In(b)) => Filter::In(&a & &b),
            (Filter::NotIn(a), Filter::NotIn(b)) => Filter::NotIn(&a | &b),
            (Filter::In(a), Filter::NotIn(b)) | (Filter::NotIn(b), Filter::In(a)) => {
                Filter::In(&a - &b)
            }
        }
    }

    pub fn or(self, other: Filter) -> Filter {
        match (self, other) {
            (Filter::Any, _) | (_, Filter::Any) => Filter::Any,
            (Filter::In(a), Filter::In(b)) => Filter::In(&a | &b),
            (Filter::NotIn(a), Filter::NotIn(b)) => Filter::NotIn(&a & &b),
            (Filter::In(a), Filter::NotIn(b)) | (Filter::NotIn(b), Filter::In(a)) => {
                Filter::NotIn(&b - &a)
            }
        }
    }

    pub fn negate(self) -> Filter {
        match self {
            Filter::Any => Filter::Any,
            Filter::In(a) => Filter::NotIn(a),
            Filter::NotIn(a) => Filter::In(a),
        }
    }

    /// As IR, with states in enum order.
    pub fn to_where(&self, states: &[String]) -> Where {
        let ordered = |set: &BTreeSet<String>| {
            let mut v: Vec<String> = set.iter().cloned().collect();
            v.sort_by_key(|s| states.iter().position(|x| x == s));
            v
        };
        match self {
            Filter::Any => Where::Any,
            Filter::In(set) => Where::In(ordered(set)),
            Filter::NotIn(set) if set.is_empty() => Where::Any,
            Filter::NotIn(set) => Where::NotIn(ordered(set)),
        }
    }
}

/// The one transaction in `ops`, when every other operation around it is a
/// branch, throw or exit that reaches no database statement; else `ops`.
pub fn only_transaction(ops: Vec<IOp>) -> Result<IOp, Vec<IOp>> {
    fn plain(op: &IOp) -> bool {
        match op {
            IOp::Throw { .. } | IOp::Exit(_) => true,
            IOp::If {
                then, otherwise, ..
            } => then.iter().chain(otherwise).all(plain),
            _ => false,
        }
    }
    fn find(ops: &[IOp], count: &mut usize) -> bool {
        for op in ops {
            match op {
                IOp::Tx { .. } => *count += 1,
                IOp::If {
                    then, otherwise, ..
                } => {
                    for side in [then, otherwise] {
                        for op in side {
                            if matches!(op, IOp::Tx { .. }) {
                                *count += 1;
                            } else if !plain(op) {
                                return false;
                            }
                        }
                    }
                }
                op if plain(op) => {}
                _ => return false,
            }
        }
        true
    }
    let mut count = 0;
    if !find(&ops, &mut count) || count != 1 {
        return Err(ops);
    }
    let mut ops = ops;
    fn take(ops: &mut Vec<IOp>) -> Option<IOp> {
        if let Some(i) = ops.iter().position(|op| matches!(op, IOp::Tx { .. })) {
            return Some(ops.swap_remove(i));
        }
        for op in ops.iter_mut() {
            if let IOp::If {
                then, otherwise, ..
            } = op
                && let Some(tx) = take(then).or_else(|| take(otherwise))
            {
                return Some(tx);
            }
        }
        None
    }
    take(&mut ops).ok_or(ops)
}
