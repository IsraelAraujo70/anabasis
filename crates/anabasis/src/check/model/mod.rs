//! From the IR to the model of one entity: which statements of each process
//! act on the tracked row, and every way a process instance can go from one
//! database statement to the next.
//!
//! The model holds one row of the entity (the tracked row). Each process is
//! specialized for every answer to "which of the rows it names is the tracked
//! one": a statement on a row that is not the tracked one does nothing to it
//! and leaves the model, and a test on such a row's status is opaque. What is
//! left is a control-flow graph whose only interleaving points are database
//! statements; tests, throws, commits and loop steps between two statements
//! are folded into the step that runs the first one. `docs/model.md` gives the
//! rules and why each keeps the contract.

mod compile;
mod finish;
mod graph;
mod names;
mod proc;
mod reduce;
mod specialize;
mod summaries;
mod units;

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use super::related;
use super::run::{Budget, Over};

use crate::ir::{
    CmpOp, Entity, Expr, Ir, LeaseKind, Loc, Process, PromiseKind, Provider, Term, TransitionTable,
    UserPromise,
};

/// Processes borrowed either directly from an [`Ir`] or shared across
/// [`crate::check::Slice`]s via [`Arc`].
#[derive(Clone, Copy)]
pub(crate) enum Processes<'a> {
    Plain(&'a [Process]),
    Shared(&'a [Arc<Process>]),
}

impl<'a> Processes<'a> {
    pub(crate) fn len(self) -> usize {
        match self {
            Processes::Plain(p) => p.len(),
            Processes::Shared(p) => p.len(),
        }
    }

    pub(crate) fn get(self, i: usize) -> &'a Process {
        match self {
            Processes::Plain(p) => &p[i],
            Processes::Shared(p) => p[i].as_ref(),
        }
    }

    pub(crate) fn iter(self) -> impl Iterator<Item = &'a Process> + 'a {
        (0..self.len()).map(move |i| self.get(i))
    }
}

/// Borrowed view of an IR's contents so model compilation can read a
/// [`crate::check::Slice`]'s shared `Arc<Process>` list without cloning
/// processes back into a full [`Ir`].
#[derive(Clone, Copy)]
pub(crate) struct IrRef<'a> {
    pub ir: u32,
    pub entities: &'a [Entity],
    pub processes: Processes<'a>,
    pub transition_tables: &'a [TransitionTable],
    pub promises: &'a [UserPromise],
    pub providers: &'a [Provider],
}

impl<'a> From<&'a Ir> for IrRef<'a> {
    fn from(ir: &'a Ir) -> Self {
        IrRef {
            ir: ir.ir,
            entities: &ir.entities,
            processes: Processes::Plain(&ir.processes),
            transition_tables: &ir.transition_tables,
            promises: &ir.promises,
            providers: &ir.providers,
        }
    }
}

use compile::compile_with;

pub use graph::kleene;
pub use names::{delta_field, key_label, pend_field};
pub use units::{NAN, Unit, promise_fits};

/// The status of a row that does not exist (yet, or any more).
pub const ABSENT: &str = "absent";
/// A read or write that found no row.
pub const NO_ROW: &str = "none";
/// A value the model does not know: a row that may not be the tracked one,
/// or a read that has not run.
pub const UNKNOWN: &str = "other";
/// The one status of a row in a model that leaves the status out.
pub const PRESENT: &str = "present";
/// A read that found a row none of the model's rows is (several rows only).
pub const FOUND: &str = "found";
/// A slot field no statement has set.
pub const NO_SLOT: &str = "unset";
/// How wide the range may get to cover the literals of a model.
pub const MAX_SPAN: i64 = 32;
/// What a provider did with the row before it does anything.
pub const NOT_YET: &str = "(not yet)";
/// A provider's answer that says nothing (`undefined`, a timeout).
pub const NOTHING: &str = "(nothing)";
/// A value that is none of a provider's outcomes.
pub const OTHER_OUTCOME: &str = "(other)";

