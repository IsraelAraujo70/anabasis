//! The extractor's own operation tree. It is the IR before clean-up: binds
//! are ids, names are structured, early exits are still there, and nothing
//! has been pruned yet. `finalize` turns it into `ir::Op`.

use std::collections::{BTreeSet, HashSet};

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
        /// Bind for the created row when returned from a singular `create`.
        bind: Option<BindId>,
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
    /// With `fields`, a write summary: only these fields of rows that
    /// exist (`ir::Op::Havoc`).
    Havoc {
        entity: usize,
        fields: Option<Vec<String>>,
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
    /// body with this id, or the `Block` with this label. Eliminated before
    /// the IR is emitted, but for the ones a block takes.
    Exit(ExitId),
    /// `body`, where `Exit(label)` goes on after the block: a join the
    /// tree could only write by copying what follows into each way that
    /// gets there (`eliminate_exits`, `route_to_catch`). Never around an
    /// exit from inside a loop or a transaction.
    /// `catch_body`: true when emitted as the inner `try`-body block of
    /// `route_to_catch(..., Some(catch))`, where every throwable point inside
    /// already exits to `label`. An enclosing `try` routes exceptions out of
    /// it via a catch point immediately after this block instead of
    /// duplicating catch points at every inner statement.
    /// `site`: where the code that joins is (the function, the `try`, the
    /// loop, the labeled block), which its `leave`s report too.
    Block {
        label: ExitId,
        catch_body: bool,
        site: Site,
        body: Vec<IOp>,
    },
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
            IOp::Block { label, body, .. } => *label != target && block_may_exit(body, target),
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
            IOp::Block { label, body, .. } if op.may_exit(target) => {
                return !block_may_exit(body, *label) && block_leaves(body, target);
            }
            _ => {}
        }
    }
    false
}

/// Maximum number of sequential tail-absorbing exit branches `copy_tails` may
/// nest before `eliminate_exits` emits a flat `Block(target)` (#192).
const MAX_COPY_TAIL_DEPTH: usize = 8;

/// Maximum catch sites and catch-handler ops for the inline (`once == false`)
/// `route_to_catch` form (#192, #117); larger `try/catch` blocks write the
/// handler once in a `Block` so handler size and nesting depth stay `O(1)`.
const MAX_INLINE_CATCH_PLACES: usize = 5;
const MAX_INLINE_HANDLER_OPS: usize = 2;

/// Restructures `block` so that no `Exit(target)` is left: whatever follows
/// a branch that may exit moves into the branches that do not. When that
/// would copy it into two branches, it would be copied again for each such
/// branch after them, the IR growing as the product (#115); and when a long
/// sequence of single-exit guards (`if (c) return;`) would nest the tail past
/// `MAX_COPY_TAIL_DEPTH`, pretty-printed IR and recursive passes grow as
/// `O(N^2)` (#192): the block is `Block(target)` then, its exits leaving it,
/// written once.
/// `site`: where the code `target` leaves is.
pub fn eliminate_exits(block: Vec<IOp>, target: ExitId, site: &Site) -> Vec<IOp> {
    if needs_block(&[&block], target, 0) {
        return vec![IOp::Block {
            label: target,
            catch_body: false,
            site: site.clone(),
            body: lift_loop_exits(block, target),
        }];
    }
    copy_tails(block, target)
}

/// Whether `copy_tails` on the concatenation of `parts` would copy what
/// follows a branch into both of its sides, nest tail-absorbing branches past
/// `MAX_COPY_TAIL_DEPTH`, or meet a block it may leave through (whose exits
/// it could not move).
fn needs_block(parts: &[&[IOp]], target: ExitId, depth: usize) -> bool {
    for (i, part) in parts.iter().enumerate() {
        for (j, op) in part.iter().enumerate() {
            match op {
                IOp::Exit(t) if *t == target => return false,
                IOp::Throw { .. } => return false,
                IOp::Block { .. } if op.may_exit(target) => return true,
                IOp::ForEach { .. } if op.may_exit(target) => {
                    let mut tail: Vec<&[IOp]> = vec![&part[j + 1..]];
                    tail.extend(&parts[i + 1..]);
                    let follows = tail.iter().any(|p| !p.is_empty());
                    if follows {
                        if depth >= MAX_COPY_TAIL_DEPTH {
                            return true;
                        }
                        return needs_block(&tail, target, depth + 1);
                    }
                    return false;
                }
                IOp::If {
                    then, otherwise, ..
                } if op.may_exit(target) => {
                    let mut tail: Vec<&[IOp]> = vec![&part[j + 1..]];
                    tail.extend(&parts[i + 1..]);
                    let follows = tail.iter().any(|p| !p.is_empty());
                    let side = |branch: &[IOp]| {
                        if block_leaves(branch, target) {
                            (false, needs_block(&[branch], target, depth))
                        } else if follows {
                            if depth >= MAX_COPY_TAIL_DEPTH {
                                (true, true)
                            } else {
                                let mut all = vec![branch];
                                all.extend(tail.iter().copied());
                                (true, needs_block(&all, target, depth + 1))
                            }
                        } else {
                            (false, needs_block(&[branch], target, depth))
                        }
                    };
                    let (then_gets, then_copies) = side(then);
                    let (otherwise_gets, otherwise_copies) = side(otherwise);
                    return (then_gets && otherwise_gets) || then_copies || otherwise_copies;
                }
                _ => {}
            }
        }
    }
    false
}

