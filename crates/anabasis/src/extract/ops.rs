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
    /// No exception reached the catch of a `try`: opaque, kept apart while
    /// the run is extracted so an enclosing `try` finds where this one cut
    /// the body short (`route_to_catch`).
    Caught,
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
            ICond::Opaque | ICond::Caught => {}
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

/// Whether every run of `block` reaches `Exit(target)` or a `throw`, where
/// `eliminate_exits` drops what follows.
fn block_leaves(block: &[IOp], target: ExitId) -> bool {
    for op in block {
        match op {
            IOp::Exit(t) if *t == target => return true,
            IOp::Throw { .. } => return true,
            IOp::If {
                then, otherwise, ..
            } if op.may_exit(target) => {
                return block_leaves(then, target) && block_leaves(otherwise, target);
            }
            IOp::ForEach { .. } if op.may_exit(target) => return false,
            _ => {}
        }
    }
    false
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
                // What follows goes into each branch that may get there; a
                // branch that always leaves first would drop it again.
                let tail: Vec<IOp> = rest.collect();
                let mut then = then;
                if !block_leaves(&then, target) {
                    then.extend(tail.iter().cloned());
                }
                let mut otherwise = otherwise;
                if !block_leaves(&otherwise, target) {
                    otherwise.extend(tail);
                }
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

/// Whether code the extractor does not follow (a havoc) is somewhere in
/// `ops`.
pub fn has_havoc(ops: &[IOp]) -> bool {
    ops.iter().any(|op| match op {
        IOp::Havoc { .. } => true,
        IOp::If {
            then, otherwise, ..
        } => has_havoc(then) || has_havoc(otherwise),
        IOp::ForEach { body, .. } | IOp::Tx { body, .. } => has_havoc(body),
        _ => false,
    })
}

/// The body of a `try` whose catch is taken from wherever an exception can
/// leave it, with the catch's operations `handler` at each such place and
/// what follows the `try` after them (corpus case `99-order-consumer-catch`).
///
/// An exception can come from any statement (one that fails does nothing,
/// as if it came just before it) or from code between statements, so the
/// catch may be taken before each statement, before each `return`, `break`
/// or `continue`, and at the end; a `throw` always takes it. Outside a
/// transaction what ran before stays. A transaction rolls back when an
/// exception leaves it, so taking the catch from inside one is taking it
/// where the transaction began, after a rollback that leaves no trace but
/// what its havocs did through other connections (kept as havocs before the
/// catch); its tests, like its writes, are undone with it. Inside the
/// transaction a `throw` stays a `throw`: that is the run stopping there,
/// which the model already has. A transaction that asks a provider or makes
/// a counted call keeps those after a rollback, which the catch could not
/// see: `None`, and the caller keeps the whole `try` a havoc.
///
/// Two ways to write it, with the same runs (#111). Each place the catch
/// may be taken goes on to what follows the `try`. With no `return`,
/// `break` or `continue` in the `try` or its catch, and no `try` around
/// this one (`nested`) or inside it, that code stays once after the `try`,
/// and the catch is copied to each place. Otherwise that code would be
/// copied into each place, and again for each such `try` after this one or
/// around it: the IR would grow as the product of their throw points. So
/// the catch is written once, `if caught [the body, its throws taking the
/// catch] else [the body cut short (`Router::stops`); the catch]`, and what
/// follows is copied at most into the end of each branch and each `throw`.
/// A `try` inside this one written so hands its exceptions to its own
/// catch: its cut-short part is kept as it is, and this catch is taken
/// from inside it before any statement of its body or of its catch, the
/// same runs as cutting it short too.
pub fn route_to_catch(
    body: Vec<IOp>,
    handler: &[IOp],
    site: &Site,
    after: ExitId,
    nested: bool,
) -> Option<Vec<IOp>> {
    /// Whether `ops` has a `return`, `break` or `continue`, or a `try`
    /// written with `ICond::Caught`, outside transactions.
    fn exits_or_caught(ops: &[IOp]) -> bool {
        ops.iter().any(|op| match op {
            IOp::Exit(_) => true,
            IOp::If {
                cond,
                then,
                otherwise,
                ..
            } => *cond == ICond::Caught || exits_or_caught(then) || exits_or_caught(otherwise),
            IOp::ForEach { body, .. } => exits_or_caught(body),
            _ => false,
        })
    }
    let once = nested || exits_or_caught(&body) || exits_or_caught(handler);
    route(body, handler, site, after, once)
}

/// `route_to_catch` with the catch at each place it may be taken, or
/// (`once`) written once.
fn route(
    body: Vec<IOp>,
    handler: &[IOp],
    site: &Site,
    after: ExitId,
    once: bool,
) -> Option<Vec<IOp>> {
    fn keeps_after_rollback(ops: &[IOp]) -> bool {
        ops.iter().any(|op| match op {
            IOp::Ask { .. } | IOp::Call { .. } => true,
            IOp::If {
                then, otherwise, ..
            } => keeps_after_rollback(then) || keeps_after_rollback(otherwise),
            IOp::ForEach { body, .. } | IOp::Tx { body, .. } => keeps_after_rollback(body),
            _ => false,
        })
    }
    /// A transaction the catch may leave (not one inside a transaction)
    /// keeps what it did after its rollback.
    fn rollback_kept(ops: &[IOp]) -> bool {
        ops.iter().any(|op| match op {
            IOp::If {
                then, otherwise, ..
            } => rollback_kept(then) || rollback_kept(otherwise),
            IOp::ForEach { body, .. } => rollback_kept(body),
            IOp::Tx { body, .. } => keeps_after_rollback(body),
            _ => false,
        })
    }
    fn havocked(ops: &[IOp], out: &mut BTreeSet<usize>, sites: &mut Vec<(usize, Site)>) {
        for op in ops {
            match op {
                IOp::Havoc { entity, site } => {
                    if out.insert(*entity) {
                        sites.push((*entity, site.clone()));
                    }
                }
                IOp::If {
                    then, otherwise, ..
                } => {
                    havocked(then, out, sites);
                    havocked(otherwise, out, sites);
                }
                IOp::ForEach { body, .. } | IOp::Tx { body, .. } => havocked(body, out, sites),
                _ => {}
            }
        }
    }
    struct Router<'h> {
        handler: &'h [IOp],
        site: &'h Site,
        after: ExitId,
    }
    impl Router<'_> {
        /// The catch, then what follows the `try`.
        fn take(&self) -> Vec<IOp> {
            let mut ops = self.handler.to_vec();
            ops.push(IOp::Exit(self.after));
            ops
        }
        /// `if opaque [then]`, a place the catch may be taken.
        fn place(&self, then: Vec<IOp>) -> IOp {
            IOp::If {
                cond: ICond::Opaque,
                site: self.site.clone(),
                then,
                otherwise: Vec::new(),
            }
        }
        fn is_place(&self, op: &IOp) -> bool {
            matches!(op, IOp::If { cond: ICond::Opaque, then, otherwise, .. }
                if otherwise.is_empty() && matches!(then.last(), Some(IOp::Exit(t)) if *t == self.after))
        }
        /// Where the catch may be taken before `op`, unless it may be just
        /// before already.
        fn push_place(&self, out: &mut Vec<IOp>, then: impl FnOnce() -> Vec<IOp>) {
            if !out.last().is_some_and(|op| self.is_place(op)) {
                out.push(self.place(then()));
            }
        }
        /// A transaction the catch leaves: `if opaque [its havocs; then]
        /// else [the transaction]`, which takes the place before it.
        fn rollback(&self, tx: IOp, then: Vec<IOp>) -> IOp {
            let IOp::Tx { body, .. } = &tx else {
                unreachable!("called on a transaction");
            };
            let mut entities = BTreeSet::new();
            let mut sites = Vec::new();
            havocked(body, &mut entities, &mut sites);
            let mut ops: Vec<IOp> = sites
                .into_iter()
                .map(|(entity, site)| IOp::Havoc { entity, site })
                .collect();
            ops.extend(then);
            IOp::If {
                cond: ICond::Opaque,
                site: self.site.clone(),
                then: ops,
                otherwise: vec![tx],
            }
        }
        /// The catch at each place it may be taken.
        fn block(&self, ops: Vec<IOp>) -> Vec<IOp> {
            let mut out = Vec::with_capacity(ops.len() * 2);
            for op in ops {
                match op {
                    IOp::Throw { .. } => out.extend(self.take()),
                    IOp::Exit(t) => {
                        self.push_place(&mut out, || self.take());
                        out.push(IOp::Exit(t));
                    }
                    IOp::If {
                        cond,
                        site,
                        then,
                        otherwise,
                    } => out.push(IOp::If {
                        cond,
                        site,
                        then: self.block(then),
                        otherwise: self.block(otherwise),
                    }),
                    IOp::ForEach {
                        source,
                        bind,
                        site,
                        body,
                    } => out.push(IOp::ForEach {
                        source,
                        bind,
                        site,
                        body: self.block(body),
                    }),
                    tx @ IOp::Tx { .. } => {
                        if out.last().is_some_and(|op| self.is_place(op)) {
                            out.pop();
                        }
                        out.push(self.rollback(tx, self.take()));
                    }
                    other => {
                        self.push_place(&mut out, || self.take());
                        out.push(other);
                    }
                }
            }
            out
        }
        /// The runs with no exception: each `throw` takes the catch.
        fn throws(&self, ops: Vec<IOp>) -> Vec<IOp> {
            let mut out = Vec::with_capacity(ops.len());
            for op in ops {
                match op {
                    IOp::Throw { .. } => out.extend(self.take()),
                    IOp::If {
                        cond,
                        site,
                        then,
                        otherwise,
                    } => out.push(IOp::If {
                        cond,
                        site,
                        then: self.throws(then),
                        otherwise: self.throws(otherwise),
                    }),
                    IOp::ForEach {
                        source,
                        bind,
                        site,
                        body,
                    } => out.push(IOp::ForEach {
                        source,
                        bind,
                        site,
                        body: self.throws(body),
                    }),
                    other => out.push(other),
                }
            }
            out
        }
        /// The runs an exception cuts short, into `out`: `Exit(after)` at
        /// each place it may come from. One that reaches a `return`,
        /// `break` or `continue` is cut just before it, a run the catch
        /// may take too; the run that leaves there is in `throws`.
        /// `placed`: the last operation of `out` is such a place.
        fn stops(&self, ops: Vec<IOp>, out: &mut Vec<IOp>, mut placed: bool) {
            let stop = || vec![IOp::Exit(self.after)];
            for op in ops {
                match op {
                    IOp::Throw { .. } | IOp::Exit(_) => {
                        out.push(IOp::Exit(self.after));
                        return;
                    }
                    IOp::If {
                        cond: ICond::Caught,
                        site,
                        then,
                        otherwise,
                    } => {
                        // A `try` inside: its cut-short part is the first
                        // operation of its `else`, then its catch. This
                        // catch may be taken just before it.
                        if !placed {
                            out.push(self.place(stop()));
                        }
                        let mut then_out = Vec::new();
                        self.stops(then, &mut then_out, false);
                        let mut rest = otherwise.into_iter();
                        let mut otherwise_out: Vec<IOp> = rest.next().into_iter().collect();
                        self.stops(rest.collect(), &mut otherwise_out, false);
                        out.push(IOp::If {
                            cond: ICond::Caught,
                            site,
                            then: then_out,
                            otherwise: otherwise_out,
                        });
                    }
                    IOp::If {
                        cond,
                        site,
                        then,
                        otherwise,
                    } => {
                        let mut then_out = Vec::new();
                        self.stops(then, &mut then_out, false);
                        let mut otherwise_out = Vec::new();
                        self.stops(otherwise, &mut otherwise_out, false);
                        out.push(IOp::If {
                            cond,
                            site,
                            then: then_out,
                            otherwise: otherwise_out,
                        });
                    }
                    IOp::ForEach {
                        source,
                        bind,
                        site,
                        body,
                    } => {
                        let mut body_out = Vec::new();
                        self.stops(body, &mut body_out, false);
                        out.push(IOp::ForEach {
                            source,
                            bind,
                            site,
                            body: body_out,
                        });
                    }
                    tx @ IOp::Tx { .. } => {
                        // Its rollback takes the place just before it.
                        if placed {
                            out.pop();
                        }
                        out.push(self.rollback(tx, stop()));
                    }
                    other => {
                        if !placed {
                            out.push(self.place(stop()));
                        }
                        out.push(other);
                    }
                }
                placed = false;
            }
        }
    }
    if rollback_kept(&body) {
        return None;
    }
    let router = Router {
        handler,
        site,
        after,
    };
    if !once {
        let mut out = router.block(body);
        if !matches!(out.last(), Some(IOp::Exit(_))) {
            router.push_place(&mut out, || router.take());
        }
        return Some(eliminate_exits(out, after));
    }
    let then = eliminate_exits(router.throws(body.clone()), after);
    // Cut short before anything; so the cut-short part is one operation.
    let mut cut = vec![router.place(vec![IOp::Exit(after)])];
    router.stops(body, &mut cut, true);
    let mut otherwise = eliminate_exits(cut, after);
    debug_assert_eq!(otherwise.len(), 1, "the place before the body may exit");
    otherwise.extend(handler.iter().cloned());
    Some(vec![IOp::If {
        cond: ICond::Caught,
        site: site.clone(),
        then,
        otherwise,
    }])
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