/// What a model is built to check.
#[derive(Debug, Clone, Copy)]
pub enum Target<'p> {
    /// The five built-in promises, on the status.
    Status,
    /// One user promise, on the fields it names.
    Promise(&'p UserPromise),
    /// A hand-written TLA+ refinement spec on the entity's status (when
    /// present) and `fields` (#25).
    Refine { name: &'p str, fields: &'p [String] },
}

/// The user promise a model checks.
#[derive(Debug, Clone)]
pub struct PromiseModel {
    pub name: String,
    pub kind: PromiseKind,
    /// The names of its two rows, for a promise over two rows.
    pub rows: Vec<String>,
    /// `None` for a lease, which is checked on steps (see [`LeaseModel`]).
    pub holds: Option<Expr>,
    /// Each `ever` of `holds` (what it asks about), inner ones first: the
    /// model keeps one boolean per entry, per row, in `hist`.
    pub evers: Vec<Expr>,
    /// The entity's status field, when the promise names it.
    pub status_field: Option<String>,
}

/// The lease a model checks. Its time field holds a level, not an
/// instant: how many of `thresholds` (the waits the code and the lease
/// compare with, in milliseconds, ascending) have passed since the instant
/// the row holds. The clock only moves forward, so a level only grows,
/// until a write stamps the row again.
#[derive(Debug, Clone)]
pub struct LeaseModel {
    pub kind: LeaseKind,
    /// The time field, by index in [`Model::nums`].
    pub field: usize,
    pub thresholds: Vec<i64>,
    /// The level of a stamp the clock just gave: the waits of zero or less
    /// have passed.
    pub now: i64,
    /// The level of no stamp (`null`): long ago, every wait has passed.
    pub max: i64,
    /// The level from which the lease has run out.
    pub need: i64,
}

impl LeaseModel {
    /// The level from which `ms` milliseconds have passed.
    pub fn level(&self, ms: i64) -> i64 {
        self.thresholds
            .iter()
            .position(|t| *t == ms)
            .map_or(self.max, |i| i as i64 + 1)
    }
}

/// What a create or write does to the lease's time field.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stamp {
    /// The clock: the run that writes it takes the lease.
    Now,
    /// No instant: nobody holds the lease.
    Null,
    /// A value the extractor could not read: some other run holds it.
    Any,
}

