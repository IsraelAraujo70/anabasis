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

use std::collections::{BTreeMap, BTreeSet};
use std::rc::Rc;
use std::time::Instant;

use super::run::{Budget, Over};

use crate::ir::{
    Callback, CmpOp, Cond, CreateStatus, Delivery, Entity, Expr, Ir, Isolation, Key, KeyPart,
    LeaseKind, Loc, Lock, OnConflict, OnNoMatch, Op, PromiseKind, Provider, Related, Row, Rule,
    Term, To, Update, UserPromise, Val, Where,
};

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
}

/// Runs the havoc-only processes of the same shape as one, as the model's
/// processes are built: the first stays, and each of its statements stands
/// for the matching statement of every other one ([`Stmt::places`]), which
/// leaves the model before it takes any memory. Why that keeps every
/// behaviour is in `docs/model.md` ("Havoc-only processes"). Not for a
/// lease's model, where a havoc may take the lease for the run it is in, nor
/// for `conform`, whose traces name every process.
#[derive(Default)]
struct Collapse {
    /// The process standing for each shape, by its index in the model.
    shapes: BTreeMap<String, usize>,
    /// The processes that run as another one: pid and name.
    collapsed: Vec<(usize, String)>,
}

impl Collapse {
    fn push(&mut self, procs: &mut Vec<Proc>, mut proc: Proc) {
        let place = |s: &Stmt| Place {
            process: proc.id.clone(),
            at: s.at.clone(),
            via: s.via.clone(),
        };
        let Some(shape) = havoc_only(&proc) else {
            procs.push(proc);
            return;
        };
        match self.shapes.get(&shape) {
            Some(&i) => {
                for (kept, s) in procs[i].stmts.iter_mut().zip(&proc.stmts) {
                    kept.places.push(place(s));
                }
                self.collapsed.push((proc.pid, proc.id.clone()));
            }
            None => {
                let places: Vec<Place> = proc.stmts.iter().map(place).collect();
                for (s, p) in proc.stmts.iter_mut().zip(places) {
                    s.places = vec![p];
                }
                self.shapes.insert(shape, procs.len());
                procs.push(proc);
            }
        }
    }

    /// A process that stands for no other one stays as it was.
    fn finish(self, procs: &mut [Proc]) -> Vec<(usize, String)> {
        for proc in procs {
            if proc.stmts.iter().all(|s| s.places.len() < 2) {
                proc.stmts.iter_mut().for_each(|s| s.places.clear());
            }
        }
        self.collapsed
    }
}