#[cfg(test)]
mod tests {
    use super::*;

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

    fn havoc(entity: usize) -> IOp {
        IOp::Havoc {
            entity,
            site: site(),
        }
    }

    fn tx(body: Vec<IOp>) -> IOp {
        IOp::Tx {
            isolation: Isolation::ReadCommitted,
            wrapper: None,
            site: site(),
            body,
        }
    }

    fn show(ops: &[IOp]) -> String {
        ops.iter()
            .map(|op| match op {
                IOp::Havoc { entity, .. } => format!("h{entity}"),
                IOp::Tx { body, .. } => format!("tx[{}]", show(body)),
                IOp::If {
                    cond: ICond::Caught,
                    then,
                    otherwise,
                    ..
                } => format!("caught[{}][{}]", show(then), show(otherwise)),
                IOp::If {
                    then, otherwise, ..
                } => format!("if[{}][{}]", show(then), show(otherwise)),
                IOp::Throw { .. } => "throw".into(),
                IOp::Exit(t) => format!("exit{t}"),
                IOp::Call { target, .. } => target.clone(),
                _ => "?".into(),
            })
            .collect::<Vec<_>>()
            .join(" ")
    }

    fn routed(body: Vec<IOp>, handler: Vec<IOp>) -> Option<String> {
        route_to_catch(body, &handler, &site(), 99, false).map(|ops| show(&ops))
    }