/// Inside `Block(target)`: an exit from a loop body ends the iteration and
/// the loop may stop after any iteration, so the block is left from just
/// after the loop (the runs `copy_tails` gives it), never from inside.
pub fn lift_loop_exits(ops: Vec<IOp>, target: ExitId) -> Vec<IOp> {
    let mut out = Vec::with_capacity(ops.len());
    for op in ops {
        match op {
            IOp::ForEach {
                source,
                bind,
                site,
                body,
            } if block_may_exit(&body, target) => {
                out.push(IOp::ForEach {
                    source,
                    bind,
                    body: eliminate_exits(body, target, &site),
                    site: site.clone(),
                });
                out.push(IOp::If {
                    cond: ICond::Opaque,
                    site,
                    then: vec![IOp::Exit(target)],
                    otherwise: Vec::new(),
                });
            }
            IOp::If {
                cond,
                site,
                then,
                otherwise,
            } => out.push(IOp::If {
                cond,
                site,
                then: lift_loop_exits(then, target),
                otherwise: lift_loop_exits(otherwise, target),
            }),
            IOp::Block {
                label,
                catch_body,
                site,
                body,
            } => out.push(IOp::Block {
                label,
                catch_body,
                site,
                body: lift_loop_exits(body, target),
            }),
            other => out.push(other),
        }
    }
    out
}

/// `eliminate_exits` by copying, where no branch gets the tail twice.
fn copy_tails(block: Vec<IOp>, target: ExitId) -> Vec<IOp> {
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
                    then: copy_tails(then, target),
                    otherwise: copy_tails(otherwise, target),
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
                let tail = copy_tails(rest.collect(), target);
                let loop_site = site.clone();
                out.push(IOp::ForEach {
                    source,
                    bind,
                    body: eliminate_exits(body, target, &site),
                    site,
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
        IOp::ForEach { body, .. } | IOp::Tx { body, .. } | IOp::Block { body, .. } => {
            has_havoc(body)
        }
        _ => false,
    })
}

/// The body of a `try` whose catch is taken from wherever an exception can
/// leave it, with the catch's operations `handler` at each such place and
/// what follows the `try` after them (corpus case `99-order-consumer-catch`).
///
/// An exception can come from any statement (one that fails does nothing,
/// as if it came just before it) or from code between statements (including
/// before a leading `if`, loop, or block), so the catch may be taken before
/// the body's first operation, before each statement, before each `return`,
/// `break` or `continue`, and at the end; a `throw` always takes it. Outside a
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
/// Two ways to write it, with the same runs. Each place the catch may be
/// taken goes on to what follows the `try`. With no `return`, `break` or
/// `continue` in the `try` or its catch, no `try` around this one
/// (`nested`) and no block inside it (another `try`, a call whose exits
/// took one), that code stays once after the `try`, and the catch is
/// copied to each place (corpus case 99). Otherwise copying would multiply
/// (#111, #115), so the body and the catch are written once:
/// `Block(after) [Block(catch) [the body, each place leaving to the catch;
/// leave to after]; the catch]`. A `try` inside this one written so hands
/// its exceptions to its own catch; this catch is taken from inside it
/// before any statement of its body or of its catch, the same runs as its
/// own catch throwing at once.
pub fn route_to_catch(
    body: Vec<IOp>,
    handler: &[IOp],
    site: &Site,
    after: ExitId,
    catch: ExitId,
    nested: bool,
) -> Option<Vec<IOp>> {
    /// Whether `ops` has a `return`, `break` or `continue`, or a block,
    /// outside transactions.
    fn exits_or_blocks(ops: &[IOp]) -> bool {
        ops.iter().any(|op| match op {
            IOp::Exit(_) | IOp::Block { .. } => true,
            IOp::If {
                then, otherwise, ..
            } => exits_or_blocks(then) || exits_or_blocks(otherwise),
            IOp::ForEach { body, .. } => exits_or_blocks(body),
            _ => false,
        })
    }
    fn op_count(ops: &[IOp]) -> usize {
        ops.iter()
            .map(|op| {
                1 + match op {
                    IOp::If {
                        then, otherwise, ..
                    } => op_count(then) + op_count(otherwise),
                    IOp::ForEach { body, .. } | IOp::Tx { body, .. } | IOp::Block { body, .. } => {
                        op_count(body)
                    }
                    _ => 0,
                }
            })
            .sum()
    }
    /// Upper-bound count of catch places `Router::body` will emit for `ops`,
    /// short-circuiting past `limit`. Contiguous same-site distinct-entity
    /// `Havoc` ops count as a single place, matching `Router::block`.
    fn exceeds_inline_places(ops: &[IOp], limit: usize) -> bool {
        fn count(ops: &[IOp], places: &mut usize, limit: usize) -> bool {
            let mut havoc_group: Option<(&Site, HashSet<usize>)> = None;
            for op in ops {
                match op {
                    IOp::Havoc { entity, site, .. } => {
                        let same_group = match &mut havoc_group {
                            Some((gsite, seen)) if gsite.at == site.at && gsite.via == site.via => {
                                seen.insert(*entity)
                            }
                            _ => false,
                        };
                        if !same_group {
                            *places += 1;
                            if *places > limit {
                                return true;
                            }
                            let mut seen = HashSet::new();
                            seen.insert(*entity);
                            havoc_group = Some((site, seen));
                        }
                    }
                    IOp::If {
                        then, otherwise, ..
                    } => {
                        havoc_group = None;
                        if count(then, places, limit) || count(otherwise, places, limit) {
                            return true;
                        }
                    }
                    IOp::ForEach { body, .. } | IOp::Block { body, .. } => {
                        havoc_group = None;
                        if count(body, places, limit) {
                            return true;
                        }
                    }
                    IOp::Exit(_) => {
                        havoc_group = None;
                    }
                    IOp::Tx { body, .. } => {
                        havoc_group = None;
                        *places += if has_havoc(body) { 2 } else { 1 };
                        if *places > limit {
                            return true;
                        }
                    }
                    _ => {
                        havoc_group = None;
                        *places += 1;
                        if *places > limit {
                            return true;
                        }
                    }
                }
            }
            false
        }
        let mut places = usize::from(matches!(
            ops.first(),
            Some(IOp::If { .. } | IOp::ForEach { .. } | IOp::Block { .. })
        ));
        if places > limit || count(ops, &mut places, limit) {
            return true;
        }
        // Account for the trailing catch place when `body` does not end with
        // an unconditional `throw` or `exit`.
        if !matches!(ops.last(), Some(IOp::Throw { .. } | IOp::Exit(_))) {
            places += 1;
        }
        places > limit
    }
    let once = nested
        || exits_or_blocks(&body)
        || exits_or_blocks(handler)
        || op_count(handler) > MAX_INLINE_HANDLER_OPS
        || exceeds_inline_places(&body, MAX_INLINE_CATCH_PLACES);
    route(body, handler, site, after, once.then_some(catch))
}