pub struct Model {
    pub entity: String,
    /// `None` for the built-in promises.
    pub promise: Option<PromiseModel>,
    /// For a lease's promise.
    pub lease: Option<LeaseModel>,
    /// The numeric fields the model tracks (only for a user promise).
    pub nums: Vec<String>,
    /// Of those, the ones the promise does not name: a filter of a write it
    /// depends on brought them in.
    pub sliced: Vec<String>,
    /// The range values take: the declared one, widened to every literal of
    /// the model and its promise (and one past it), within a limit.
    pub values: (i64, i64),
    /// The range a computed value is followed in before the model stops at
    /// it: `values` until a refinement widens it (`docs/model.md`,
    /// "Refinement"). Inputs and unknown values are still chosen in `values`.
    pub follow: (i64, i64),
    /// Literals the range could not be widened to.
    pub beyond: Vec<i64>,
    /// The unit values count: `10^-scale`, the finest scale of the decimal
    /// fields it tracks (0 when it tracks only integers), times `step`
    /// (1, except in conform: see `conform::check_row`).
    pub scale: u32,
    pub step: i64,
    /// It tracks a decimal field: every number may also be NaN (see
    /// [`NAN`]).
    pub decimal: bool,
    /// Decimal literals of the code that are not a whole number of units:
    /// tests on them are opaque and values made from them any value.
    pub off_grid: Vec<String>,
    /// In enum order.
    pub states: Vec<String>,
    pub terminal: BTreeSet<String>,
    /// Per declared transition table: status to the statuses it may come from.
    pub tables: Vec<BTreeMap<String, BTreeSet<String>>>,
    /// The row starts absent and only a create makes it. When nothing in the
    /// code creates it, it may start in any status.
    pub starts_absent: bool,
    /// Some process opens a transaction: uncommitted writes and row locks.
    pub has_tx: bool,
    /// Some transaction is `Serializable`: one atomic step.
    pub has_atomic: bool,
    /// Some statement names the row by a value made at its creation.
    pub has_born: bool,
    /// `set_later` fields some statement finds the row by: until a write
    /// gives the row a value in one, no statement can find it by that field.
    pub set_later: Vec<String>,
    /// The tracked enum fields (some of `nums`), with their values: a value
    /// is its index in the list.
    pub enums: BTreeMap<String, Vec<String>>,
    /// Inputs of every process, chosen when a run (or an iteration) starts.
    pub has_inputs: bool,
    pub keys: Vec<String>,
    pub instances: u32,
    pub procs: Vec<Proc>,
    /// The rows of the entity the model holds: 1 is the tracked row; more,
    /// for a promise over two rows, are interchangeable slots.
    pub rows: u32,
    /// Relations of the entity the model tracks, after `nums` in each row's
    /// record; their values are ids, `1..rows`.
    pub refs: Vec<String>,
    /// Relations of other entities a statement reads through and nothing
    /// writes: one function from id to id each, fixed for the behaviour.
    pub ref_fns: Vec<(String, String)>,
    /// Entities whose rows a statement locks by id.
    pub vlocks: Vec<String>,
    /// Key locks whose key names this entity's row: one per row.
    pub slot_keys: BTreeSet<usize>,
    /// The checker may treat the runs of a process, and the rows, as
    /// interchangeable (set by the caller; never for `conform`).
    pub symmetry: bool,
    /// The providers whose phantom state the model holds: the ones the
    /// promise reads, and the honest ones some process hears from about the
    /// tracked row. Each acts once, at any moment, with one of its outcomes.
    pub providers: Vec<ModelProvider>,
    /// The counts the promise reads, committed (`cnt`); a count saturates at
    /// `cap`.
    pub counters: Vec<Counter>,
    pub cap: i64,
    /// Rows of an outbox a consumer is fed by, about the tracked row: how
    /// many the model holds (`msg`, `msgBy`); 0 when none.
    pub msgs: u32,
    /// Some consumer claims the id of the message it got (`mark`, `markBy`).
    pub marks: bool,
    /// For a promise that reads the row's related row (`j.queue.status`):
    /// that row, `par`, held next to the tracked one.
    pub parent: Option<ParentModel>,
    /// The havoc-only processes the model runs as another one
    /// ([`compile_collapsed`]): pid and name.
    pub collapsed: Vec<(usize, String)>,
    /// The havocs of the row as one step of the model, when they can be.
    pub havoc: Option<HavocStep>,
    /// Under a subsumed `Havoc` step on a single-row model with no providers,
    /// no rewritten related-row ops, and empty `set_later`, every shared-state
    /// change another process or concurrent run could make outside a held lock
    /// is already subsumed by `Havoc` whenever `follow == values`, so at most
    /// one run across all processes needs to be non-idle at a time.
    pub single_active_run: bool,
    /// Built for checking refinement against a hand-written `.tla` spec (#25).
    pub refine: bool,
}

/// Code the extractor cannot follow, as one step of the model instead of a
/// step of each run that reaches it (`docs/model.md`, "Havoc subsumption"):
/// at any moment it leaves the row in any status, or absent, with any
/// tracked values. No run takes a step at a havoc any more: it goes past
/// it, as it already could when the code there did nothing. Only for a
/// model where every havoc makes that one choice and meets no lock,
/// transaction or lease of a run ([`subsumable`]); any other model keeps a
/// step per havoc.
#[derive(Debug, Clone)]
pub struct HavocStep {
    /// Every havoc of the row some run took a step at, in its process: the
    /// step raises its events at [`HAVOC_AT`], which stands for all of them.
    pub places: Vec<Place>,
    /// The processes it left with no step that changes anything, dropped
    /// from the model: pid and name.
    pub dropped: Vec<(usize, String)>,
}

/// Where the havoc step ([`HavocStep`]) raises its events: every place of
/// [`HavocStep::places`]. No place is written like it.
pub const HAVOC_AT: &str = "*havoc";