    fn opaque(then: Vec<IOp>) -> IOp {
        IOp::If {
            cond: ICond::Opaque,
            site: site(),
            then,
            otherwise: Vec::new(),
        }
    }

    /// A throw takes the catch; what ran before it, outside a transaction,
    /// stays. The catch may also be taken before the first statement.
    #[test]
    fn a_throw_takes_the_catch_after_what_ran() {
        assert_eq!(
            routed(vec![havoc(0), IOp::Throw { site: site() }], vec![havoc(1)]).as_deref(),
            Some("if[h1][h0 h1]")
        );
    }

    /// Every statement may throw: the catch may come before or after each,
    /// and the code after the `try` runs after the catch.
    #[test]
    fn the_catch_may_follow_any_statement() {
        assert_eq!(
            routed(vec![havoc(0), havoc(0)], vec![havoc(1)]).as_deref(),
            Some("if[h1][h0 if[h1][h0 if[h1][]]]")
        );
    }

    /// A transaction the exception leaves rolls back: the catch is taken
    /// where it began. What its havocs did through other connections stays.
    /// A throw inside it stays a throw (the run stopping there).
    #[test]
    fn a_transaction_the_catch_leaves_rolls_back() {
        assert_eq!(
            routed(
                vec![tx(vec![havoc(0), IOp::Throw { site: site() }])],
                vec![havoc(1)]
            )
            .as_deref(),
            Some("if[h0 h1][tx[h0 throw] if[h1][]]")
        );
    }