/// `route_to_catch` with the catch at each place it may be taken, or
/// (`catch` given) written once.
fn route(
    body: Vec<IOp>,
    handler: &[IOp],
    site: &Site,
    after: ExitId,
    catch: Option<ExitId>,
) -> Option<Vec<IOp>> {
    fn keeps_after_rollback(ops: &[IOp]) -> bool {
        ops.iter().any(|op| match op {
            IOp::Ask { .. } | IOp::Call { .. } => true,
            IOp::If {
                then, otherwise, ..
            } => keeps_after_rollback(then) || keeps_after_rollback(otherwise),
            IOp::ForEach { body, .. } | IOp::Tx { body, .. } | IOp::Block { body, .. } => {
                keeps_after_rollback(body)
            }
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
            IOp::Block {
                catch_body: true, ..
            } => false,
            IOp::ForEach { body, .. } | IOp::Block { body, .. } => rollback_kept(body),
            IOp::Tx { body, .. } => keeps_after_rollback(body),
            _ => false,
        })
    }
    /// One havoc per entity, at the first place: of every field when one
    /// of them is, else of the fields the summaries name.
    fn havocked(ops: &[IOp], out: &mut BTreeSet<usize>, sites: &mut Vec<IOp>) {
        for op in ops {
            match op {
                IOp::Havoc { entity, fields, .. } => {
                    if out.insert(*entity) {
                        sites.push(op.clone());
                    } else if let Some(IOp::Havoc { fields: seen, .. }) = sites
                        .iter_mut()
                        .find(|h| matches!(h, IOp::Havoc { entity: e, .. } if e == entity))
                    {
                        *seen = match (seen.take(), fields) {
                            (Some(mut a), Some(b)) => {
                                a.extend(
                                    b.iter()
                                        .filter(|f| !a.contains(f))
                                        .cloned()
                                        .collect::<Vec<_>>(),
                                );
                                a.sort();
                                Some(a)
                            }
                            _ => None,
                        };
                    }
                }
                IOp::If {
                    then, otherwise, ..
                } => {
                    havocked(then, out, sites);
                    havocked(otherwise, out, sites);
                }
                IOp::ForEach { body, .. } | IOp::Tx { body, .. } | IOp::Block { body, .. } => {
                    havocked(body, out, sites)
                }
                _ => {}
            }
        }
    }
    struct Router<'h> {
        /// The catch's operations, copied to each place; empty when it is
        /// written once.
        handler: &'h [IOp],
        site: &'h Site,
        /// Where a place goes after them: what follows the `try`, or the
        /// catch written once.
        to: ExitId,
    }
    impl Router<'_> {
        /// The catch (copied, or left to), then what follows it.
        fn take(&self) -> Vec<IOp> {
            let mut ops = self.handler.to_vec();
            ops.push(IOp::Exit(self.to));
            ops
        }
        /// One of the places `push_place` writes (at the catch's site, its
        /// length), never an `if` of the code that happens to end the same.
        fn is_place(&self, op: &IOp) -> bool {
            matches!(op, IOp::If { cond: ICond::Opaque, site, then, otherwise }
                if otherwise.is_empty()
                    && site.at == self.site.at
                    && site.via == self.site.via
                    && then.len() == self.handler.len() + 1
                    && matches!(then.last(), Some(IOp::Exit(t)) if *t == self.to))
        }
        /// A plain-rollback transaction (`rollback` with no havocs): its
        /// `then` branch is `self.take()` on an opaque condition, so it
        /// already provides a catch place before the transaction.
        fn is_plain_rollback(&self, op: &IOp) -> bool {
            matches!(op, IOp::If { cond: ICond::Opaque, site, then, otherwise }
                if site.at == self.site.at
                    && site.via == self.site.via
                    && then.len() == self.handler.len() + 1
                    && matches!(then.last(), Some(IOp::Exit(t)) if *t == self.to)
                    && matches!(otherwise.as_slice(), [IOp::Tx { .. }]))
        }
        /// `if opaque [take]` before `op`, unless it may be just before
        /// already: a place the catch may be taken.
        fn push_place(&self, out: &mut Vec<IOp>) {
            if !out.last().is_some_and(|op| self.is_place(op)) {
                out.push(IOp::If {
                    cond: ICond::Opaque,
                    site: self.site.clone(),
                    then: self.take(),
                    otherwise: Vec::new(),
                });
            }
        }
        /// A transaction the catch leaves: `if opaque [its havocs; take]
        /// else [the transaction]`. Returns `(op, true)` when the transaction
        /// has no havocs (so its `then` branch is identical to `push_place`
        /// and can replace an immediately preceding catch place).
        fn rollback(&self, tx: IOp) -> (IOp, bool) {
            let IOp::Tx { body, .. } = &tx else {
                unreachable!("called on a transaction");
            };
            let mut entities = BTreeSet::new();
            let mut sites = Vec::new();
            havocked(body, &mut entities, &mut sites);
            let plain = sites.is_empty();
            let mut ops = sites;
            ops.extend(self.take());
            (
                IOp::If {
                    cond: ICond::Opaque,
                    site: self.site.clone(),
                    then: ops,
                    otherwise: vec![tx],
                },
                plain,
            )
        }
        /// The catch at each place it may be taken. `inner`: the labels of
        /// the blocks around `ops` inside the `try`, whose exits stay in it.
        fn block(&self, ops: Vec<IOp>, inner: &[ExitId]) -> Vec<IOp> {
            let mut out = Vec::with_capacity(ops.len() * 2);
            // Active contiguous same-site distinct-entity `Havoc` run (emitted
            // by one `havoc_all` or `emit_summary` statement): one catch place
            // before the run and one after it cover throwing before or after
            // the statement without inserting `O(entities)` catch checks.
            let mut havoc_group: Option<(Site, HashSet<usize>)> = None;
            for op in ops {
                match op {
                    IOp::Throw { .. } => {
                        havoc_group = None;
                        out.extend(self.take());
                    }
                    IOp::Exit(t) => {
                        havoc_group = None;
                        if !inner.contains(&t) {
                            self.push_place(&mut out);
                        }
                        out.push(IOp::Exit(t));
                    }
                    IOp::If {
                        cond,
                        site,
                        then,
                        otherwise,
                    } => {
                        havoc_group = None;
                        out.push(IOp::If {
                            cond,
                            site,
                            then: self.block(then, inner),
                            otherwise: self.block(otherwise, inner),
                        });
                    }
                    IOp::ForEach {
                        source,
                        bind,
                        site,
                        body,
                    } => {
                        havoc_group = None;
                        out.push(IOp::ForEach {
                            source,
                            bind,
                            site,
                            body: self.block(body, inner),
                        });
                    }
                    IOp::Block {
                        label,
                        catch_body: true,
                        site,
                        body,
                    } => {
                        havoc_group = None;
                        out.push(IOp::Block {
                            label,
                            catch_body: true,
                            site,
                            body,
                        });
                        // Every throwable point inside `body` already exits to
                        // `label`, landing right here (at the inner catch's
                        // entry). One catch point here covers throwing from any
                        // inner statement directly to this enclosing catch
                        // without duplicating `O(depth)` places or rollbacks.
                        self.push_place(&mut out);
                    }
                    IOp::Block {
                        label,
                        catch_body: false,
                        site,
                        body,
                    } => {
                        havoc_group = None;
                        let mut around = inner.to_vec();
                        around.push(label);
                        out.push(IOp::Block {
                            label,
                            catch_body: false,
                            site,
                            body: self.block(body, &around),
                        });
                    }
                    tx @ IOp::Tx { .. } => {
                        havoc_group = None;
                        let (rolled, plain_rollback) = self.rollback(tx);
                        // Keep or insert a preceding catch place when rollback
                        // runs havocs (e.g. `CountHavoc` halts without a skip
                        // edge), so throwing before the transaction still
                        // reaches the catch without running its havocs
                        // (#192 R1, #117).
                        if plain_rollback {
                            if out.last().is_some_and(|op| self.is_place(op)) {
                                out.pop();
                            }
                        } else {
                            self.push_place(&mut out);
                        }
                        out.push(rolled);
                    }
                    IOp::Havoc {
                        entity,
                        fields,
                        site,
                    } => {
                        let same_group = match &mut havoc_group {
                            Some((gsite, seen)) if gsite.at == site.at && gsite.via == site.via => {
                                seen.insert(entity)
                            }
                            _ => false,
                        };
                        if !same_group {
                            self.push_place(&mut out);
                            let mut seen = HashSet::new();
                            seen.insert(entity);
                            havoc_group = Some((site.clone(), seen));
                        }
                        out.push(IOp::Havoc {
                            entity,
                            fields,
                            site,
                        });
                    }
                    other => {
                        havoc_group = None;
                        self.push_place(&mut out);
                        out.push(other);
                    }
                }
            }
            out
        }
        /// `block` on the whole body: the catch may be taken before anything
        /// (a leading `if`, loop, or block included) and at the end too (#117).
        fn body(&self, ops: Vec<IOp>) -> Vec<IOp> {
            let starts_with_throw = matches!(ops.first(), Some(IOp::Throw { .. }));
            let mut out = self.block(ops, &[]);
            if !starts_with_throw
                && !out
                    .first()
                    .is_some_and(|op| self.is_place(op) || self.is_plain_rollback(op))
            {
                let mut first = Vec::new();
                self.push_place(&mut first);
                out.splice(0..0, first);
            }
            if !matches!(out.last(), Some(IOp::Exit(_))) {
                self.push_place(&mut out);
            }
            out
        }
    }
    if rollback_kept(&body) {
        return None;
    }
    let Some(catch) = catch else {
        let router = Router {
            handler,
            site,
            to: after,
        };
        return Some(eliminate_exits(router.body(body), after, site));
    };
    let router = Router {
        handler: &[],
        site,
        to: catch,
    };
    let mut cut = router.body(body);
    if !matches!(cut.last(), Some(IOp::Exit(_))) {
        cut.push(IOp::Exit(after));
    }
    let mut ops = vec![IOp::Block {
        label: catch,
        catch_body: true,
        site: site.clone(),
        body: lift_loop_exits(cut, catch),
    }];
    ops.extend(handler.iter().cloned());
    Some(vec![IOp::Block {
        label: after,
        catch_body: false,
        site: site.clone(),
        body: ops,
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
            fields: None,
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
                IOp::Block { label, body, .. } => format!("block{label}[{}]", show(body)),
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
        route_to_catch(body, &handler, &site(), 99, 97, false).map(|ops| show(&ops))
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
    /// where it began, either before entering the transaction (without its
    /// havocs) or after rolling it back (keeping what its havocs did through
    /// other connections). A throw inside it stays a throw (the run stopping
    /// there).
    #[test]
    fn a_transaction_the_catch_leaves_rolls_back() {
        assert_eq!(
            routed(
                vec![tx(vec![havoc(0), IOp::Throw { site: site() }])],
                vec![havoc(1)]
            )
            .as_deref(),
            Some("if[h1][if[h0 h1][tx[h0 throw] if[h1][]]]")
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
    /// catch may be taken (#111): the body and the catch are written once,
    /// each place leaving the body for the catch, the end of the body
    /// leaving past it.
    #[test]
    fn a_return_in_the_try_writes_the_catch_once() {
        assert_eq!(
            routed(
                vec![havoc(0), opaque(vec![IOp::Exit(7)]), havoc(0)],
                vec![havoc(1)]
            )
            .as_deref(),
            Some(
                "block99[block97[if[exit97][] h0 if[if[exit97][] exit7][] if[exit97][] h0 \
                 if[exit97][] exit99] h1]"
            )
        );
    }

    /// So is a `try` inside another (`nested`) and the one around it: the
    /// outer catch is taken from inside the inner `try` before each
    /// statement of its body or of its catch, and an exit to the inner
    /// catch or past it stays inside.
    #[test]
    fn a_try_inside_a_try_takes_the_outer_catch_inside_it() {
        let inner = route_to_catch(vec![havoc(0)], &[havoc(1)], &site(), 98, 96, true)
            .expect("no transaction");
        assert_eq!(
            show(&inner),
            "block98[block96[if[exit96][] h0 if[exit96][] exit98] h1]"
        );
        assert_eq!(
            routed(inner, vec![havoc(2)]).as_deref(),
            Some(
                "block99[block97[if[exit97][] block98[block96[if[exit96][] h0 \
                 if[exit96][] exit98] if[exit97][] h1] if[exit97][] exit99] h2]"
            )
        );
    }

    /// A throw in the runs with no exception takes the catch there. The
    /// catch may also be taken before the test the body starts with: what
    /// the test narrows does not hold in the catch then.
    #[test]
    fn a_throw_beside_a_return_takes_the_catch() {
        assert_eq!(
            routed(
                vec![opaque(vec![IOp::Exit(7)]), IOp::Throw { site: site() }],
                vec![havoc(1)]
            )
            .as_deref(),
            Some("block99[block97[if[exit97][] if[if[exit97][] exit7][] exit97] h1]")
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
                    IOp::Block { label, body, .. } => {
                        let leave = Some(format!("exit{label}"));
                        for (more, end) in runs(body) {
                            let mut all = done.clone();
                            all.extend(more);
                            if end.is_none() || end == leave {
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
                let each = route(body.clone(), &handler, &site(), 99, None).expect("each");
                let once = route(body.clone(), &handler, &site(), 99, Some(97)).expect("once");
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
                            route(inner.clone(), &handler, &site(), 98, once.then_some(96))
                                .expect("inner");
                        let mut body = before.clone();
                        body.extend(inside);
                        body.extend(after.clone());
                        route(body, &[call("c2")], &site(), 99, once.then_some(97)).expect("outer")
                    };
                    if let Err(e) = same_runs(&runs_after(outer(false)), &runs_after(outer(true))) {
                        panic!("inner {} catch {}: {e}", show(&inner), show(&handler));
                    }
                }
            }
        }
    }

    /// Leaving a block is the same runs as copying what follows into each
    /// branch that gets there (#115), on every body of up to 3 atoms with
    /// something after it.
    #[test]
    fn a_block_has_the_runs_of_copying() {
        for mut body in bodies(3) {
            body.push(call("t9"));
            let copied = runs(&copy_tails(body.clone(), 7));
            let block = runs(&eliminate_exits(body.clone(), 7, &site()));
            assert_eq!(copied, block, "body {}", show(&body));
        }
    }

    fn size(ops: &[IOp]) -> usize {
        ops.iter()
            .map(|op| {
                1 + match op {
                    IOp::If {
                        then, otherwise, ..
                    } => size(then) + size(otherwise),
                    IOp::ForEach { body, .. } | IOp::Tx { body, .. } | IOp::Block { body, .. } => {
                        size(body)
                    }
                    _ => 0,
                }
            })
            .sum()
    }

    /// A function of `tries` `try` blocks one after another, each with
    /// `throws` statements, a `return` among them, and `inside` in the
    /// middle of each (a call inlined there), its exits eliminated as
    /// the interpreter does at the end of the function.
    fn function(tries: usize, throws: usize, inside: &[IOp], ids: &mut ExitId) -> Vec<IOp> {
        let frame = *ids;
        *ids += 1;
        let mut body = Vec::new();
        for _ in 0..tries {
            let mut block: Vec<IOp> = (0..throws).map(|_| havoc(0)).collect();
            block.insert(throws / 2, opaque(vec![IOp::Exit(frame)]));
            block.splice(throws / 2..throws / 2, inside.iter().cloned());
            let (after, catch) = (*ids, *ids + 1);
            *ids += 2;
            body.extend(route_to_catch(block, &[havoc(1)], &site(), after, catch, false).unwrap());
            body.push(havoc(0));
        }
        let ops = eliminate_exits(body, frame, &site());
        assert!(well_formed(&ops, &[], usize::MAX), "{}", show(&ops));
        ops
    }

    /// The IR of `try` blocks with a `return` grows linearly with their
    /// throw points: one after another, and from a callee inlined in each
    /// (#115). Copying grew as the product of each `try`'s ways out.
    #[test]
    fn tries_with_a_return_grow_linearly() {
        let mut ids = 1000;
        let unit = size(&function(1, 6, &[], &mut ids));
        for tries in [2, 4, 8, 16] {
            let ops = function(tries, 6, &[], &mut ids);
            assert!(
                size(&ops) <= unit * tries + 4,
                "{tries} tries in a row: {} ops, one is {unit}",
                size(&ops)
            );
        }
        // A callee of `tries` such blocks inlined in the middle of each of
        // a caller's `tries` blocks: the product of the throw points, not
        // more.
        let callee = function(3, 6, &[], &mut ids);
        for tries in [1, 2, 4, 8] {
            let ops = function(tries, 6, &callee, &mut ids);
            assert!(
                size(&ops) <= tries * (unit + 2 * size(&callee)) + 4,
                "{tries} tries around a callee of {}: {} ops",
                size(&callee),
                size(&ops)
            );
        }
    }

    /// So with a `try` nested in a `try`, `depth` deep, each with a
    /// `return`: the size grows with the depth times the throw points.
    #[test]
    fn nested_tries_grow_linearly() {
        let nest = |depth: usize, ids: &mut ExitId| {
            let frame = *ids;
            *ids += 1;
            let mut body = vec![havoc(0), opaque(vec![IOp::Exit(frame)]), havoc(0)];
            for _ in 0..depth {
                let (after, catch) = (*ids, *ids + 1);
                *ids += 2;
                let mut block = vec![havoc(0), opaque(vec![IOp::Exit(frame)])];
                block.extend(body);
                block.push(havoc(0));
                body = route_to_catch(block, &[havoc(1)], &site(), after, catch, true).unwrap();
            }
            eliminate_exits(body, frame, &site())
        };
        let mut ids = 1000;
        for depth in [1, 2, 4, 8, 16] {
            let ops = nest(depth, &mut ids);
            // Each level adds its own statements and one place per
            // statement for each level around it.
            assert!(
                size(&ops) <= 12 * (depth + 1) * (depth + 1),
                "depth {depth}: {} ops",
                size(&ops)
            );
        }
    }

    /// Whether every exit in `ops` is inside a block of its label, and none
    /// leaves a loop for a block around the loop. `open`: the labels of
    /// the blocks around `ops`, innermost last; `in_loop`: how many of them
    /// are inside the innermost loop around `ops`, counted from the end.
    fn well_formed(ops: &[IOp], open: &[ExitId], in_loop: usize) -> bool {
        ops.iter().all(|op| match op {
            IOp::Exit(t) => open
                .iter()
                .rposition(|l| l == t)
                .is_some_and(|i| i >= open.len() - in_loop.min(open.len())),
            IOp::If {
                then, otherwise, ..
            } => well_formed(then, open, in_loop) && well_formed(otherwise, open, in_loop),
            IOp::ForEach { body, .. } => well_formed(body, open, 0),
            IOp::Block { label, body, .. } => {
                let mut inner = open.to_vec();
                inner.push(*label);
                well_formed(body, &inner, in_loop.saturating_add(1))
            }
            _ => true,
        })
    }

    /// `if (c) { s; if (d) return; s } else { s }; s`, `n` times in a row:
    /// both sides of each `if` go on, so copying wrote what follows twice
    /// per `if`, 2^n in all.
    #[test]
    fn branches_that_both_go_on_grow_linearly() {
        let body = |n: usize| -> Vec<IOp> {
            (0..n)
                .flat_map(|_| {
                    [
                        IOp::If {
                            cond: ICond::Opaque,
                            site: site(),
                            then: vec![call("s0"), opaque(vec![IOp::Exit(7)]), call("s1")],
                            otherwise: vec![call("s2")],
                        },
                        call("s3"),
                    ]
                })
                .collect()
        };
        for n in [1, 2, 4, 8, 16] {
            let ops = eliminate_exits(body(n), 7, &site());
            assert!(
                well_formed(&ops, &[], usize::MAX),
                "n = {n}: {}",
                show(&ops)
            );
            assert!(size(&ops) <= 8 * n + 1, "n = {n}: {} ops", size(&ops));
        }
    }

    /// An exit from inside a loop ends the iteration; the block is left
    /// from after the loop, never from inside it (the model's loops have
    /// one way out). Both for a `return` and for a catch taken inside.
    #[test]
    fn a_block_is_never_left_from_inside_a_loop() {
        let lp = |body: Vec<IOp>| IOp::ForEach {
            source: None,
            bind: 0,
            site: site(),
            body,
        };
        let body = vec![
            lp(vec![call("s0"), opaque(vec![IOp::Exit(7)]), call("s1")]),
            IOp::If {
                cond: ICond::Opaque,
                site: site(),
                then: vec![opaque(vec![IOp::Exit(7)]), call("s2")],
                otherwise: vec![call("s3")],
            },
            call("s4"),
        ];
        let ops = eliminate_exits(body.clone(), 7, &site());
        assert!(matches!(ops[..], [IOp::Block { .. }]), "{}", show(&ops));
        assert!(well_formed(&ops, &[], usize::MAX), "{}", show(&ops));
        let routed = route_to_catch(body, &[havoc(1)], &site(), 99, 97, false).unwrap();
        let ops = eliminate_exits(routed, 7, &site());
        assert!(well_formed(&ops, &[], usize::MAX), "{}", show(&ops));
    }

    /// An `if` of the code that ends in a `throw`, just before a
    /// transaction, stays: only a place the router wrote gives way to the
    /// transaction's rollback. In both forms.
    #[test]
    fn a_throwing_branch_before_a_transaction_stays() {
        for tail in [vec![], vec![opaque(vec![IOp::Exit(7)])]] {
            let mut body = vec![
                opaque(vec![call("s0"), IOp::Throw { site: site() }]),
                tx(vec![lock_key()]),
            ];
            body.extend(tail);
            let routed = routed(body, vec![havoc(1)]).unwrap();
            assert!(routed.contains("s0"), "{routed}");
        }
    }

    /// Round 1 soundness regression (#192 R1 #1):
    /// When an inner `try` (`Block { catch_body: true }`) is followed by an
    /// inner `catch` starting with a `Tx` whose rollback contains a `Havoc`,
    /// the outer `Router::block` must keep the catch place right after
    /// `Block { catch_body: true }` (never popping it when `!plain_rollback`)
    /// so throwing mid-inner-`try` can still reach the outer `catch` directly
    /// without executing the inner `Tx`'s havoc (which for `CountHavoc` halts
    /// without a skip edge).
    #[test]
    fn nested_try_with_inner_catch_havoc_tx_reaches_outer_catch_without_tx_havoc() {
        let inner = route_to_catch(
            vec![call("s1"), IOp::Throw { site: site() }],
            &[tx(vec![havoc(2)]), call("s2")],
            &site(),
            10,
            11,
            true,
        )
        .unwrap();
        let outer = route_to_catch(inner, &[call("outer")], &site(), 20, 21, false).unwrap();
        let got = runs(&outer);
        assert!(
            got.contains(&(vec!["s1".into(), "outer".into()], None)),
            "outer catch must be directly reachable after s1 without executing inner Tx havoc; got runs: {got:?}"
        );
    }

    /// Issue #117: in both the plain form and the `once` form, a leading `if`
    /// testing a status must have a catch place BEFORE the `if` so throwing
    /// before the test reaches the catch without inheriting the test's guard.
    #[test]
    fn a_leading_status_if_has_a_catch_place_before_it_in_both_forms() {
        let status_if = IOp::If {
            cond: ICond::Status {
                bind: 0,
                negated: false,
                states: vec!["DONE".into()],
            },
            site: site(),
            then: vec![IOp::Throw { site: site() }],
            otherwise: vec![call("done")],
        };
        let plain = route(vec![status_if.clone()], &[call("fail")], &site(), 99, None).unwrap();
        assert_eq!(
            show(&plain),
            "if[fail][if[fail][if[fail][done if[fail][]]]]"
        );
        // First op is an opaque branch running `fail` before the status `if`.
        assert!(
            matches!(
                &plain[..],
                [IOp::If {
                    cond: ICond::Opaque,
                    then,
                    otherwise,
                    ..
                }] if show(then) == "fail"
                    && matches!(otherwise.first(), Some(IOp::If { cond: ICond::Status { .. }, .. }))
            ),
            "plain form must take catch before leading status if: {plain:#?}"
        );
        let once = route(vec![status_if], &[call("fail")], &site(), 99, Some(97)).unwrap();
        assert_eq!(
            show(&once),
            "block99[block97[if[exit97][] if[exit97][if[exit97][] done] if[exit97][] exit99] fail]"
        );
    }

    /// Issue #117: a leading `ForEach` in plain form also gets a catch place
    /// before the loop, while a leading `Throw` or plain-rollback `Tx` does
    /// not duplicate the leading catch place.
    #[test]
    fn leading_foreach_throw_and_plain_rollback_tx() {
        let lp = IOp::ForEach {
            source: None,
            bind: 0,
            site: site(),
            body: vec![call("step")],
        };
        let plain_loop = route(vec![lp], &[call("fail")], &site(), 99, None).unwrap();
        assert!(
            matches!(
                &plain_loop[..],
                [IOp::If {
                    cond: ICond::Opaque,
                    then,
                    otherwise,
                    ..
                }] if show(then) == "fail"
                    && matches!(otherwise.first(), Some(IOp::ForEach { .. }))
            ),
            "plain form must take catch before leading ForEach: {plain_loop:#?}"
        );

        let plain_throw = route(
            vec![IOp::Throw { site: site() }],
            &[call("fail")],
            &site(),
            99,
            None,
        )
        .unwrap();
        assert_eq!(show(&plain_throw), "fail");

        let plain_tx = route(
            vec![tx(vec![lock_key()])],
            &[call("fail")],
            &site(),
            99,
            None,
        )
        .unwrap();
        assert_eq!(show(&plain_tx), "if[fail][tx[?] if[fail][]]");
    }

    /// A non-plain-rollback transaction (one containing a havoc) inside an `if`
    /// branch still gets a catch place immediately before it so throwing before
    /// entering the transaction reaches the catch without running its havoc.
    #[test]
    fn havoc_tx_inside_if_has_catch_place_before_tx() {
        let body = vec![IOp::If {
            cond: ICond::Status {
                bind: 0,
                negated: false,
                states: vec!["A".into()],
            },
            site: site(),
            then: vec![tx(vec![havoc(2)])],
            otherwise: vec![call("other")],
        }];
        let plain = route(body, &[call("fail")], &site(), 99, None).unwrap();
        assert_eq!(
            show(&plain),
            "block99[if[fail exit99][] if[if[fail exit99][] if[h2 fail exit99][tx[h2]]][if[fail exit99][] other] if[fail exit99][]]"
        );
    }
}