/// The shape of a havoc-only process, without its places; `None` for any
/// other process. A havoc-only process has only havocs outside a
/// transaction, its steps only run them and may end the run by throwing
/// (no test, transaction end, loop, input or provider), and every step it can take from anywhere it can also
/// take from idle and end idle: then a run of it never needs a state of its
/// own to do what another run does. Two processes of the same shape have the
/// same steps, with the same effects.
fn havoc_only(proc: &Proc) -> Option<String> {
    let havocs = proc.stmts.iter().all(|s| {
        matches!(
            s.kind,
            StmtKind::Havoc | StmtKind::CountHavoc { .. } | StmtKind::MsgHavoc
        ) && !s.in_tx
            && !s.atomic
            && !s.needs_born
            && s.needs_set.is_none()
    });
    // A throw outside a transaction only ends the run.
    let only_runs = |a: &Action| {
        a.micro
            .iter()
            .all(|m| matches!(m, Micro::Run { .. } | Micro::Throw))
    };
    let micro = |a: &Action| format!("{:?}", a.micro);
    let from_idle = |a: &Action| {
        proc.actions
            .iter()
            .any(|b| b.from.is_none() && b.to.is_none() && b.stmt == a.stmt && micro(b) == micro(a))
    };
    let steps =
        !proc.actions.is_empty() && proc.actions.iter().all(|a| only_runs(a) && from_idle(a));
    (havocs && steps).then(|| {
        let stmts: Vec<_> = proc.stmts.iter().map(|s| (&s.kind, s.parent)).collect();
        let actions: Vec<_> = proc
            .actions
            .iter()
            .map(|a| (a.id, a.from, a.stmt, &a.micro, a.to, &a.resets))
            .collect();
        format!("{stmts:?} {:?} {actions:?}", proc.fields)
    })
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

/// The local field holding a run's uncommitted rows counted by counter `i`.
pub fn pend_field(i: usize) -> String {
    format!("pend{}", i + 1)
}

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

#[derive(Debug, Clone)]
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
#[derive(Debug, Clone)]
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

    fn fields(&self, out: &mut BTreeSet<String>) {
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

#[derive(Debug, Clone)]
pub enum StmtKind {
    Create {
        status: Vals,
        /// Per tracked field (index in `Model::tracked`), its value.
        set: Vec<(usize, NExpr)>,
        /// What it puts in the lease's time field.
        stamp: Option<Stamp>,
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

#[derive(Debug, Clone, PartialEq)]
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
    pub fn fields(&self, out: &mut BTreeSet<String>) {
        match self {
            PCond::Opaque => {}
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
            PCond::Not(c) => c.fields(out),
            PCond::And(cs) | PCond::Or(cs) => cs.iter().for_each(|c| c.fields(out)),
        }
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

/// A Decimal may be NaN: `new Decimal('NaN')` is one, every
/// Decimal.js comparison with it is false, arithmetic with it gives NaN,
/// and Postgres stores it in a `numeric` column. A decimal model holds it
/// as this integer, which no range reaches (TLC's integers are 32-bit).
pub const NAN: i64 = -2_000_000_000;

/// The unit a model counts in: `step` units of `10^-scale`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Unit {
    pub scale: u32,
    pub step: i64,
}

impl Unit {
    /// An integer literal in this unit, when it is a whole number of it.
    pub fn int(self, n: i64) -> Option<i64> {
        crate::ir::scaled(n, self.scale).and_then(|u| self.of_units(u))
    }

    /// A decimal literal in this unit, when it is a whole number of it.
    pub fn dec(self, d: &crate::ir::Dec) -> Option<i64> {
        d.units(self.scale).and_then(|u| self.of_units(u))
    }

    fn of_units(self, u: i64) -> Option<i64> {
        (u % self.step == 0).then(|| u / self.step)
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
        ir, entity, instances, values, target, rows, step, false, false, None,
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
pub(crate) fn compile_collapsed(
    ir: &Ir,
    entity: &Entity,
    instances: u32,
    values: (i64, i64),
    target: Target<'_>,
    rows: u32,
    named_only: bool,
    bound: Option<Budget>,
) -> Result<Model, Over> {
    compile_with(
        ir, entity, instances, values, target, rows, 1, named_only, true, bound,
    )
}

#[allow(clippy::too_many_arguments)]
fn compile_with(
    ir: &Ir,
    entity: &Entity,
    instances: u32,
    values: (i64, i64),
    target: Target<'_>,
    rows: u32,
    step: i64,
    named_only: bool,
    collapse: bool,
    bound: Option<Budget>,
) -> Result<Model, Over> {
    // Write summaries: dropped where they set nothing the model reads.
    let resolved = resolve_summaries(ir, entity, target);
    let ir: &Ir = &resolved;
    // A promise over related rows: its model is the one of the IR rewritten
    // so that the related rows are numbers on the promise's row.
    let lowered;
    let (ir, entity, target, rewritten) = match target {
        Target::Promise(p) if p.rewrites_related() => {
            lowered = super::related::lower(ir, entity, p);
            (
                &lowered.ir,
                &lowered.entity,
                Target::Promise(&lowered.promise),
                &lowered.related,
            )
        }
        _ => (ir, entity, target, &EMPTY),
    };
    let status_field = entity.status.as_ref().map(|s| s.field.clone());
    // A project with a decimal field has Decimal.js values in its code,
    // which may be NaN whatever the promise names (an input tested with
    // `isFinite`, say). One with none has its Decimal.js tests opaque
    // (`extract::interp`).
    let decimal_project = ir
        .entities
        .iter()
        .any(|e| e.fields.iter().any(|f| f.scale.is_some()));
    let mut decimal = false;
    let mut sliced = Vec::new();
    let (promise, nums, lease, scale) = match target {
        Target::Status => (None, Vec::new(), None, 0),
        Target::Promise(UserPromise {
            name,
            kind,
            rows,
            rule: Rule::Holds(holds),
            ..
        }) => {
            let mut own = BTreeSet::new();
            holds.fields(&mut own);
            let named = if named_only {
                own.clone()
            } else {
                promise_fields(ir, entity, holds)
            };
            let tracked: Vec<_> = entity
                .fields
                .iter()
                .filter(|f| named.contains(&f.name))
                .collect();
            let scale = tracked
                .iter()
                .filter_map(|f| f.scale)
                .max()
                .map_or(0, crate::ir::unit_scale);
            decimal = decimal_project;
            sliced = tracked
                .iter()
                .filter(|f| !own.contains(&f.name))
                .map(|f| f.name.clone())
                .collect();
            let nums = tracked.iter().map(|f| f.name.clone()).collect();
            // The related rows' numbers move with writes the parent's status
            // decides (a reversal only when the payment left PENDING): such
            // a model keeps the status.
            let status_field = status_field
                .clone()
                .filter(|f| named.contains(f) || !rewritten.is_empty());
            // The `ever`s of the expression the model checks, in its unit.
            let holds = in_units(holds, Unit { scale, step });
            let mut evers = Vec::new();
            holds.evers(&mut evers);
            let promise = PromiseModel {
                name: name.clone(),
                kind: *kind,
                rows: rows.clone(),
                holds: Some(holds),
                evers,
                status_field,
            };
            (Some(promise), nums, None, scale)
        }
        // A lease's model keeps the status and every integer field, which
        // the filters that fence a takeover compare with, and the time
        // field last.
        Target::Promise(UserPromise {
            name,
            rule: Rule::Lease(l),
            ..
        }) => {
            let mut nums: Vec<String> = entity.fields.iter().map(|f| f.name.clone()).collect();
            nums.push(l.field.clone());
            let mut thresholds = vec![l.ms];
            for p in &ir.processes {
                waits(&p.body, &l.field, &mut thresholds);
            }
            thresholds.sort_unstable();
            thresholds.dedup();
            let max = thresholds.len() as i64;
            let mut lease = LeaseModel {
                kind: l.kind,
                field: nums.len() - 1,
                now: thresholds.iter().filter(|t| **t <= 0).count() as i64,
                max,
                need: 0,
                thresholds,
            };
            lease.need = lease.level(l.ms);
            let promise = PromiseModel {
                name: name.clone(),
                kind: PromiseKind::Always,
                rows: Vec::new(),
                holds: None,
                evers: Vec::new(),
                status_field: status_field.clone(),
            };
            // The lease's time field holds a level, which NaN must not
            // reach: a lease's model has no NaN (`docs/model.md`, Limits).
            let scale = entity
                .fields
                .iter()
                .filter_map(|f| f.scale)
                .max()
                .map_or(0, crate::ir::unit_scale);
            (Some(promise), nums, Some(lease), scale)
        }
    };
    // The counts the promise reads, and the outbox whose messages about the
    // row a consumer is fed by: a promise over counts of related rows keeps
    // the messages of an outbox that names the row, and then the status,
    // which decides when a message is written.
    let mut counters: Vec<Counter> = Vec::new();
    if let Target::Promise(UserPromise {
        rule: Rule::Holds(holds),
        ..
    }) = target
    {
        let mut terms = Vec::new();
        holds.counts(&mut terms);
        counters = terms
            .into_iter()
            .map(|t| Counter {
                keyed: matches!(t, Term::Calls { calls } if !calls.matches.is_empty()),
                term: t.clone(),
            })
            .collect();
    }
    let children: Vec<(usize, String, String, String)> = counters
        .iter()
        .enumerate()
        .filter_map(|(i, c)| match &c.term {
            Term::Count { count } => {
                let references = ir
                    .entities
                    .iter()
                    .find(|e| e.name == count.entity)
                    .and_then(|e| e.relations.iter().find(|r| r.field == count.field))
                    .map_or_else(|| "id".to_owned(), |r| r.references.clone());
                Some((i, count.entity.clone(), count.field.clone(), references))
            }
            _ => None,
        })
        .collect();
    let outbox: Option<Outbox> = if children.is_empty() {
        None
    } else {
        ir.processes
            .iter()
            .filter_map(|p| p.delivery.as_ref())
            .find_map(|d| {
                let ob = ir.entities.iter().find(|e| e.name == d.entity)?;
                let rel = ob.relations.iter().find(|r| r.entity == entity.name)?;
                let filters = ir
                    .processes
                    .iter()
                    .filter_map(|p| p.delivery.as_ref())
                    .filter(|o| o.entity == d.entity)
                    .map(|o| o.filter.clone())
                    .collect();
                let mut unique = ob.generated.clone();
                if !unique.contains(&rel.references) {
                    unique.push("id".into());
                }
                Some(Outbox {
                    entity: d.entity.clone(),
                    fk: rel.field.clone(),
                    references: rel.references.clone(),
                    unique,
                    filters,
                })
            })
    };
    // A count changes on steps that write no field the promise names (a
    // create of another row, a call), so what decides them is not in the
    // slice of named fields: the status, which decides most of them, stays.
    let promise = promise.map(|mut p| {
        if !counters.is_empty() && p.status_field.is_none() {
            p.status_field = status_field.clone();
        }
        p
    });
    let status_tracked = match &promise {
        None => true,
        Some(p) => p.status_field.is_some(),
    };
    let states: Vec<String> = if status_tracked {
        entity.states.iter().map(|s| s.name.clone()).collect()
    } else {
        vec![PRESENT.into()]
    };
    let tables = ir
        .transition_tables
        .iter()
        .filter(|t| t.entity == entity.name && promise.is_none())
        .map(|t| {
            t.predecessors
                .iter()
                .map(|(to, from)| (to.clone(), from.iter().cloned().collect()))
                .collect()
        })
        .collect();
    let rows = match target {
        Target::Promise(p) if p.rows.len() == 2 => rows.max(2),
        _ => 1,
    };
    // The relations a model of several rows tracks: those the promise names,
    // and those an exact read of the entity filters on.
    let refs: Vec<String> = if rows > 1 {
        let mut named = BTreeSet::new();
        if let Target::Promise(p) = target {
            p.fields(&mut named);
        }
        for process in &ir.processes {
            exact_read_fields(&process.body, &entity.name, &mut named);
        }
        entity
            .relations
            .iter()
            .filter(|r| named.contains(&r.field))
            .map(|r| r.field.clone())
            .collect()
    } else {
        Vec::new()
    };
    let mut mutable = BTreeSet::new();
    for process in &ir.processes {
        mutated(&process.body, &mut mutable);
    }
    let mut keys = Vec::new();
    let mut shared = Shared::default();
    let mut procs = Vec::new();
    let enums: BTreeMap<String, Vec<String>> = entity
        .fields
        .iter()
        .filter(|f| !f.values.is_empty() && nums.contains(&f.name))
        .map(|f| (f.name.clone(), f.values.clone()))
        .collect();
    // Code the extractor cannot follow may give any field a value: then no
    // field waits for a write (the extractor leaves `set_later` empty there,
    // and a hand-written IR is held to the same rule).
    let havoc = ir
        .processes
        .iter()
        .any(|p| has_havoc(&p.body, &entity.name));
    let set_later: Vec<String> = if havoc {
        Vec::new()
    } else {
        entity.set_later.clone()
    };
    // A provider acts once per row; the model of several rows holds no
    // phantom state per row, so there what it says is any value, as if
    // nothing were declared.
    let providers: Vec<&Provider> = ir
        .providers
        .iter()
        .filter(|p| p.entity == entity.name && rows == 1)
        .collect();
    let read = match target {
        Target::Promise(p) => {
            let mut read = BTreeSet::new();
            if let Rule::Holds(holds) = &p.rule {
                holds.providers(&mut read);
            }
            read
        }
        Target::Status => BTreeSet::new(),
    };
    // The related row a promise reads (`j.queue.status`).
    let parent = match target {
        Target::Promise(UserPromise {
            rule: Rule::Holds(holds),
            ..
        }) => holds.vias().into_iter().next().and_then(|fk| {
            let rel = entity.relations.iter().find(|r| r.field == fk)?;
            let other = ir.entities.iter().find(|e| e.name == rel.entity)?;
            Some(ParentModel {
                entity: other.name.clone(),
                fk,
                states: other.states.iter().map(|s| s.name.clone()).collect(),
                starts_absent: ir.processes.iter().any(|p| {
                    has_havoc(&p.body, &other.name) || creates_entity(&p.body, &other.name)
                }),
                default: other.default.clone(),
            })
        }),
        Target::Status => None,
        Target::Promise(_) => None,
    };
    let mode = Mode {
        promise: promise.is_some(),
        status: status_tracked,
        nums: &nums,
        unit: Unit { scale, step },
        refs: &refs,
        multi: rows > 1,
        enums: &enums,
        set_later: &set_later,
        lease: lease.as_ref(),
        providers: &providers,
        rewritten,
        parent: parent.as_ref(),
        counters: &counters,
        children: &children,
        outbox: outbox.as_ref(),
        bound,
    };
    // A havoc may take a lease for the run it is in: a lease's model
    // collapses nothing.
    let mut collapsing = (collapse && lease.is_none()).then(Collapse::default);
    for (i, process) in ir.processes.iter().enumerate() {
        let mut c = ProcCompiler::new(ir, entity, &states, &mut keys, &mut shared, &mutable, mode);
        c.delivery = process
            .delivery
            .as_ref()
            .filter(|d| outbox.as_ref().is_some_and(|o| o.entity == d.entity));
        c.index(&process.body, None);
        if let Some(proc) = c.finish(i + 1, process)? {
            match &mut collapsing {
                Some(collapse) => collapse.push(&mut procs, proc),
                None => procs.push(proc),
            }
        }
    }
    let mut collapsed = collapsing.map_or_else(Vec::new, |c| c.finish(&mut procs));
    // Like the collapse, only for `check` (a trace of `conform` names every
    // statement it ran).
    let havoc = (collapse
        && lease.is_none()
        && rows == 1
        && parent.is_none()
        && counters.is_empty()
        && subsumable(&procs))
    .then(|| subsume(&mut procs, &mut collapsed))
    .flatten();
    // A provider is in the model when the promise reads what it did, or
    // when a step hears from it honestly about the tracked row. Otherwise
    // what it says is any value, which needs no state.
    let mut heard = BTreeSet::new();
    for proc in &procs {
        for action in &proc.actions {
            for m in &action.micro {
                if let Micro::Hear {
                    from: Heard::Callback { provider } | Heard::Answer { provider },
                    ..
                } = m
                {
                    heard.insert(provider.clone());
                }
            }
        }
    }
    let providers = providers
        .iter()
        .filter(|p| read.contains(&p.name) || heard.contains(&p.name))
        .map(|p| ModelProvider {
            name: p.name.clone(),
            outcomes: p.outcomes.clone(),
            at: p.at.clone(),
        })
        .collect();
    let stmts = || procs.iter().flat_map(|p| p.stmts.iter());
    // Whether some statement claims a delivered message's id, and whether
    // some statement writes or reads messages.
    let marks_or_msgs = (
        stmts().any(|s| matches!(s.kind, StmtKind::Claim { .. })),
        stmts().any(|s| {
            matches!(
                s.kind,
                StmtKind::Message | StmtKind::MsgHavoc | StmtKind::Claim { .. }
            )
        }) || procs.iter().any(|p| {
            p.actions.iter().any(|a| {
                a.micro.iter().any(|m| {
                    matches!(
                        m,
                        Micro::Hear {
                            from: Heard::Delivered,
                            ..
                        }
                    )
                })
            })
        }),
    );
    let has_tx = stmts().any(|s| s.in_tx);
    let has_atomic = stmts().any(|s| s.atomic);
    let has_born = stmts().any(|s| s.needs_born);
    let has_inputs = procs
        .iter()
        .any(|p| p.fields.iter().any(|f| f.kind == FieldKind::Input));
    let starts_absent = havoc.is_some()
        || stmts()
            .any(|s| !s.parent && matches!(s.kind, StmtKind::Create { .. } | StmtKind::Havoc));
    let used: BTreeSet<usize> = stmts().filter_map(|s| s.needs_set).collect();
    // Only the fields some statement finds the row by are kept; renumber.
    let renumber: BTreeMap<usize, usize> = used.iter().enumerate().map(|(n, o)| (*o, n)).collect();
    let set_later: Vec<String> = used.iter().map(|i| set_later[*i].clone()).collect();
    for proc in &mut procs {
        for stmt in &mut proc.stmts {
            stmt.needs_set = stmt.needs_set.and_then(|i| renumber.get(&i).copied());
            if let StmtKind::Write { sets, .. } = &mut stmt.kind {
                *sets = sets
                    .iter()
                    .filter_map(|i| renumber.get(i).copied())
                    .collect();
            }
        }
    }
    let terminal = if promise.is_none() {
        entity.terminal.iter().cloned().collect()
    } else {
        BTreeSet::new()
    };
    // Every literal a test, filter or value compares with, and one past it,
    // must be in the range, or a branch of the code (or the edge of the
    // promise) is never reached.
    let (values, beyond) = match &promise {
        None => (values, Vec::new()),
        Some(p) => {
            let mut lits = Vec::new();
            if let Some(holds) = &p.holds {
                promise_ints(holds, &mut lits);
            }
            // Every level of the lease's time field.
            if let Some(l) = &lease {
                lits.extend([0, l.max]);
            }
            for proc in &procs {
                proc_ints(proc, &mut lits);
            }
            // Every value of a tracked enum field.
            for values in enums.values() {
                lits.extend([0, values.len().saturating_sub(1) as i64]);
            }
            widen(values, &lits)
        }
    };
    let off_grid = if promise.is_some() {
        off_grid(ir, Unit { scale, step })
    } else {
        Vec::new()
    };
    Ok(Model {
        entity: entity.name.clone(),
        promise,
        off_grid,
        lease,
        nums,
        sliced,
        values,
        follow: values,
        beyond,
        scale,
        step,
        decimal,
        has_inputs,
        terminal,
        tables,
        starts_absent,
        has_tx,
        has_atomic,
        has_born,
        set_later,
        enums,
        keys: keys.into_iter().map(|(_, label)| label).collect(),
        instances,
        procs,
        states,
        rows,
        refs,
        ref_fns: shared.ref_fns,
        vlocks: shared.vlocks,
        slot_keys: shared.slot_keys,
        symmetry: false,
        providers,
        parent,
        cap: values.1.max(1) + 1,
        msgs: if outbox.is_some() && marks_or_msgs.1 {
            instances
        } else {
            0
        },
        marks: marks_or_msgs.0,
        counters,
        collapsed,
        havoc,
    })
}

/// Whether every havoc of the row in `procs` can run as one step of the
/// model ([`HavocStep`]), the model already being of one row, with no lease,
/// related row or counts. Each havoc then makes one choice, the row's new
/// status and tracked values: no row among several, no lease holder, no
/// count, and no connection to write through, since none is in a
/// transaction. None is in a loop: the walk past a havoc there may come back
/// to the loop's head, where it stops, so a run would lose the iteration
/// the havoc was in. The rest of a havoc's step reads nothing shared (no
/// provider's word, no transaction end after it), so the run may take that
/// rest earlier, in the step that goes past the havoc. A havoc outside a
/// transaction meets only what a run holds that the havoc step meets too:
/// it waits for the row lock to be free and runs in no other run's atomic
/// step.
fn subsumable(procs: &[Proc]) -> bool {
    let plain = procs.iter().flat_map(|p| &p.stmts).all(|s| match s.kind {
        StmtKind::Havoc => !s.in_tx && !s.parent && !s.in_loop,
        StmtKind::CountHavoc { .. } | StmtKind::MsgHavoc => false,
        _ => true,
    });
    let shared_after = |p: &Proc, a: &Action| {
        a.micro
            .iter()
            .skip_while(|m| {
                !matches!(m, Micro::Run { stmt, .. } if matches!(p.stmts[*stmt].kind, StmtKind::Havoc))
            })
            .any(|m| match m {
                Micro::Hear { from, .. } => !matches!(from, Heard::Any { .. }),
                Micro::TxEnd { .. } | Micro::Pause => true,
                _ => false,
            })
    };
    plain
        && procs
            .iter()
            .all(|p| !p.actions.iter().any(|a| shared_after(p, a)))
}

/// Takes every havoc of the row out of the runs ([`HavocStep`]): the steps
/// that run one, and the steps that stop before one. What is left of each
/// run are the paths that go past its havocs, which every run already had
/// (a havoc may do nothing: `ProcCompiler::walk`). A process left with only
/// reads, none in an atomic step, changes nothing and is dropped, with the
/// havoc-only processes it ran for. `None` when no run took a step at a havoc.
fn subsume(procs: &mut Vec<Proc>, collapsed: &mut Vec<(usize, String)>) -> Option<HavocStep> {
    let is_havoc = |s: &Stmt| matches!(s.kind, StmtKind::Havoc);
    let mut places = Vec::new();
    let mut dropped = Vec::new();
    procs.retain_mut(|proc| {
        let ran: BTreeSet<usize> = proc
            .actions
            .iter()
            .map(|a| a.stmt)
            .filter(|i| is_havoc(&proc.stmts[*i]))
            .collect();
        if ran.is_empty() {
            return true;
        }
        for &i in &ran {
            let s = &proc.stmts[i];
            if s.places.is_empty() {
                places.push(Place {
                    process: proc.id.clone(),
                    at: s.at.clone(),
                    via: s.via.clone(),
                });
            } else {
                places.extend(s.places.iter().cloned());
            }
        }
        // A step from a node runs that node's statement: the nodes before
        // a havoc are the `from` of the steps that run one.
        let before: BTreeSet<usize> = proc
            .actions
            .iter()
            .filter(|a| ran.contains(&a.stmt))
            .filter_map(|a| a.from)
            .collect();
        let stmts = &proc.stmts;
        proc.actions
            .retain(|a| !is_havoc(&stmts[a.stmt]) && a.to.is_none_or(|t| !before.contains(&t)));
        // A read holds no lock; one in a `Serializable` transaction stops
        // every other run.
        let changes = proc.actions.iter().any(|a| {
            let s = &stmts[a.stmt];
            s.atomic || !matches!(s.kind, StmtKind::Read { .. } | StmtKind::ReadMany { .. })
        });
        if !changes {
            dropped.push((proc.pid, proc.id.clone()));
        }
        changes
    });
    if places.is_empty() {
        return None;
    }
    // A havoc-only process ran for others; all of them are dropped with it.
    dropped.append(collapsed);
    dropped.sort();
    Some(HavocStep { places, dropped })
}

static EMPTY: BTreeSet<Loc> = BTreeSet::new();

/// The local field holding what the run's transaction added to the related
/// rows' number `field`, until it commits.
pub fn delta_field(field: &str) -> String {
    format!("dlt_{}", escape(field))
}

/// What the processes of one model share besides advisory keys.
#[derive(Default)]
struct Shared {
    ref_fns: Vec<(String, String)>,
    vlocks: Vec<String>,
    slot_keys: BTreeSet<usize>,
}

/// The relations an exact read of `entity` filters on.
fn exact_read_fields(ops: &[Op], entity: &str, out: &mut BTreeSet<String>) {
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
fn resolve_summaries<'i>(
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
fn mutated(ops: &[Op], out: &mut BTreeSet<(String, String)>) {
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

/// Which row a statement names, as far as one process can tell.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
enum Class {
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
    fn loop_id(&self) -> Option<usize> {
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
struct Named {
    class: Option<Class>,
    through: Option<String>,
}

#[derive(Debug, Clone)]
enum BindKind {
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
struct BindInfo {
    entity: String,
    kind: BindKind,
    /// Innermost loop the bind is made in.
    lp: Option<usize>,
}

type Assign = BTreeMap<Class, bool>;

/// What the model being compiled tracks.
#[derive(Clone, Copy)]
struct Mode<'m> {
    /// A user promise: no `known`, numeric tests and fields.
    promise: bool,
    /// The status is tracked (always, for the built-in promises).
    status: bool,
    /// The numeric fields tracked.
    nums: &'m [String],
    /// The unit values count (see `Model::scale`).
    unit: Unit,
    /// The relations tracked (several rows only).
    refs: &'m [String],
    /// Several rows.
    multi: bool,
    /// The tracked enum fields, with their values.
    enums: &'m BTreeMap<String, Vec<String>>,
    /// The entity's `set_later` fields, when the model honours them.
    set_later: &'m [String],
    /// The lease, for a lease's promise.
    lease: Option<&'m LeaseModel>,
    /// The providers declared for the entity.
    providers: &'m [&'m Provider],
    /// The statements that stand for statements on related rows.
    rewritten: &'m BTreeSet<Loc>,
    /// The related row the promise reads.
    parent: Option<&'m ParentModel>,
    /// The counts the promise reads.
    counters: &'m [Counter],
    /// For each counter of related rows: the entity its rows are of, the
    /// foreign key, and the field of the tracked row it references.
    children: &'m [(usize, String, String, String)],
    /// The outbox whose rows about the tracked row are messages: its entity,
    /// the foreign key naming the tracked row, the field that references,
    /// its unique fields, and the filters of the consumers fed by it.
    outbox: Option<&'m Outbox>,
    /// How far building the model may go; `None` outside `check`.
    bound: Option<Budget>,
}

/// An outbox the model holds messages of.
#[derive(Debug, Clone)]
struct Outbox {
    entity: String,
    fk: String,
    references: String,
    unique: Vec<String>,
    filters: Vec<BTreeMap<String, String>>,
}

impl Mode<'_> {
    /// Index of a tracked field in a row's record.
    fn tracked(&self, field: &str) -> Option<usize> {
        self.nums.iter().chain(self.refs).position(|f| f == field)
    }

    fn is_ref(&self, i: usize) -> bool {
        i >= self.nums.len()
    }
}

/// What makes two advisory keys equal: the function, then each part's text,
/// or the entity and field of the row it names.
type KeyId = (
    Option<String>,
    Vec<(Option<String>, Option<(String, String)>)>,
);

struct ProcCompiler<'m> {
    mode: Mode<'m>,
    /// Building went over the budget inside a loop: `finish` stops there.
    over: Option<Over>,
    ir: &'m Ir,
    shared: &'m mut Shared,
    mutable: &'m BTreeSet<(String, String)>,
    /// Several rows: the slot field of each row class, and the loop it is
    /// chosen in (`None`: when the run starts; picked classes are set by
    /// their read).
    slots: BTreeMap<Class, (String, Option<usize>)>,
    /// Inputs that name rows (ids).
    id_inputs: BTreeSet<String>,
    /// The isolation of each transaction around the statement being
    /// specialized, outermost first.
    tx_iso: Vec<Isolation>,
    /// Input names the process uses: their field, and the loop they are new
    /// in (`None`: fixed for the run).
    inputs: BTreeMap<String, (String, Option<usize>)>,
    /// Local fields holding numeric fields reads saw.
    num_fields: BTreeSet<String>,
    entity: &'m Entity,
    generated: BTreeSet<String>,
    states: &'m [String],
    keys: &'m mut Vec<(KeyId, String)>,
    binds: BTreeMap<String, BindInfo>,
    loops: usize,
    /// Loop id of each `for_each`, by its location and element.
    loop_ids: BTreeMap<(Loc, String), usize>,
    stmts: Vec<Stmt>,
    graph: Vec<G>,
    /// While a block is laid out: the node after it, by its label.
    after_block: BTreeMap<u32, usize>,
    /// Values each field can hold right after the statement that sets it.
    domains: BTreeMap<String, Vec<String>>,
    /// The process's callback link, when the provider calls it.
    callback: Option<&'m Callback>,
    /// Fields holding what a provider said, by the name of the value.
    heard: BTreeMap<String, String>,
    /// For a write of another entity with a filter on a row of this one
    /// (`queue: { status: ACTIVE }`), by the write's bind: the read that
    /// stands for the filter's look at that row, and the filter.
    related: BTreeMap<String, Vec<(String, Related)>>,
    /// The outbox the process is fed by, when the model holds its messages.
    delivery: Option<&'m Delivery>,
}

#[derive(Debug, Clone)]
enum SNode {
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
struct Body {
    nodes: Vec<SNode>,
}

#[derive(Debug, Clone)]
enum G {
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

const END: usize = 0;

type Path = (Vec<Micro>, Option<usize>);

/// The paths from a node, by the node and the loop heads around it.
type Memo = BTreeMap<(usize, Vec<usize>), Rc<Vec<Path>>>;

/// A step before ids and resets: (from, statement, micro, to).
type RawStep = (Option<usize>, usize, Vec<Micro>, Option<usize>);

impl<'m> ProcCompiler<'m> {
    fn new(
        ir: &'m Ir,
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
            ir,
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
    fn delivered_class(&self) -> Option<Class> {
        let (d, ob) = (self.delivery?, self.mode.outbox?);
        Some(Class::Param {
            field: ob.references.clone(),
            value: format!("{}.{}", d.param, ob.fk),
        })
    }

    /// Whether the run is for a message about the tracked row.
    fn delivered_here(&self, assign: &Assign) -> bool {
        self.delivered_class()
            .is_some_and(|c| assign.get(&c).copied().unwrap_or(false))
    }

    fn provider(&self, name: &str) -> Option<&'m Provider> {
        self.mode.providers.iter().copied().find(|p| p.name == name)
    }

    /// Every value a provider's word can be when nothing is trusted.
    fn any_word(provider: &Provider) -> Vec<String> {
        let mut values = provider.outcomes.clone();
        values.push(NOTHING.into());
        values.push(OTHER_OUTCOME.into());
        values
    }

    /// The provider whose answer or callback outcome `value` is, if any.
    fn word_of(&self, value: &str) -> Option<&'m Provider> {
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

    /// The field holding what a provider said, by the value's name.
    fn heard_field(&mut self, value: &str) -> String {
        let field = outcome_field(value);
        self.heard.insert(value.into(), field.clone());
        field
    }

    /// Where the word in `field` comes from under `assign`: honest about
    /// the tracked row, or any value.
    fn source(&self, provider: &Provider, row: &Row, assign: &Assign, answer: bool) -> Heard {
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
            Heard::Any {
                values: Self::any_word(provider),
            }
        }
    }

    fn mine(&self, entity: &str) -> bool {
        entity == self.entity.name
    }

    /// The entity of the related row the promise reads (`Model::parent`).
    fn is_parent(&self, entity: &str) -> bool {
        self.mode.parent.is_some_and(|p| p.entity == entity)
    }

    /// A row of the related entity a statement names: `par` or not, a
    /// choice per name fixed for the run. A name nobody can name again
    /// (`"?"`, or rooted at a bind made in a loop) is no class: chosen at
    /// the statement.
    fn related_named(&self, row: &Row) -> Named {
        let none = Named {
            class: None,
            through: None,
        };
        let Row::Unique { value, .. } = row else {
            return none;
        };
        if value == "?" {
            return none;
        }
        let root = self
            .binds
            .iter()
            .filter(|(b, _)| value == b.as_str() || value.starts_with(&format!("{b}.")))
            .max_by_key(|(b, _)| b.len());
        if root.is_some_and(|(_, info)| info.lp.is_some()) {
            return none;
        }
        Named {
            class: Some(Class::Parent {
                value: value.clone(),
            }),
            through: None,
        }
    }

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

    /// The related entity's statuses a filter on it matches.
    fn parent_statuses(&self, filter: &Where) -> Vec<String> {
        let Some(p) = self.mode.parent else {
            return Vec::new();
        };
        p.states
            .iter()
            .filter(|s| match filter {
                Where::Any | Where::SameAs(_) => true,
                Where::In(set) => set.contains(s),
                Where::NotIn(set) => !set.contains(s),
            })
            .cloned()
            .collect()
    }

    fn parent_stmt(kind: StmtKind, at: &Loc, via: &[Loc]) -> SNode {
        let mut node = Self::stmt(kind, at, via);
        if let SNode::Stmt(stmt) = &mut node {
            stmt.parent = true;
        }
        node
    }

    /// Records every bind and loop of the body.
    fn index(&mut self, ops: &[Op], lp: Option<usize>) {
        for op in ops {
            match op {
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
    fn listed_source(&self, element: &str) -> Option<&str> {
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
        let root = self
            .binds
            .keys()
            .filter(|b| value == b.as_str() || value.starts_with(&format!("{b}.")))
            .max_by_key(|b| b.len());
        let Some(root) = root else {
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

    fn named_row(&self, row: &Row) -> Option<Named> {
        match row {
            Row::All => None,
            Row::Unique { field, value } => Some(self.resolve(field, value)),
        }
    }

    /// Every class the statements on this entity name, by loop (`None`: the
    /// whole run).
    fn classes(&self, ops: &[Op], out: &mut BTreeMap<Option<usize>, BTreeSet<Class>>) {
        for op in ops {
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
                Op::Create { entity, set, .. } => {
                    named.extend(self.parent_named(entity, set).into_iter().map(|(_, n)| n));
                }
                Op::Call { target, args, .. } => {
                    named.extend(self.call_named(target, args).into_iter().map(|(_, n)| n));
                }
                Op::Lock {
                    lock: Lock::Key { key },
                    ..
                } => named.extend(self.key_rows(key).unwrap_or_default()),
                Op::If {
                    then, otherwise, ..
                } => {
                    self.classes(then, out);
                    self.classes(otherwise, out);
                }
                Op::Transaction { body, .. }
                | Op::ForEach { body, .. }
                | Op::Block { body, .. } => self.classes(body, out),
                _ => {}
            }
            for n in named {
                if let Some(class) = n.class {
                    out.entry(class.loop_id()).or_default().insert(class);
                }
            }
        }
    }

    /// The rows a create names through foreign keys the model follows: per
    /// counter of rows of its entity (`Some(counter)`), and as an outbox row
    /// (`None`).
    fn parent_named(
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
    fn call_named(&self, target: &str, args: &BTreeMap<String, Val>) -> Vec<(usize, Named)> {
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
    fn key_rows(&self, key: &Key) -> Option<Vec<Named>> {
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

    fn key_index(&mut self, key: &Key) -> usize {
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

    fn statuses(&self, filter: &Where) -> Vec<String> {
        self.states
            .iter()
            // A model without the status drops filters on it: they only
            // match more rows.
            .filter(|s| {
                !self.mode.status
                    || match filter {
                        Where::Any => true,
                        Where::In(set) => set.contains(s),
                        Where::NotIn(set) => !set.contains(s),
                        // Any status, as far as the filter alone says; the
                        // write keeps the bind's (`StmtKind::Write::same_as`).
                        Where::SameAs(_) => true,
                    }
            })
            .cloned()
            .collect()
    }

    fn vals_list(&self, vals: &Vals) -> Vec<String> {
        match vals {
            Vals::One(s) => vec![s.clone()],
            Vals::Set(v) => v.clone(),
            Vals::Any | Vals::Keep => self.states.to_vec(),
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

    /// The `set_later` field a class finds its row by, if any.
    fn set_later_of(&self, class: &Class) -> Option<usize> {
        match class {
            Class::Param { field, .. } | Class::LoopParam { field, .. } => {
                self.mode.set_later.iter().position(|f| f == field)
            }
            Class::Picked { .. } | Class::Element { .. } | Class::Parent { .. } => None,
        }
    }

    /// The value of a label of enum `field`: its index.
    fn label(&self, field: Option<&str>, label: &str) -> NExpr {
        field
            .and_then(|f| self.mode.enums.get(f))
            .and_then(|values| values.iter().position(|v| v == label))
            .map_or(NExpr::Any, |i| NExpr::Lit(i as i64))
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

    /// Whether a row class is the tracked row under `assign` (`None`: the
    /// row is chosen afresh at the statement).
    fn tracked(assign: &Assign, named: &Named) -> Option<bool> {
        named
            .class
            .as_ref()
            .map(|c| assign.get(c).copied().unwrap_or(false))
    }

    /// The field holding what a bind saw of the tracked row, when the bind
    /// can be the tracked row under `assign`.
    fn field_of(&self, bind: &str, assign: &Assign) -> Option<String> {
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
        let root = self
            .binds
            .keys()
            .filter(|b| name == b.as_str() || name.starts_with(&format!("{b}.")))
            .max_by_key(|b| b.len())
            .cloned();
        let Some(root) = root else {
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
            Val::Label { label } => self.label(field, label),
            other => self.nexpr(other, assign),
        }
    }

    fn input(&mut self, name: &str, lp: Option<usize>) -> String {
        let field = input_field(name);
        self.inputs.insert(name.into(), (field.clone(), lp));
        field
    }

    /// Several rows: the local field saying which row `class` is.
    fn slot_field(&mut self, class: &Class) -> String {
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
    fn slots_chosen_in(&self, lp: Option<usize>) -> Vec<String> {
        self.slots
            .values()
            .filter(|(_, l)| *l == lp)
            .map(|(f, _)| f.clone())
            .collect()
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
        let root = self
            .binds
            .keys()
            .filter(|b| name == b.as_str() || name.starts_with(&format!("{b}.")))
            .max_by_key(|b| b.len())
            .cloned();
        let Some(root) = root else {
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
                let Some(other) = self.ir.entities.iter().find(|e| e.name == info.entity) else {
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
                Some(_) => PCond::Outcome {
                    field: self.heard_field(value),
                    negated: *negated,
                    values: outcomes
                        .iter()
                        .map(|o| o.clone().unwrap_or_else(|| NOTHING.into()))
                        .collect(),
                },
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
            stmt.needs_set = self.set_later_of(class);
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

    /// Where the commit pause of a transaction is reported: its last statement.
    fn stmts_at(&self, body: &[SNode]) -> Loc {
        fn last(block: &[SNode]) -> Option<&Loc> {
            block.iter().rev().find_map(|n| match n {
                SNode::Stmt(s) => Some(&s.at),
                SNode::If {
                    then, otherwise, ..
                } => last(otherwise).or_else(|| last(then)),
                SNode::Tx { body, .. } => last(body),
                SNode::Loop {
                    untracked, tracked, ..
                } => untracked
                    .iter()
                    .chain(tracked.iter().flat_map(|(_, _, b)| b))
                    .find_map(|b| last(&b.nodes)),
                SNode::Block { body, .. } => last(body),
                SNode::Throw | SNode::Hear { .. } | SNode::Leave(_) => None,
            })
        }
        last(body).cloned().unwrap_or(Loc {
            file: String::new(),
            line: 0,
            column: 0,
        })
    }

    fn specialize(&mut self, ops: &[Op], assign: &Assign) -> Vec<SNode> {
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
                        let mut domain = match &to {
                            Vals::One(s) => vec![s.clone()],
                            Vals::Set(v) => v.clone(),
                            Vals::Any | Vals::Keep => p.states.clone(),
                        };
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
                    out.push(Self::stmt(StmtKind::Create { status, set, stamp }, at, via));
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
                    // A snapshot older than the statement (`repeatable_read`,
                    // `snapshot`, or a level nobody knows) may miss a row
                    // committed since the transaction began, even behind a
                    // lock.
                    let fresh = self.tx_iso.first().is_none_or(|i| {
                        matches!(
                            i,
                            Isolation::ReadCommitted
                                | Isolation::ReadUncommitted
                                | Isolation::Serializable
                        )
                    });
                    let mut whole =
                        *exact && fresh && mode.multi && (mode.status || *filter == Where::Any);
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
                    let fresh = self.tx_iso.first().is_none_or(|i| {
                        matches!(
                            i,
                            Isolation::ReadCommitted
                                | Isolation::ReadUncommitted
                                | Isolation::Serializable
                        )
                    });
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
                            Some(true) => whole = *exact && fresh && self.mode.status,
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
                        let mut domain = self.vals_list(&to);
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
                    let Some(target) = self.ir.entities.iter().find(|e| e.name == *entity) else {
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
                            self.ir.entities.iter().any(|e| {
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
                    if has_stmt(&body) {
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

    fn add(&mut self, node: G) -> usize {
        self.graph.push(node);
        self.graph.len() - 1
    }

    /// Lays out a block before `next`; returns its entry node.
    fn flatten(&mut self, block: &[SNode], next: usize, tx: Option<bool>) -> usize {
        let mut next = next;
        for node in block.iter().rev() {
            next = match node {
                SNode::Stmt(stmt) => {
                    let mut stmt = stmt.clone();
                    stmt.in_tx = tx.is_some();
                    stmt.atomic = tx == Some(true);
                    self.stmts.push(stmt);
                    let stmt = self.stmts.len() - 1;
                    self.add(G::Stmt { stmt, next })
                }
                SNode::If {
                    cond,
                    at,
                    then,
                    otherwise,
                } => {
                    let then = self.flatten(then, next, tx);
                    let otherwise = self.flatten(otherwise, next, tx);
                    self.add(G::Branch {
                        cond: cond.clone(),
                        at: at.clone(),
                        then,
                        otherwise,
                    })
                }
                SNode::Tx { atomic, body } => {
                    let mut end = self.add(G::TxEnd {
                        atomic: *atomic,
                        next,
                    });
                    // A transaction with pending changes to related rows'
                    // numbers commits in a step of its own: they take no
                    // lock, so another transaction may hold pending changes
                    // too, and read the numbers between this one's last
                    // statement and its commit. (A serializable one is one
                    // step: the database aborts one of two that conflict.)
                    // A call is seen at once, before the commit, so the same
                    // holds for a transaction that makes one.
                    if creates(body) || calls(body) || (!*atomic && writes_related(body)) {
                        self.stmts.push(Stmt {
                            kind: StmtKind::Commit {
                                serializable: *atomic,
                            },
                            at: self.stmts_at(body),
                            via: vec![],
                            in_tx: true,
                            atomic: false,
                            needs_born: false,
                            needs_set: None,
                            parent: false,
                            in_loop: false,
                            places: Vec::new(),
                        });
                        let stmt = self.stmts.len() - 1;
                        end = self.add(G::Stmt { stmt, next: end });
                    }
                    self.flatten(body, end, Some(*atomic))
                }
                SNode::Throw => self.add(G::Throw { tx }),
                SNode::Block { label, body } => {
                    let outer = self.after_block.insert(*label, next);
                    let entry = self.flatten(body, next, tx);
                    match outer {
                        Some(n) => self.after_block.insert(*label, n),
                        None => self.after_block.remove(label),
                    };
                    entry
                }
                // Never out of a loop or a transaction (`ir::Op::Block`).
                SNode::Leave(label) => self.after_block[label],
                SNode::Hear { field, from } => self.add(G::Hear {
                    field: field.clone(),
                    from: from.clone(),
                    next,
                }),
                SNode::Loop {
                    resets,
                    choose,
                    untracked,
                    tracked,
                } => {
                    // (untracked)* [tracked (untracked)*]: a row is listed once.
                    let after = self.loop_of(untracked, resets, choose, next, tx);
                    match tracked {
                        Some((field, filter, bodies)) => {
                            let mut options = vec![after];
                            for body in bodies {
                                let next = self.flatten(&body.nodes, after, tx);
                                options.push(self.add(G::IterStart {
                                    resets: resets.clone(),
                                    choose: choose.clone(),
                                    element: Some((field.clone(), filter.clone())),
                                    next,
                                }));
                            }
                            let middle = self.add(G::Choice { options });
                            self.loop_of(untracked, resets, choose, middle, tx)
                        }
                        None => after,
                    }
                }
            };
        }
        next
    }

    /// Any number of iterations, each one of `bodies`, then `exit`.
    fn loop_of(
        &mut self,
        bodies: &[Body],
        resets: &[String],
        choose: &[String],
        exit: usize,
        tx: Option<bool>,
    ) -> usize {
        if bodies.is_empty() {
            return exit;
        }
        let head = self.add(G::LoopHead {
            iterate: vec![],
            exit,
        });
        let mut iterate = Vec::new();
        for body in bodies {
            let first = self.stmts.len();
            let next = self.flatten(&body.nodes, head, tx);
            self.stmts[first..]
                .iter_mut()
                .for_each(|s| s.in_loop = true);
            iterate.push(self.add(G::IterStart {
                resets: resets.to_vec(),
                choose: choose.to_vec(),
                element: None,
                next,
            }));
        }
        if let G::LoopHead { iterate: slot, .. } = &mut self.graph[head] {
            *slot = iterate;
        }
        head
    }

    /// Every local path from `node` to the next statement or the end of the
    /// run, each once. An opaque test that narrows nothing leaves no mark on
    /// a path (its guard is `TRUE` and it sets nothing), so the two ways
    /// past it are one when they meet again: the paths from each node are
    /// computed once (`docs/model.md`, "Paths"), not once per way to it,
    /// which on code full of such tests would be exponential.
    fn paths(&self, node: usize) -> Vec<Path> {
        let mut memo = BTreeMap::new();
        let paths = self.walk(node, &mut BTreeSet::new(), &mut memo);
        drop(memo);
        Rc::try_unwrap(paths).unwrap_or_else(|p| (*p).clone())
    }

    /// The paths from `node`, with `heads` the loop heads the path is in an
    /// iteration of, memoized by both.
    fn walk(&self, node: usize, heads: &mut BTreeSet<usize>, memo: &mut Memo) -> Rc<Vec<Path>> {
        let key = (node, heads.iter().copied().collect::<Vec<_>>());
        if let Some(paths) = memo.get(&key) {
            return paths.clone();
        }
        let mut out = Vec::new();
        // The paths from `next`, after `pre`. Two ways that leave the same
        // mark (none) may reach the same path: it is kept once.
        let then = |out: &mut Vec<Path>,
                    pre: Vec<Micro>,
                    next: usize,
                    heads: &mut BTreeSet<usize>,
                    memo: &mut Memo| {
            for (m, to) in self.walk(next, heads, memo).iter() {
                let path = (pre.iter().chain(m).cloned().collect::<Vec<_>>(), *to);
                if !pre.is_empty() || !out.contains(&path) {
                    out.push(path);
                }
            }
        };
        match &self.graph[node] {
            G::End => out.push((Vec::new(), None)),
            G::Stmt { stmt, next } => {
                let mut stop = Vec::new();
                if matches!(
                    self.stmts[*stmt].kind,
                    StmtKind::Commit { serializable: true }
                ) {
                    stop.push(Micro::Pause);
                }
                out.push((stop, Some(node)));
                if matches!(self.stmts[*stmt].kind, StmtKind::Havoc) {
                    // Code the extractor cannot follow may also do nothing.
                    then(&mut out, Vec::new(), *next, heads, memo);
                }
            }
            G::Branch {
                cond,
                at,
                then: yes,
                otherwise,
            } => {
                for (value, next) in [(true, *yes), (false, *otherwise)] {
                    let narrows = self.narrows(cond, value);
                    let pre = if *cond == PCond::Opaque && narrows.is_empty() {
                        Vec::new()
                    } else {
                        vec![Micro::Branch {
                            cond: cond.clone(),
                            value,
                            narrows,
                            at: at.clone(),
                        }]
                    };
                    then(&mut out, pre, next, heads, memo);
                }
            }
            G::TxEnd { atomic, next } => {
                let pre = vec![Micro::TxEnd {
                    atomic: *atomic,
                    commit: true,
                }];
                then(&mut out, pre, *next, heads, memo);
            }
            G::Throw { tx } => {
                let mut m = Vec::new();
                if let Some(atomic) = tx {
                    m.push(Micro::TxEnd {
                        atomic: *atomic,
                        commit: false,
                    });
                }
                m.push(Micro::Throw);
                out.push((m, None));
            }
            G::LoopHead { iterate, exit } => {
                // An iteration that comes back to the head without running a
                // statement did nothing: skipping it is the same behaviour.
                if heads.insert(node) {
                    for next in iterate {
                        then(&mut out, Vec::new(), *next, heads, memo);
                    }
                    // Leaving the loop is not coming back to it: after an
                    // exit, an enclosing loop may start a new iteration (past
                    // a commit) and enter this one again. Cycles that run no
                    // statement still end, at the enclosing head.
                    heads.remove(&node);
                    then(&mut out, Vec::new(), *exit, heads, memo);
                }
            }
            G::IterStart {
                resets,
                choose,
                element,
                next,
            } => {
                let pre = vec![Micro::IterStart {
                    resets: resets.clone(),
                    choose: choose.clone(),
                    element: element.clone(),
                }];
                then(&mut out, pre, *next, heads, memo);
            }
            G::Choice { options } => {
                for next in options {
                    then(&mut out, Vec::new(), *next, heads, memo);
                }
            }
            G::Hear { field, from, next } => {
                let pre = vec![Micro::Hear {
                    field: field.clone(),
                    from: from.clone(),
                }];
                then(&mut out, pre, *next, heads, memo);
            }
        }
        let out = Rc::new(out);
        memo.insert(key, out.clone());
        out
    }

    /// For each field a condition tests: the statuses the tracked row may
    /// have had for the condition to take `value`, when that rules some out
    /// and a missing row could not have taken the branch.
    fn narrows(&self, cond: &PCond, value: bool) -> Vec<(String, Vec<String>)> {
        // `known` serves `no-stale-transition` alone.
        if self.mode.promise {
            return vec![];
        }
        let mut fields = BTreeSet::new();
        cond.fields(&mut fields);
        // What a provider said tells nothing about the status.
        let fields: Vec<String> = fields
            .into_iter()
            .filter(|f| !self.heard.values().any(|h| h == f))
            .collect();
        let domains: Vec<Vec<String>> = fields
            .iter()
            .map(|f| self.domains.get(f).cloned().unwrap_or_default())
            .collect();
        if domains.iter().any(Vec::is_empty) {
            return vec![];
        }
        let mut allowed: Vec<BTreeSet<String>> = vec![BTreeSet::new(); fields.len()];
        let mut combo = vec![0usize; fields.len()];
        loop {
            let vals: BTreeMap<&str, &str> = fields
                .iter()
                .zip(&combo)
                .enumerate()
                .map(|(j, (f, &c))| (f.as_str(), domains[j][c].as_str()))
                .collect();
            if kleene(cond, &vals).is_none_or(|v| v == value) {
                for (j, &c) in combo.iter().enumerate() {
                    allowed[j].insert(domains[j][c].clone());
                }
            }
            let mut j = 0;
            while j < combo.len() {
                combo[j] += 1;
                if combo[j] < domains[j].len() {
                    break;
                }
                combo[j] = 0;
                j += 1;
            }
            if j == combo.len() {
                break;
            }
        }
        let mut out = Vec::new();
        // A field that holds `none` or `other` when the branch is taken says
        // nothing about the status; the step checks that before narrowing.
        for (field, allowed) in fields.iter().zip(allowed) {
            let statuses: Vec<String> = self
                .states
                .iter()
                .filter(|s| allowed.contains(*s))
                .cloned()
                .collect();
            if statuses.len() < self.states.len() {
                out.push((field.clone(), statuses));
            }
        }
        out
    }

    /// Each outcome a statement can have, and whether the run throws right
    /// after it.
    fn outcomes(stmt: &Stmt) -> Vec<(Outcome, bool)> {
        match &stmt.kind {
            StmtKind::Create { .. } | StmtKind::ReadMany { .. } => {
                vec![(Outcome::Hit, false), (Outcome::Miss, false)]
            }
            StmtKind::Read {
                throws,
                other: true,
                ..
            } => vec![(Outcome::Other, false), (Outcome::Miss, *throws)],
            StmtKind::Read { throws, .. } | StmtKind::Write { throws, .. } => {
                vec![(Outcome::Hit, false), (Outcome::Miss, *throws)]
            }
            StmtKind::LockRow { throws, .. } => {
                vec![(Outcome::Locked, false), (Outcome::Miss, *throws)]
            }
            StmtKind::LockVal { sure: false, .. } => {
                vec![(Outcome::Locked, false), (Outcome::Miss, false)]
            }
            StmtKind::LockKey { .. } | StmtKind::LockVal { .. } => vec![(Outcome::Locked, false)],
            StmtKind::Commit { .. }
            | StmtKind::Child { .. }
            | StmtKind::Event { .. }
            | StmtKind::Message => vec![(Outcome::Hit, false)],
            StmtKind::Claim { .. } => vec![(Outcome::Hit, false), (Outcome::Miss, false)],
            StmtKind::Havoc | StmtKind::CountHavoc { .. } | StmtKind::MsgHavoc => {
                vec![(Outcome::Changed, false)]
            }
        }
    }

    fn uses_defs(&self, node: usize) -> (BTreeSet<String>, BTreeSet<String>) {
        let mut uses = BTreeSet::new();
        let mut defs = BTreeSet::new();
        match &self.graph[node] {
            G::Stmt { stmt, .. } => match &self.stmts[*stmt].kind {
                StmtKind::Read {
                    field,
                    nums,
                    filter,
                    throws,
                    slot,
                    pick,
                    matches,
                    ..
                } => {
                    defs.extend(field.clone());
                    defs.extend(nums.iter().map(|(_, f)| f.clone()));
                    if *throws && filter.len() < self.states.len() && !self.mode.promise {
                        uses.insert(KNOWN.into());
                    }
                    if *pick {
                        defs.extend(slot.clone());
                    } else {
                        uses.extend(slot.clone());
                    }
                    for (_, _, e) in matches {
                        e.fields(&mut uses);
                    }
                    uses.extend(self.read_deltas(&self.stmts[*stmt]));
                }
                StmtKind::LockRow { slot, .. } | StmtKind::LockKey { slot, .. } => {
                    uses.extend(slot.clone());
                }
                StmtKind::LockVal { value, .. } => value.fields(&mut uses),
                StmtKind::ReadMany { field, .. } => defs.extend(field.clone()),
                StmtKind::Write {
                    field,
                    matches,
                    set,
                    slot,
                    same_as,
                    stamp,
                    ..
                } => {
                    uses.extend(slot.clone());
                    if !self.mode.promise {
                        uses.insert(KNOWN.into());
                    }
                    uses.extend(same_as.clone());
                    // A fenced lease asks every write whether its run took
                    // the lease; a take records it.
                    if self.mode.lease.is_some_and(|l| l.kind == LeaseKind::Fenced) {
                        uses.insert(TOOK.into());
                        if *stamp == Some(Stamp::Now) {
                            defs.insert(TOOK.into());
                        }
                    }
                    for (_, _, e) in matches {
                        e.fields(&mut uses);
                    }
                    for (_, u) in set {
                        u.expr().fields(&mut uses);
                    }
                    defs.extend(field.clone());
                    let pending = self.write_deltas(&self.stmts[*stmt]);
                    uses.extend(pending.iter().cloned());
                    defs.extend(pending);
                }
                // Code the extractor cannot follow may write the row, and
                // take the lease, for the run it is in.
                StmtKind::Havoc if self.mode.lease.is_some_and(|l| l.kind == LeaseKind::Fenced) => {
                    uses.insert(TOOK.into());
                }
                StmtKind::Create { set, .. } => {
                    for (_, e) in set {
                        e.fields(&mut uses);
                    }
                }
                _ => {}
            },
            G::Branch { cond, .. } => {
                cond.fields(&mut uses);
                if !self.narrows(cond, true).is_empty() || !self.narrows(cond, false).is_empty() {
                    uses.insert(KNOWN.into());
                }
            }
            G::IterStart {
                resets,
                choose,
                element,
                ..
            } => {
                defs.extend(resets.iter().cloned());
                defs.extend(choose.iter().cloned());
                if let Some((field, _)) = element {
                    uses.insert(field.clone());
                    uses.insert(KNOWN.into());
                }
            }
            G::Hear { field, .. } => {
                defs.insert(field.clone());
            }
            // A commit counts the rows the run created, and adds its pending
            // changes to related rows' numbers; both it and a rollback
            // forget the latter.
            G::TxEnd { .. } => {
                for i in 0..self.mode.counters.len() {
                    uses.insert(pend_field(i));
                }
                let all = self.all_deltas();
                uses.extend(all.iter().cloned());
                defs.extend(all);
            }
            _ => {}
        }
        if let G::Stmt { stmt, .. } = &self.graph[node] {
            match &self.stmts[*stmt].kind {
                StmtKind::Child { counter } if self.stmts[*stmt].in_tx => {
                    uses.insert(pend_field(*counter));
                }
                StmtKind::Event { key: Some(e), .. } => e.fields(&mut uses),
                StmtKind::Claim { field } => {
                    uses.insert(DELIVERED.into());
                    defs.extend(field.clone());
                }
                _ => {}
            }
        }
        (uses, defs)
    }

    /// The pending-change fields a write on related rows keeps: one per
    /// number it changes, in a transaction.
    fn write_deltas(&self, stmt: &Stmt) -> Vec<String> {
        match &stmt.kind {
            StmtKind::Write {
                rewritten: true,
                set,
                ..
            } if stmt.in_tx => set
                .iter()
                .map(|(i, _)| delta_field(&self.mode.nums[*i]))
                .collect(),
            _ => Vec::new(),
        }
    }

    /// The pending-change fields a read of related rows' numbers adds to
    /// what it sees: those of its own transaction.
    fn read_deltas(&self, stmt: &Stmt) -> Vec<String> {
        let all = self.all_deltas();
        match &stmt.kind {
            StmtKind::Read {
                rewritten: true,
                nums,
                ..
            } if stmt.in_tx => nums
                .iter()
                .map(|(i, _)| delta_field(&self.mode.nums[*i]))
                .filter(|f| all.contains(f))
                .collect(),
            _ => Vec::new(),
        }
    }

    /// Every pending-change field of the process.
    fn all_deltas(&self) -> BTreeSet<String> {
        self.stmts
            .iter()
            .flat_map(|s| self.write_deltas(s))
            .collect()
    }

    fn successors(&self, node: usize) -> Vec<usize> {
        match &self.graph[node] {
            G::Stmt { next, .. }
            | G::TxEnd { next, .. }
            | G::IterStart { next, .. }
            | G::Hear { next, .. } => vec![*next],
            G::Branch {
                then, otherwise, ..
            } => vec![*then, *otherwise],
            G::LoopHead { iterate, exit } => iterate.iter().copied().chain([*exit]).collect(),
            G::Choice { options } => options.clone(),
            G::Throw { .. } | G::End => vec![],
        }
    }

    /// The fields each node may read before they are set again.
    fn liveness(&self) -> Vec<BTreeSet<String>> {
        let n = self.graph.len();
        let uds: Vec<_> = (0..n).map(|i| self.uses_defs(i)).collect();
        let mut live = vec![BTreeSet::new(); n];
        loop {
            let mut changed = false;
            for i in (0..n).rev() {
                let mut out: BTreeSet<String> = BTreeSet::new();
                for s in self.successors(i) {
                    out.extend(live[s].iter().cloned());
                }
                let (uses, defs) = &uds[i];
                let mut inn: BTreeSet<String> = out.difference(defs).cloned().collect();
                inn.extend(uses.iter().cloned());
                if inn != live[i] {
                    live[i] = inn;
                    changed = true;
                }
            }
            if !changed {
                return live;
            }
        }
    }

    /// What can follow one outcome of the statement at `node`.
    fn continuations(&self, node: usize, outcome: Outcome, throws: bool) -> Vec<Path> {
        let G::Stmt { stmt, next } = &self.graph[node] else {
            unreachable!("a statement node")
        };
        let run = Micro::Run {
            stmt: *stmt,
            outcome,
        };
        if throws {
            let mut m = vec![run];
            if self.stmts[*stmt].in_tx {
                m.push(Micro::TxEnd {
                    atomic: self.stmts[*stmt].atomic,
                    commit: false,
                });
            }
            m.push(Micro::Throw);
            return vec![(m, None)];
        }
        let mut out = Vec::new();
        if outcome == Outcome::Changed {
            // Code the extractor cannot follow may change the row again.
            out.push((vec![run.clone()], Some(node)));
        }
        for (mut m, to) in self.paths(*next) {
            m.insert(0, run.clone());
            out.push((m, to));
        }
        out
    }

    /// Whether building may go on, at a choice among `classes` classes of
    /// rows: one case per choice, each starting in a state of its own, so
    /// more cases than the budget's states is a model too large to build;
    /// so is one whose deadline passed.
    fn within(&self, classes: usize) -> Result<(), Over> {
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

    fn finish(mut self, pid: usize, process: &'m crate::ir::Process) -> Result<Option<Proc>, Over> {
        let (id, body) = (process.id.as_str(), process.body.as_slice());
        self.callback = process
            .callback
            .as_ref()
            .filter(|cb| self.provider(&cb.provider).is_some());
        let mut by_loop = BTreeMap::new();
        self.classes(body, &mut by_loop);
        let mut top_set = by_loop.remove(&None).unwrap_or_default();
        top_set.extend(self.delivered_class());
        let top: Vec<Class> = top_set.into_iter().collect();
        // Before the count of cases is computed, which 64 classes overflow.
        self.within(top.len())?;
        let mut entries = Vec::new();
        for bits in 0..(1u64 << top.len()) {
            self.within(top.len())?;
            let assign: Assign = top
                .iter()
                .enumerate()
                .map(|(i, c)| (c.clone(), bits & (1 << i) != 0))
                .collect();
            let mut block = self.specialize(body, &assign);
            if let Some(over) = self.over.take() {
                return Err(over);
            }
            if has_stmt(&block) {
                // A callback's outcome is what the provider says when the
                // run starts.
                if let Some(cb) = self.callback {
                    let provider = self.provider(&cb.provider).expect("filtered above");
                    let from = self.source(provider, &cb.row, &assign, false);
                    let field = outcome_field(&cb.outcome);
                    block.insert(0, SNode::Hear { field, from });
                }
                // A run fed by the outbox about the tracked row is for one
                // of its messages a committed transaction wrote.
                if self.delivered_here(&assign) {
                    block.insert(
                        0,
                        SNode::Hear {
                            field: DELIVERED.into(),
                            from: Heard::Delivered,
                        },
                    );
                }
                entries.push(self.flatten(&block, END, None));
            }
        }
        if entries.is_empty() {
            return Ok(None);
        }
        // The backward slice of a user promise: a process that writes
        // nothing the promise names (only reads or locks) changes no state
        // the promise is about. Leaving it out drops only its locks, which
        // adds interleavings and keeps the contract.
        let effects = self.stmts.iter().any(|s| {
            matches!(
                s.kind,
                StmtKind::Create { .. }
                    | StmtKind::Write { .. }
                    | StmtKind::Havoc
                    | StmtKind::Child { .. }
                    | StmtKind::Event { .. }
                    | StmtKind::Message
                    | StmtKind::Claim { .. }
                    | StmtKind::CountHavoc { .. }
                    | StmtKind::MsgHavoc
            )
        });
        if self.mode.promise && !effects {
            return Ok(None);
        }
        // Inputs fixed for the run take their values when it starts.
        let mut start: Vec<String> = self
            .inputs
            .values()
            .filter(|(_, lp)| lp.is_none())
            .map(|(f, _)| f.clone())
            .collect();
        start.extend(self.slots_chosen_in(None));
        let mut steps: Vec<RawStep> = Vec::new();
        for &entry in &entries {
            for (mut pre, target) in self.paths(entry) {
                if !start.is_empty() {
                    pre.insert(
                        0,
                        Micro::Choose {
                            fields: start.clone(),
                        },
                    );
                }
                // A run that reaches its end without a statement did nothing.
                let Some(t) = target else { continue };
                let G::Stmt { stmt, .. } = &self.graph[t] else {
                    unreachable!("paths stop at statements")
                };
                for (outcome, throws) in Self::outcomes(&self.stmts[*stmt]) {
                    for (post, to) in self.continuations(t, outcome, throws) {
                        let mut micro = pre.clone();
                        micro.extend(post);
                        steps.push((None, *stmt, micro, to));
                    }
                }
            }
        }
        // Steps from every statement node some step stops at.
        let mut todo: Vec<usize> = steps.iter().filter_map(|s| s.3).collect();
        let mut done = BTreeSet::new();
        while let Some(t) = todo.pop() {
            if !done.insert(t) {
                continue;
            }
            let G::Stmt { stmt, .. } = &self.graph[t] else {
                unreachable!("steps stop at statements")
            };
            for (outcome, throws) in Self::outcomes(&self.stmts[*stmt]) {
                for (micro, to) in self.continuations(t, outcome, throws) {
                    todo.extend(to);
                    steps.push((Some(t), *stmt, micro, to));
                }
            }
        }
        // The local record holds only the fields some step reads.
        let mut used = BTreeSet::new();
        let promise = self.mode.promise;
        // A run of a fenced lease remembers that it took the lease.
        if self.mode.lease.is_some_and(|l| l.kind == LeaseKind::Fenced)
            && self.stmts.iter().any(|s| {
                matches!(
                    s.kind,
                    StmtKind::Create {
                        stamp: Some(Stamp::Now | Stamp::Any),
                        ..
                    } | StmtKind::Write {
                        stamp: Some(Stamp::Now | Stamp::Any),
                        ..
                    } | StmtKind::Havoc
                )
            })
        {
            used.insert(TOOK.to_owned());
        }
        for (_, _, micro, _) in &steps {
            for m in micro {
                match m {
                    Micro::Branch { cond, narrows, .. } => {
                        cond.fields(&mut used);
                        if !narrows.is_empty() {
                            used.insert(KNOWN.to_owned());
                        }
                    }
                    Micro::IterStart {
                        element: Some((f, _)),
                        ..
                    } => {
                        used.insert(f.clone());
                        if !promise {
                            used.insert(KNOWN.to_owned());
                        }
                    }
                    Micro::Run { stmt, .. } => match &self.stmts[*stmt].kind {
                        StmtKind::Read {
                            slot,
                            pick: false,
                            matches,
                            ..
                        } => {
                            used.extend(slot.clone());
                            for (_, _, e) in matches {
                                e.fields(&mut used);
                            }
                        }
                        StmtKind::Read { matches, .. } => {
                            for (_, _, e) in matches {
                                e.fields(&mut used);
                            }
                        }
                        StmtKind::LockRow { slot, .. } | StmtKind::LockKey { slot, .. } => {
                            used.extend(slot.clone());
                        }
                        StmtKind::LockVal { value, .. } => value.fields(&mut used),
                        StmtKind::Write {
                            matches,
                            set,
                            slot,
                            same_as,
                            ..
                        } => {
                            used.extend(slot.clone());
                            used.extend(same_as.iter().cloned());
                            for (_, _, e) in matches {
                                e.fields(&mut used);
                            }
                            for (_, u) in set {
                                u.expr().fields(&mut used);
                            }
                            if !promise {
                                used.insert(KNOWN.to_owned());
                            }
                        }
                        StmtKind::Create { set, .. } => {
                            for (_, e) in set {
                                e.fields(&mut used);
                            }
                        }
                        StmtKind::Havoc if !promise => {
                            used.insert(KNOWN.to_owned());
                        }
                        StmtKind::Child { counter } if self.stmts[*stmt].in_tx => {
                            used.insert(pend_field(*counter));
                        }
                        StmtKind::Event { key: Some(e), .. } => e.fields(&mut used),
                        StmtKind::Claim { .. } => {
                            used.insert(DELIVERED.to_owned());
                        }
                        _ => {}
                    },
                    Micro::Hear {
                        from: Heard::Delivered,
                        ..
                    } => {
                        used.insert(DELIVERED.to_owned());
                    }
                    _ => {}
                }
            }
        }
        // A transaction's pending changes to related rows' numbers.
        used.extend(self.all_deltas());
        for stmt in &mut self.stmts {
            if let StmtKind::Read { field, .. }
            | StmtKind::ReadMany { field, .. }
            | StmtKind::Write { field, .. }
            | StmtKind::Claim { field } = &mut stmt.kind
                && field.as_ref().is_some_and(|f| !used.contains(f))
            {
                *field = None;
            }
            if let StmtKind::Read {
                nums, slot, pick, ..
            } = &mut stmt.kind
            {
                nums.retain(|(_, f)| used.contains(f));
                // A row nothing names again: the read finds any of them.
                if *pick && slot.as_ref().is_some_and(|f| !used.contains(f)) {
                    *slot = None;
                    *pick = false;
                }
            }
        }
        let live = self.liveness();
        let actions = steps
            .into_iter()
            .enumerate()
            .map(|(i, (from, stmt, mut micro, to))| {
                for m in &mut micro {
                    match m {
                        Micro::IterStart { resets, choose, .. } => {
                            resets.retain(|f| used.contains(f));
                            choose.retain(|f| used.contains(f));
                        }
                        Micro::Choose { fields } => fields.retain(|f| used.contains(f)),
                        _ => {}
                    }
                }
                micro.retain(|m| match m {
                    Micro::Choose { fields } => !fields.is_empty(),
                    // A word no test reads changes nothing, and an honest
                    // callback that waits for the provider only removes
                    // behaviours: both left out.
                    // A delivery stays: the run needs a message to exist.
                    Micro::Hear {
                        from: Heard::Delivered,
                        ..
                    } => true,
                    Micro::Hear { field, .. } => used.contains(field),
                    _ => true,
                });
                let resets = used
                    .iter()
                    .filter(|f| to.is_none_or(|t| !live[t].contains(*f)))
                    .cloned()
                    .collect();
                Action {
                    id: i + 1,
                    from,
                    stmt,
                    micro,
                    to,
                    resets,
                }
            })
            .collect();
        let fields = used
            .into_iter()
            .map(|name| {
                let kind = if name.starts_with("dlt_") {
                    FieldKind::Delta
                } else if name == KNOWN {
                    FieldKind::Known
                } else if name == TOOK {
                    FieldKind::Took
                } else if name.starts_with("m_") {
                    FieldKind::Listed
                } else if self.id_inputs.contains(&name) {
                    FieldKind::Id
                } else if self.slots.values().any(|(f, _)| *f == name) {
                    FieldKind::Slot
                } else if name == DELIVERED {
                    FieldKind::Msg
                } else if name.starts_with("pend") {
                    FieldKind::Pend
                } else if self.heard.values().any(|f| *f == name) || name.starts_with("o_") {
                    FieldKind::Outcome
                } else if self.inputs.values().any(|(f, _)| *f == name) {
                    FieldKind::Input
                } else if self.num_fields.contains(&name) {
                    FieldKind::Num
                } else {
                    FieldKind::Bind
                };
                Field { name, kind }
            })
            .collect();
        Ok(Some(Proc {
            pid,
            id: id.into(),
            stmts: self.stmts,
            fields,
            actions,
        }))
    }
}

/// A TLA+ field name for a bind: letters and digits as they are, `_` as
/// `__`, anything else as `_<hex>_`, so two binds never share a field.
/// The bind of the read that stands for the `i`-th relation filter of write
/// `bind` on this model's entity. `@` is in no name of the IR.
fn related_bind(bind: &str, i: usize) -> String {
    format!("{bind}@{i}")
}

fn bind_field(name: &str) -> String {
    format!("b_{}", escape(name))
}

/// The local field holding numeric field `field` of what read `bind` saw.
/// Distinct from every other field: an escaped name holds `_f_` only for
/// U+000F, which no name of the IR has.
fn num_field(bind: &str, field: &str) -> String {
    format!("{}_f_{}", bind_field(bind), escape(field))
}

/// The local field holding input `name`.
fn outcome_field(name: &str) -> String {
    format!("o_{}", escape(name))
}

fn input_field(name: &str) -> String {
    format!("i_{}", escape(name))
}

fn escape(name: &str) -> String {
    let mut out = String::new();
    for c in name.chars() {
        match c {
            c if c.is_ascii_alphanumeric() => out.push(c),
            '_' => out.push_str("__"),
            c => out.push_str(&format!("_{:x}_", c as u32)),
        }
    }
    out
}

fn listed_field(name: &str) -> String {
    let mut f = bind_field(name);
    f.replace_range(0..1, "m");
    f
}

/// How an advisory key reads in a report: `hashtext('account:' || Account.id)`.
pub fn key_label(key: &Key) -> String {
    let Key::Known { func, parts } = key else {
        return "an unknown key".into();
    };
    let body = parts
        .iter()
        .map(|p| match p {
            KeyPart::Text(t) => format!("'{t}'"),
            KeyPart::Row { row, field, .. } => format!("{row}.{field}"),
        })
        .collect::<Vec<_>>()
        .join(" || ");
    match func {
        Some(f) => format!("{f}({body})"),
        None => body,
    }
}

/// The range `declared` widened to each of `lits` and one past it, as far as
/// [`MAX_SPAN`] (or the declared width and a little more, when that is wider)
/// allows; the literals left without both neighbours in the range.
fn widen(declared: (i64, i64), lits: &[i64]) -> ((i64, i64), Vec<i64>) {
    let (mut lo, mut hi) = declared;
    let limit = MAX_SPAN.max(declared.1.saturating_sub(declared.0).saturating_add(4));
    let mut sorted: Vec<i64> = lits.to_vec();
    // Nearest literals first, so a far one does not crowd out near ones.
    sorted.sort_by_key(|n| {
        (n.saturating_sub(declared.0).abs()).min(n.saturating_sub(declared.1).abs())
    });
    for n in sorted {
        let (l, h) = (lo.min(n.saturating_sub(1)), hi.max(n.saturating_add(1)));
        if h.saturating_sub(l) <= limit {
            (lo, hi) = (l, h);
        }
    }
    // A literal needs its neighbours too: `x > 30` is never true in ..30.
    let beyond: BTreeSet<i64> = lits
        .iter()
        .copied()
        .filter(|n| n.saturating_sub(1) < lo || n.saturating_add(1) > hi)
        .collect();
    ((lo, hi), beyond.into_iter().collect())
}

/// The promise with its literals in units of `10^-scale`. The promises
/// file only accepts literals that are whole units of the fields they
/// compare with (`promises.rs`), so nothing is lost.
fn in_units(e: &Expr, unit: Unit) -> Expr {
    use crate::ir::Term;
    let term = |t: &Term| match t {
        Term::Int(n) => Term::Int(
            unit.int(*n)
                .expect("checked by the promises file or conform"),
        ),
        Term::Dec { dec } => Term::Int(
            unit.dec(dec)
                .expect("checked by the promises file or conform"),
        ),
        other => other.clone(),
    };
    // A count (of rows, of calls) is a number of things, never an amount in
    // units: neither it nor what it is compared with is scaled.
    let counted = |t: &Term| matches!(t, Term::Count { .. } | Term::Calls { .. });
    match e {
        Expr::Cmp { left, right, .. } if counted(left) || counted(right) => e.clone(),
        Expr::Cmp { left, op, right } => Expr::Cmp {
            left: term(left),
            op: *op,
            right: term(right),
        },
        Expr::Outcome { .. } => e.clone(),
        Expr::Not(e) => Expr::Not(Box::new(in_units(e, unit))),
        Expr::Ever(e) => Expr::Ever(Box::new(in_units(e, unit))),
        Expr::And(es) => Expr::And(es.iter().map(|e| in_units(e, unit)).collect()),
        Expr::Or(es) => Expr::Or(es.iter().map(|e| in_units(e, unit)).collect()),
    }
}

/// Whether every literal of a promise is a whole number of units of
/// `10^-scale`.
pub fn promise_fits(e: &Expr, unit: Unit) -> bool {
    use crate::ir::Term;
    match e {
        Expr::Cmp { left, right, .. }
            if [left, right]
                .iter()
                .any(|t| matches!(t, Term::Count { .. } | Term::Calls { .. })) =>
        {
            true
        }
        Expr::Cmp { left, right, .. } => [left, right].into_iter().all(|t| match t {
            Term::Int(n) => unit.int(*n).is_some(),
            Term::Dec { dec } => unit.dec(dec).is_some(),
            _ => true,
        }),
        Expr::Outcome { .. } => true,
        Expr::Not(e) | Expr::Ever(e) => promise_fits(e, unit),
        Expr::And(es) | Expr::Or(es) => es.iter().all(|e| promise_fits(e, unit)),
    }
}

/// Every literal of the processes that is not a whole number of units
/// of `10^-scale` (or does not fit): the model cannot hold it.
fn off_grid(ir: &Ir, unit: Unit) -> Vec<String> {
    fn walk(v: &serde_json::Value, unit: Unit, out: &mut BTreeSet<String>) {
        match v {
            serde_json::Value::Object(o) => {
                if let (1, Some(Ok(d))) = (
                    o.len(),
                    o.get("dec")
                        .map(|d| serde_json::from_value::<crate::ir::Dec>(d.clone())),
                ) {
                    if unit.dec(&d).is_none() {
                        out.insert(d.as_str().to_owned());
                    }
                    return;
                }
                o.values().for_each(|v| walk(v, unit, out));
            }
            serde_json::Value::Array(a) => a.iter().for_each(|v| walk(v, unit, out)),
            serde_json::Value::Number(n) => {
                if let Some(n) = n.as_i64()
                    && unit.int(n).is_none()
                {
                    out.insert(n.to_string());
                }
            }
            _ => {}
        }
    }
    // One process at a time: the whole IR as a JSON value would take
    // several times its memory on a large project.
    let mut out = BTreeSet::new();
    for process in &ir.processes {
        let process = serde_json::to_value(process).expect("IR serializes");
        walk(&process, unit, &mut out);
    }
    out.into_iter().collect()
}

fn promise_ints(e: &Expr, out: &mut Vec<i64>) {
    match e {
        Expr::Cmp { left, right, .. } => {
            for t in [left, right] {
                if let crate::ir::Term::Int(n) = t {
                    out.push(*n);
                }
            }
        }
        Expr::Outcome { .. } => {}
        Expr::Not(e) | Expr::Ever(e) => promise_ints(e, out),
        Expr::And(es) | Expr::Or(es) => es.iter().for_each(|e| promise_ints(e, out)),
    }
}

/// The fields a promise's model tracks: those it names, and every `Int`
/// field the filter (`match`) of a write tests when the write changes one
/// of them or the status the promise names, until the set closes. Such a
/// filter decides what the promise sees; left out, it would only match more
/// rows, and the model would show changes the code cannot make.
fn promise_fields(ir: &Ir, entity: &Entity, holds: &Expr) -> BTreeSet<String> {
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

/// The integer literals of a process's statements and tests.
fn proc_ints(proc: &Proc, out: &mut Vec<i64>) {
    let mut push = |e: &NExpr| {
        for a in e.atoms() {
            if let NExpr::Lit(n) = a {
                out.push(*n);
            }
        }
    };
    for s in &proc.stmts {
        match &s.kind {
            StmtKind::Create { set, .. } => set.iter().for_each(|(_, e)| push(e)),
            StmtKind::Write { matches, set, .. } => {
                matches.iter().for_each(|(_, _, e)| push(e));
                set.iter().for_each(|(_, u)| push(u.expr()));
            }
            _ => {}
        }
    }
    fn cond(c: &PCond, push: &mut dyn FnMut(&NExpr)) {
        match c {
            PCond::Cmp { left, right, .. } => {
                push(left);
                push(right);
            }
            PCond::Not(c) => cond(c, push),
            PCond::And(cs) | PCond::Or(cs) => cs.iter().for_each(|c| cond(c, push)),
            _ => {}
        }
    }
    for a in &proc.actions {
        for m in &a.micro {
            if let Micro::Branch { cond: c, .. } = m {
                cond(c, &mut push);
            }
        }
    }
}

/// The waits every `elapsed` test on `field` of a read compares with.
fn waits(ops: &[Op], field: &str, out: &mut Vec<i64>) {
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

/// Whether a block creates the row (directly, not in a nested transaction).
fn creates(block: &[SNode]) -> bool {
    block.iter().any(|n| match n {
        SNode::Stmt(s) => matches!(s.kind, StmtKind::Create { .. } | StmtKind::Havoc),
        SNode::If {
            then, otherwise, ..
        } => creates(then) || creates(otherwise),
        SNode::Loop {
            untracked, tracked, ..
        } => untracked
            .iter()
            .chain(tracked.iter().flat_map(|(_, _, b)| b))
            .any(|b| creates(&b.nodes)),
        SNode::Tx { body, .. } | SNode::Block { body, .. } => creates(body),
        SNode::Throw | SNode::Hear { .. } | SNode::Leave(_) => false,
    })
}

/// Some statement in `block` stands for a statement on related rows.
fn writes_related(block: &[SNode]) -> bool {
    block.iter().any(|n| match n {
        SNode::Stmt(s) => matches!(
            s.kind,
            StmtKind::Write {
                rewritten: true,
                ..
            }
        ),
        SNode::If {
            then, otherwise, ..
        } => writes_related(then) || writes_related(otherwise),
        SNode::Tx { body, .. } | SNode::Block { body, .. } => writes_related(body),
        SNode::Loop {
            untracked, tracked, ..
        } => untracked
            .iter()
            .chain(tracked.iter().flat_map(|(_, _, b)| b))
            .any(|b| writes_related(&b.nodes)),
        SNode::Throw | SNode::Hear { .. } | SNode::Leave(_) => false,
    })
}

/// Whether a block makes a call a promise counts.
fn calls(block: &[SNode]) -> bool {
    block.iter().any(|n| match n {
        SNode::Stmt(s) => matches!(s.kind, StmtKind::Event { .. }),
        SNode::If {
            then, otherwise, ..
        } => calls(then) || calls(otherwise),
        SNode::Loop {
            untracked, tracked, ..
        } => untracked
            .iter()
            .chain(tracked.iter().flat_map(|(_, _, b)| b))
            .any(|b| calls(&b.nodes)),
        SNode::Tx { body, .. } | SNode::Block { body, .. } => calls(body),
        SNode::Throw | SNode::Hear { .. } | SNode::Leave(_) => false,
    })
}

fn has_stmt(block: &[SNode]) -> bool {
    block.iter().any(|n| match n {
        SNode::Stmt(_) => true,
        SNode::If {
            then, otherwise, ..
        } => has_stmt(then) || has_stmt(otherwise),
        SNode::Loop {
            untracked, tracked, ..
        } => {
            untracked.iter().any(|b| has_stmt(&b.nodes))
                || tracked
                    .as_ref()
                    .is_some_and(|(_, _, bs)| bs.iter().any(|b| has_stmt(&b.nodes)))
        }
        SNode::Tx { body, .. } | SNode::Block { body, .. } => has_stmt(body),
        SNode::Throw | SNode::Hear { .. } | SNode::Leave(_) => false,
    })
}

/// Three-valued evaluation of a condition on field values: `None` when the
/// value depends on something the model does not know.
pub fn kleene(cond: &PCond, vals: &BTreeMap<&str, &str>) -> Option<bool> {
    match cond {
        // Numbers, time and what providers said are not in `vals`: only
        // status fields are.
        PCond::Opaque | PCond::Cmp { .. } | PCond::Elapsed { .. } | PCond::Outcome { .. } => None,
        PCond::Status {
            field,
            negated,
            states,
        } => match vals.get(field.as_str()).copied() {
            None | Some(UNKNOWN) => None,
            Some(NO_ROW) => Some(*negated),
            Some(s) => Some(states.iter().any(|x| x == s) != *negated),
        },
        PCond::Matched(field) => match vals.get(field.as_str()).copied() {
            None | Some(UNKNOWN) => None,
            Some(NO_ROW) => Some(false),
            Some(_) => Some(true),
        },
        PCond::Not(c) => kleene(c, vals).map(|v| !v),
        PCond::And(cs) => {
            let mut unknown = false;
            for c in cs {
                match kleene(c, vals) {
                    Some(false) => return Some(false),
                    None => unknown = true,
                    Some(true) => {}
                }
            }
            if unknown { None } else { Some(true) }
        }
        PCond::Or(cs) => {
            let mut unknown = false;
            for c in cs {
                match kleene(c, vals) {
                    Some(true) => return Some(true),
                    None => unknown = true,
                    Some(false) => {}
                }
            }
            if unknown { None } else { Some(false) }
        }
    }
}

/// Whether a body runs code the extractor cannot follow on `entity`.
/// Whether some statement of `ops` creates a row of `entity`.
fn creates_entity(ops: &[Op], entity: &str) -> bool {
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

fn has_havoc(ops: &[Op], entity: &str) -> bool {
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

#[cfg(test)]
mod tests {
    use super::bind_field;

    #[test]
    fn two_binds_never_share_a_field() {
        let names = ["order_2", "order#2", "due[]", "due__", "a_b", "a__b"];
        let fields: std::collections::BTreeSet<String> =
            names.iter().map(|n| bind_field(n)).collect();
        assert_eq!(fields.len(), names.len(), "{fields:?}");
    }
}