    /// A counted call (or a provider asked) inside the transaction stays
    /// after its rollback, which the catch's path would lose: not modeled.
    #[test]
    fn a_call_in_a_rolled_back_transaction_is_not_modeled() {
        let call = IOp::Call {
            target: "Billing.charge".into(),
            args: Vec::new(),
            site: site(),
        };
        assert_eq!(routed(vec![tx(vec![call])], vec![havoc(1)]), None);
    }

    /// A catch that rethrows ends the run after its own statements.
    #[test]
    fn a_rethrowing_catch_stops_the_run() {
        assert_eq!(
            routed(vec![havoc(0)], vec![havoc(1), IOp::Throw { site: site() }]).as_deref(),
            Some("if[h1 throw][h0 if[h1 throw][]]")
        );
    }
    /// A `return` in the `try` would copy what follows into each place the
    /// catch may be taken (#111): the catch is written once, after the
    /// body cut short, and the runs with no exception keep the `return`.
    #[test]
    fn a_return_in_the_try_writes_the_catch_once() {
        assert_eq!(
            routed(
                vec![havoc(0), opaque(vec![IOp::Exit(7)]), havoc(0)],
                vec![havoc(1)]
            )
            .as_deref(),
            Some("caught[h0 if[exit7][] h0][if[][h0 if[][if[][h0]]] h1]")
        );
    }