/// The row a promise reads through a foreign key of the tracked row: the
/// tracked row's own related row, a row of another entity with its status,
/// committed copy and lock, and no numbers. Statements on that entity hit it
/// when the row they name is it (a choice per name, as for the tracked row).
#[derive(Debug, Clone)]
pub struct ParentModel {
    pub entity: String,
    /// The tracked row's foreign key that names it.
    pub fk: String,
    /// The related entity's statuses, in enum order.
    pub states: Vec<String>,
    /// Something creates rows of the related entity.
    pub starts_absent: bool,
    /// The status a create that does not set one gives.
    pub default: Option<String>,
}

#[derive(Debug, Clone)]
pub struct ModelProvider {
    pub name: String,
    pub outcomes: Vec<String>,
    /// The declaration, where a step of the provider is reported.
    pub at: Loc,
}

impl Model {
    /// The model holds several rows.
    pub fn multi(&self) -> bool {
        if self.parent.is_some() {
            return true;
        }
        self.rows > 1
    }

    /// The tracked fields of a row: numbers, then relations.
    pub fn tracked(&self) -> Vec<&String> {
        self.nums.iter().chain(&self.refs).collect()
    }

    /// Whether the model runs with at most one active stateful run at a time:
    /// enabled under subsumed `Havoc` when `follow == values` (so every
    /// non-halting state stays in `Havoc`'s chosen range).
    pub fn single_active(&self) -> bool {
        self.single_active_run && self.follow == self.values
    }
}
pub struct Proc {
    /// 1-based position in the IR's process list.
    pub pid: usize,
    pub id: String,
    pub stmts: Vec<Stmt>,
    /// Fields of the local record besides `pc`.
    pub fields: Vec<Field>,
    pub actions: Vec<Action>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Field {
    pub name: String,
    pub kind: FieldKind,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FieldKind {
    /// The status a read or write of the tracked row saw: a status, `none`
    /// or `other`.
    Bind,
    /// The status of the tracked row when a `read_many` listed it, or `none`.
    Listed,
    /// What the tests on the way allow the tracked row's status to be.
    Known,
    /// A numeric field of the tracked row, as a read saw it.
    Num,
    /// An input: a value the run is given, any integer in the range.
    Input,
    /// An input that names a row of some entity: an id.
    Id,
    /// Which of the model's rows a name is (several rows only).
    Slot,
    /// Whether the run took the lease (a fenced lease only).
    Took,
    /// What a provider said: an answer to a call, or the outcome a callback
    /// carries. One of its outcomes, `NOTHING` or `OTHER_OUTCOME`.
    Outcome,
    /// What the run's transaction has added to a number of related rows and
    /// not committed yet.
    Delta,
    /// Which message of the outbox a delivered run got.
    Msg,
    /// Rows a run created in its open transaction, counted when it commits.
    Pend,
}

pub const KNOWN: &str = "known";
/// The local field holding which message of the outbox a delivered run got.
pub const DELIVERED: &str = "dm";
/// A count a user promise reads: of related rows, or of calls.
#[derive(Debug, Clone)]
pub struct Counter {
    /// The term of the promise it is (`Term::Count` or `Term::Calls`).
    pub term: Term,
    /// A count of calls per value of an argument the promise compares with a
    /// field of the row: one count per value of the range.
    pub keyed: bool,
}
/// The local field saying the run took the lease.
pub const TOOK: &str = "took";
impl Proc {
    /// Whether every action of this process starts and ends `idle` without
    /// leaving a transaction open (or it has no actions at all), so a run never
    /// holds local state across steps (when the model has no lease).
    pub fn is_stateless(&self, has_lease: bool) -> bool {
        self.actions.is_empty()
            || (!has_lease
                && self.actions.iter().all(|a| {
                    a.from.is_none() && a.to.is_none() && !reduce::leaves_tx_open(&self.stmts, a)
                }))
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Stmt {
    pub kind: StmtKind,
    pub at: Loc,
    pub via: Vec<Loc>,
    pub in_tx: bool,
    /// In a `Serializable` transaction: one atomic step with the rest of it.
    pub atomic: bool,
    /// Names the tracked row by a value made when the row was created, so a
    /// create of it must have run.
    pub needs_born: bool,
    /// Finds the tracked row by a `set_later` field (an index in
    /// `Model::set_later`): only a write that gave the row a value in it lets
    /// the statement find it.
    pub needs_set: Option<usize>,
    /// On the related row `par` (`Model::parent`), not on a row of the
    /// entity.
    pub parent: bool,
    /// In the body of a loop: a path past it may come back to the loop's
    /// head, which a walk does not enter twice (`ProcCompiler::walk`).
    pub in_loop: bool,
    /// For a statement of a process the model runs for several havoc-only
    /// ones ([`compile_collapsed`]): every place it stands for, its own
    /// first. Empty otherwise.
    pub places: Vec<Place>,
}

/// A statement of a havoc-only process that another one stands for in the
/// model: where it is, and in which process.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Place {
    pub process: String,
    pub at: Loc,
    pub via: Vec<Loc>,
}

impl Stmt {
    /// The statement's call path and location, outermost call first:
    /// `via[0] > via[1] > at`. The same IR statement compiled in several
    /// variants of a process has the same key.
    pub fn key(&self) -> String {
        let mut parts: Vec<String> = self.via.iter().map(ToString::to_string).collect();
        parts.push(self.at.to_string());
        parts.join(" > ")
    }

    /// Local fields the statement reads (besides `known`, `took` and pending
    /// related-row deltas, which depend on the model and liveness).
    pub(super) fn used_fields(&self, out: &mut BTreeSet<String>) {
        match &self.kind {
            StmtKind::Read {
                slot,
                pick,
                matches,
                ..
            } => {
                if !*pick {
                    out.extend(slot.clone());
                }
                for (_, _, e) in matches {
                    e.fields(out);
                }
            }
            StmtKind::LockRow { slot, .. } | StmtKind::LockKey { slot, .. } => {
                out.extend(slot.clone());
            }
            StmtKind::LockVal { value, .. } => value.fields(out),
            StmtKind::Write {
                matches,
                set,
                slot,
                same_as,
                ..
            } => {
                out.extend(slot.clone());
                out.extend(same_as.iter().cloned());
                for (_, _, e) in matches {
                    e.fields(out);
                }
                for (_, u) in set {
                    u.expr().fields(out);
                }
            }
            StmtKind::Create { set, .. } => {
                for (_, e) in set {
                    e.fields(out);
                }
            }
            StmtKind::Child { counter } if self.in_tx => {
                out.insert(pend_field(*counter));
            }
            StmtKind::Event { key: Some(e), .. } => e.fields(out),
            StmtKind::Claim { .. } => {
                out.insert(DELIVERED.into());
            }
            _ => {}
        }
    }
}
/// An integer in the model.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NExpr {
    Lit(i64),
    /// An input field of the local record.
    Input(String),
    /// A numeric field a read saw; `hit` is the read's status field, which
    /// says whether it found the tracked row.
    BindNum {
        hit: String,
        value: String,
    },
    /// Any value in the range.
    Any,
    /// `a + b` and `a - b`, exact; never with `Any` inside.
    Plus(Box<[NExpr; 2]>),
    Minus(Box<[NExpr; 2]>),
    /// Any id.
    AnyId,
    /// A relation of another entity's row, through `ref_fns[func]`.
    Ref {
        func: usize,
        of: Box<NExpr>,
    },
}

impl NExpr {
    /// Every operand, recursively, sums included.
    pub fn atoms(&self) -> Vec<&NExpr> {
        match self {
            NExpr::Plus(ab) | NExpr::Minus(ab) => ab.iter().flat_map(NExpr::atoms).collect(),
            other => vec![other],
        }
    }

    pub(super) fn fields(&self, out: &mut BTreeSet<String>) {
        match self {
            NExpr::Plus(ab) | NExpr::Minus(ab) => ab.iter().for_each(|e| e.fields(out)),
            NExpr::Input(f) => {
                out.insert(f.clone());
            }
            NExpr::BindNum { hit, value } => {
                out.insert(hit.clone());
                out.insert(value.clone());
            }
            NExpr::Ref { of, .. } => of.fields(out),
            NExpr::Lit(_) | NExpr::Any | NExpr::AnyId => {}
        }
    }
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NUpdate {
    Set(NExpr),
    Add(NExpr),
    Sub(NExpr),
}

impl NUpdate {
    pub fn expr(&self) -> &NExpr {
        match self {
            NUpdate::Set(e) | NUpdate::Add(e) | NUpdate::Sub(e) => e,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StmtKind {
    Create {
        status: Vals,
        /// Per tracked field (index in `Model::tracked`), its value.
        set: Vec<(usize, NExpr)>,
        /// What it puts in the lease's time field.
        stamp: Option<Stamp>,
        /// Several rows: the slot field set to the row this create allocates.
        slot: Option<String>,
        /// When `true`, this create is specialized to produce the tracked row
        /// (or a tracked slot) and cannot silently create an unmodeled row.
        must_hit: bool,
    },
    Read {
        field: Option<String>,
        /// Per tracked field, the local field holding what it saw.
        nums: Vec<(usize, String)>,
        filter: Vec<String>,
        throws: bool,
        /// Several rows: the slot field of the row it reads; with `pick`,
        /// the read sets it to the row it finds.
        slot: Option<String>,
        pick: bool,
        /// Comparisons on tracked fields a row must satisfy.
        matches: Vec<(usize, CmpOp, NExpr)>,
        /// Several rows: it finds nothing only when no row of the model
        /// matches.
        exact: bool,
        /// Several rows: the row it finds is none of the model's.
        other: bool,
        /// Stands for a count or a sum of related rows: it reads the numbers
        /// with the run's pending changes, and a miss says nothing.
        rewritten: bool,
    },
    ReadMany {
        field: Option<String>,
        filter: Vec<String>,
        /// The tracked row is in the list exactly when it matches `filter`.
        exact: bool,
    },
    Write {
        field: Option<String>,
        filter: Vec<String>,
        /// A compare-and-set: the local field holding the status an earlier
        /// read saw, which the row's status must still be.
        same_as: Option<String>,
        /// Comparisons on tracked numeric fields the row must satisfy.
        matches: Vec<(usize, CmpOp, NExpr)>,
        to: Vals,
        set: Vec<(usize, NUpdate)>,
        /// The `set_later` fields (indices in `Model::set_later`) it gives a value.
        sets: Vec<usize>,
        /// What it puts in the lease's time field, when it writes it.
        stamp: Option<Stamp>,
        throws: bool,
        bulk: bool,
        slot: Option<String>,
        /// Stands for a statement on related rows: it takes no lock on the
        /// row, in a transaction its changes are the run's until it commits,
        /// and a miss says nothing about what the code's statement matched.
        rewritten: bool,
    },
    LockRow {
        slot: Option<String>,
        /// It throws when it finds no row.
        throws: bool,
    },
    LockKey {
        key: usize,
        slot: Option<String>,
    },
    /// A lock on the row of `vlocks[family]` whose id is `value`; `sure`:
    /// the row exists (a foreign key names it).
    LockVal {
        family: usize,
        value: NExpr,
        sure: bool,
    },
    Havoc,
    /// The end of a transaction that created the row: the transaction may
    /// have handed the new id out, and others may run before it commits,
    /// even when it is `Serializable`.
    Commit {
        serializable: bool,
    },
    /// A create of a row counted by `counters[counter]` (a row whose
    /// foreign key names the tracked row): counted when its transaction
    /// commits. It needs the tracked row to exist.
    Child {
        counter: usize,
    },
    /// A call counted by `counters[counter]`, at once (no rollback undoes
    /// it); `key` is the value of the argument a keyed count compares.
    Event {
        counter: usize,
        key: Option<NExpr>,
    },
    /// A create of an outbox row about the tracked row: a message, sent when
    /// its transaction commits.
    Message,
    /// An insert that skips a duplicate of the id of the message the run got
    /// (`DELIVERED`): it waits for another run's uncommitted insert of it,
    /// and inserts nothing when one committed. `field` says whether it
    /// inserted.
    Claim {
        field: Option<String>,
    },
    /// Code the extractor cannot follow changed rows counted by
    /// `counters[counter]`: the count is any.
    CountHavoc {
        counter: usize,
    },
    /// Code the extractor cannot follow changed outbox rows: any message not
    /// pending may be sent or not.
    MsgHavoc,
}

/// The statuses a create or write can set.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Vals {
    One(String),
    Any,
    /// One of these (the related row's statuses, for code the extractor
    /// cannot follow).
    Set(Vec<String>),
    /// The status is left as it was.
    Keep,
}

/// What one run of a statement did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    /// A create made the tracked row, a read or `read_many` found it, or a
    /// write changed it.
    Hit,
    /// A create made another row; a read, write or `read_many` did not find
    /// the tracked row; a row lock found no row to lock.
    Miss,
    /// A lock was taken.
    Locked,
    /// Code the extractor cannot follow changed the row.
    Changed,
    /// A read found a row that is none of the model's (several rows).
    Other,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Micro {
    Branch {
        cond: PCond,
        value: bool,
        /// Per field: the statuses the tracked row may have had for the
        /// branch to be taken; narrows `known`.
        narrows: Vec<(String, Vec<String>)>,
        at: Loc,
    },
    TxEnd {
        atomic: bool,
        commit: bool,
    },
    /// A serializable transaction stops before its commit: others may run.
    Pause,
    IterStart {
        resets: Vec<String>,
        /// Inputs that are new in every iteration.
        choose: Vec<String>,
        /// The element is the tracked row: the field of its `read_many` and
        /// that read's filter.
        element: Option<(String, Vec<String>)>,
    },
    /// A run starts: its inputs take any value in the range.
    Choose {
        fields: Vec<String>,
    },
    /// `field` takes what a provider said.
    Hear {
        field: String,
        from: Heard,
    },
    /// The statement this step runs.
    Run {
        stmt: usize,
        outcome: Outcome,
    },
    /// The run throws here (after rolling back, when in a transaction).
    Throw,
}

/// Where a provider's word comes from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Heard {
    /// An honest callback about the tracked row: it runs only once the
    /// provider acted, and carries what it did.
    Callback { provider: String },
    /// An honest answer about the tracked row: what the provider did, or
    /// nothing.
    Answer { provider: String },
    /// Anything: the provider is not trusted, or the row may not be the
    /// tracked one.
    Any { values: Vec<String> },
    /// A consumer fed by the outbox: the run is for a message about the
    /// tracked row a committed transaction wrote.
    Delivered,
}

#[derive(Debug, Clone)]
pub struct Action {
    pub id: usize,
    /// The statement node the instance is at, or `None` when it is idle.
    pub from: Option<usize>,
    pub stmt: usize,
    pub micro: Vec<Micro>,
    /// The statement node it stops at, or `None` when the run ends.
    pub to: Option<usize>,
    /// Fields no later step reads, reset so equal states stay equal.
    pub resets: Vec<String>,
}

/// A condition as the model evaluates it: atoms on fields of the local
/// record, or opaque.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PCond {
    Opaque,
    Status {
        field: String,
        negated: bool,
        states: Vec<String>,
    },
    Matched(String),
    /// Never with `NExpr::Any`.
    Cmp {
        left: NExpr,
        op: CmpOp,
        right: NExpr,
    },
    /// A stamp a read saw has reached `need` (its wait passed): `hit` is the
    /// read's field, `level` the local field with the stamp's level. A read
    /// that found no row counts as long ago.
    Elapsed {
        hit: String,
        level: String,
        need: i64,
    },
    /// What a provider said (an `Outcome` field) is in / not in `values`.
    Outcome {
        field: String,
        negated: bool,
        values: Vec<String>,
    },
    Not(Box<PCond>),
    And(Vec<PCond>),
    Or(Vec<PCond>),
}

impl PCond {
    /// Visits every leaf condition in left-to-right order.
    pub(super) fn visit(&self, visit: &mut impl FnMut(&PCond)) {
        match self {
            PCond::Not(c) => c.visit(visit),
            PCond::And(cs) | PCond::Or(cs) => cs.iter().for_each(|c| c.visit(visit)),
            other => visit(other),
        }
    }

    pub fn fields(&self, out: &mut BTreeSet<String>) {
        self.visit(&mut |c| match c {
            PCond::Status { field, .. } | PCond::Matched(field) | PCond::Outcome { field, .. } => {
                out.insert(field.clone());
            }
            PCond::Cmp { left, right, .. } => {
                left.fields(out);
                right.fields(out);
            }
            PCond::Elapsed { hit, level, .. } => {
                out.insert(hit.clone());
                out.insert(level.clone());
            }
            _ => {}
        });
    }
}

/// Builds the model of `entity` for `target`, with `instances` concurrent
/// runs per process and values in `values`. A promise over two rows gets
/// `rows` rows (at least 2); every other model, one.
pub fn compile(
    ir: &Ir,
    entity: &Entity,
    instances: u32,
    values: (i64, i64),
    target: Target<'_>,
    rows: u32,
) -> Model {
    compile_in(ir, entity, instances, values, target, rows, 1)
}
impl Model {
    /// The unit its values count.
    pub fn unit(&self) -> Unit {
        Unit {
            scale: self.scale,
            step: self.step,
        }
    }
}
/// [`compile`], counting values in `step` units of the finest decimal
/// scale: only conform uses a step other than 1, and only when every
/// literal of the model is a whole number of steps.
pub fn compile_in(
    ir: &Ir,
    entity: &Entity,
    instances: u32,
    values: (i64, i64),
    target: Target<'_>,
    rows: u32,
    step: i64,
) -> Model {
    compile_with(
        IrRef::from(ir),
        entity,
        instances,
        values,
        target,
        rows,
        step,
        false,
        false,
        None,
    )
    .unwrap_or_else(|_| unreachable!("no bound, never over it"))
}

/// [`compile`] for `check`: the havoc-only processes of the same shape run
/// as one ([`Model::collapsed`]), merged as they are built, so a model never
/// holds them all. With `named_only`, for a user promise, only the fields
/// it names are tracked: the fields only a filter brings in (see
/// `promise_fields`) are left out, and those filters with them, which only
/// adds behaviours.
///
/// Building it stays inside `bound`, when there is one: past its deadline,
/// or with a process that starts in more cases than its states (each case
/// is a state of its own), it stops with what went over, and the model is
/// too large.
#[allow(clippy::too_many_arguments)]
pub(crate) fn compile_collapsed<'a>(
    ir: impl Into<IrRef<'a>>,
    entity: &Entity,
    instances: u32,
    values: (i64, i64),
    target: Target<'_>,
    rows: u32,
    named_only: bool,
    bound: Option<Budget>,
) -> Result<Model, Over> {
    compile_with(
        ir.into(),
        entity,
        instances,
        values,
        target,
        rows,
        1,
        named_only,
        true,
        bound,
    )
}

/// [`compile_collapsed`] with an explicit `collapse` toggle for refinements:
/// when a refinement's `mapping` observes uncommitted state (`status`/`vals`)
/// or lock variables (`rowLock`/`adv`/`atomic`/`vlk`), `collapse = false`
/// preserves every intermediate transaction write and read/lock-only process.
#[allow(clippy::too_many_arguments)]
pub(crate) fn compile_refinement<'a>(
    ir: impl Into<IrRef<'a>>,
    entity: &Entity,
    instances: u32,
    values: (i64, i64),
    target: Target<'_>,
    named_only: bool,
    collapse: bool,
    bound: Option<Budget>,
) -> Result<Model, Over> {
    compile_with(
        ir.into(),
        entity,
        instances,
        values,
        target,
        1,
        1,
        named_only,
        collapse,
        bound,
    )
}