    /// So is a `try` inside another (`nested`) and the one around it: the
    /// inner cut-short part is kept, and the outer catch is taken from
    /// inside it before each statement of its body or of its catch.
    #[test]
    fn a_try_inside_a_try_keeps_its_cut_short_part() {
        let inner =
            route_to_catch(vec![havoc(0)], &[havoc(1)], &site(), 98, true).expect("no transaction");
        assert_eq!(show(&inner), "caught[h0][if[][h0] h1]");
        assert_eq!(
            routed(inner, vec![havoc(2)]).as_deref(),
            Some("caught[caught[h0][if[][h0] h1]][if[][caught[if[][h0]][if[][h0] if[][h1]]] h2]")
        );
    }

    /// A throw in the runs with no exception takes the catch there.
    #[test]
    fn a_throw_beside_a_return_takes_the_catch() {
        assert_eq!(
            routed(
                vec![opaque(vec![IOp::Exit(7)]), IOp::Throw { site: site() }],
                vec![havoc(1)]
            )
            .as_deref(),
            Some("caught[if[exit7][] h1][if[][if[][]] h1]")
        );
    }
    type Run = (Vec<String>, Option<String>);

    /// The runs of `ops`, each what it does in order and how it ends
    /// (`None`: it goes on past `ops`); a transaction is one step.
    fn runs(ops: &[IOp]) -> BTreeSet<Run> {
        let mut going: BTreeSet<Run> = BTreeSet::from([(Vec::new(), None)]);
        let mut ended = BTreeSet::new();
        for op in ops {
            let mut next = BTreeSet::new();
            for (done, _) in going {
                match op {
                    IOp::Exit(t) => {
                        ended.insert((done, Some(format!("exit{t}"))));
                    }
                    IOp::Throw { .. } => {
                        ended.insert((done, Some("throw".into())));
                    }
                    IOp::If {
                        then, otherwise, ..
                    } => {
                        for (more, end) in runs(then).into_iter().chain(runs(otherwise)) {
                            let mut all = done.clone();
                            all.extend(more);
                            if end.is_none() {
                                next.insert((all, None));
                            } else {
                                ended.insert((all, end));
                            }
                        }
                    }
                    other => {
                        let mut all = done;
                        all.push(show(std::slice::from_ref(other)));
                        next.insert((all, None));
                    }
                }
            }
            going = next;
        }
        going.extend(ended);
        going
    }

    /// A statement a transaction may hold whose rollback leaves nothing.
    fn lock_key() -> IOp {
        IOp::LockKey {
            key: IKey::Unknown,
            site: site(),
        }
    }

    fn call(target: &str) -> IOp {
        IOp::Call {
            target: target.into(),
            args: Vec::new(),
            site: site(),
        }
    }

    /// The runs of a routed `try` and of what follows it (`t9`).
    fn runs_after(mut routed: Vec<IOp>) -> BTreeSet<Run> {
        routed.push(call("t9"));
        runs(&routed)
    }

    /// `run` is `other` with some of its havocs doing nothing.
    fn within(run: &[String], other: &[String]) -> bool {
        match (run, other) {
            ([], rest) => rest.iter().all(|s| s.starts_with('h')),
            (_, []) => false,
            ([a, run_rest @ ..], [b, other_rest @ ..]) => {
                (a == b && within(run_rest, other_rest))
                    || (b.starts_with('h') && within(run, other_rest))
            }
        }
    }

    /// Each run of `a` is a run of `b`, its havocs aside, and back.
    fn same_runs(a: &BTreeSet<Run>, b: &BTreeSet<Run>) -> Result<(), String> {
        for (from, to) in [(a, b), (b, a)] {
            for (run, end) in from {
                if !to.iter().any(|(r, e)| e == end && within(run, r)) {
                    return Err(format!("{run:?} {end:?} only on one side"));
                }
            }
        }
        Ok(())
    }

    /// Statements `s0`, `s1`, a `return` (`exit7`) under an `if` and
    /// alone, a `throw` under an `if` and alone, a transaction with a
    /// havoc (its rollback keeps it) and one without, and an `if` with a
    /// `return` in a branch.
    fn atoms() -> Vec<IOp> {
        vec![
            call("s0"),
            call("s1"),
            opaque(vec![IOp::Exit(7)]),
            IOp::Exit(7),
            IOp::Throw { site: site() },
            opaque(vec![IOp::Throw { site: site() }]),
            tx(vec![havoc(3)]),
            tx(vec![lock_key()]),
            IOp::If {
                cond: ICond::Opaque,
                site: site(),
                then: vec![call("s4")],
                otherwise: vec![call("s5"), IOp::Exit(7)],
            },
        ]
    }

    /// Every body of up to `len` atoms.
    fn bodies(len: usize) -> Vec<Vec<IOp>> {
        let mut out = Vec::new();
        let mut last = vec![Vec::new()];
        for _ in 0..len {
            let mut longer = Vec::new();
            for body in &last {
                for atom in atoms() {
                    let mut b: Vec<IOp> = body.clone();
                    b.push(atom);
                    longer.push(b);
                }
            }
            out.extend(longer.iter().cloned());
            last = longer;
        }
        out
    }

    fn catches() -> Vec<Vec<IOp>> {
        vec![
            vec![call("c8")],
            Vec::new(),
            vec![call("c8"), opaque(vec![IOp::Exit(6)])],
            vec![call("c8"), IOp::Throw { site: site() }],
        ]
    }

    /// The catch written once has the runs of the catch at each place
    /// (#108), what follows the `try` included.
    #[test]
    fn both_ways_have_the_same_runs() {
        for body in bodies(3) {
            for handler in catches() {
                let each = route(body.clone(), &handler, &site(), 99, false).expect("each");
                let once = route(body.clone(), &handler, &site(), 99, true).expect("once");
                if let Err(e) = same_runs(&runs_after(each), &runs_after(once)) {
                    panic!("body {} catch {}: {e}", show(&body), show(&handler));
                }
            }
        }
    }

    /// So with a `try` inside: both written once (its cut-short part kept)
    /// has the runs of both with the catch at each place.
    #[test]
    fn a_try_inside_has_the_same_runs() {
        for inner in bodies(2) {
            for handler in catches() {
                for (before, after) in [(vec![], vec![]), (vec![call("s0")], vec![call("s1")])] {
                    let outer = |once: bool| {
                        let inside =
                            route(inner.clone(), &handler, &site(), 98, once).expect("inner");
                        let mut body = before.clone();
                        body.extend(inside);
                        body.extend(after.clone());
                        route(body, &[call("c2")], &site(), 99, once).expect("outer")
                    };
                    if let Err(e) = same_runs(&runs_after(outer(false)), &runs_after(outer(true))) {
                        panic!("inner {} catch {}: {e}", show(&inner), show(&handler));
                    }
                }
            }
        }
    }
}
