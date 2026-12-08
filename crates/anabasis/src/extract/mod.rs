//! TypeScript + the data model in, IR out.
//!
//! The extractor finds the entry points (controller routes, Kafka and BullMQ
//! handlers, crons) and runs each one symbolically: services and helpers are
//! inlined, values are tracked only as far as they matter for a status
//! (literals, enum members, the process inputs, what a read returned), and
//! every database statement on a tracked entity becomes an operation.
//!
//! The rule that governs every corner: what the extractor does not
//! understand is never dropped. It becomes an operation that can do anything
//! (`havoc`, or a write of any status) with an `uncovered` entry, or, for
//! code no entry point reaches, an `uncovered` entry alone.

mod callees;
pub(crate) mod escape;
mod finalize;
mod generic;
mod inject;
pub(crate) mod interp;
mod lookup;
pub(crate) mod ops;
mod sql;
mod summary;
mod taint;
pub(crate) mod value;
mod writes;

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::rc::Rc;

use oxc_ast::ast::{
    Argument, BindingPattern, Class, ClassElement, Declaration, Decorator,
    ExportDefaultDeclarationKind, Expression, FormalParameters, MethodDefinition,
    MethodDefinitionKind, Statement, TSAccessibility, TSSignature, TSType, TSTypeName,
    TSTypeOperatorOperator,
};
use oxc_semantic::SymbolId;
use oxc_span::Span;

use crate::adapter::{self, Framework};
use crate::check::report::CallCounts;
use crate::ir::{self, Ir, Loc, Trigger, Uncovered};
use crate::project::{FileId, ImportName, Project};
use crate::promises::{ArgPath, CallsDecl, Cut, CutTarget, DeliveryDecl, Link, Promises};
use ops::{BindId, ExitId, IOp, Name, Site};
use value::{ClassRef, CondObj, Func, FuncKind, Handle, Instance, Obj, Value};

/// Pre-indexed project classes, built once per `extract` call so hot member
/// and taint queries avoid scanning every AST node across every file.
pub(crate) struct ClassIndex<'a> {
    pub all: Vec<ClassRef<'a>>,
    pub by_key: HashMap<usize, ClassRef<'a>>,
    pub by_file: Vec<Vec<ClassRef<'a>>>,
}

impl<'a> ClassIndex<'a> {
    pub(crate) fn of(p: &Project<'a>) -> Self {
        let mut all = Vec::new();
        let mut by_key = HashMap::new();
        let mut by_file = Vec::with_capacity(p.files.len());
        for (file, source) in p.files.iter().enumerate() {
            let mut file_classes = Vec::new();
            for node in source.semantic.nodes().iter() {
                if let oxc_ast::AstKind::Class(class) = node.kind() {
                    let cref = ClassRef { file, class };
                    by_key.insert(cref.key(), cref);
                    all.push(cref);
                    file_classes.push(cref);
                }
            }
            by_file.push(file_classes);
        }
        Self {
            all,
            by_key,
            by_file,
        }
    }
}

type DeclKey = (FileId, SymbolId);

#[derive(Clone, Copy)]
pub(crate) enum TaintEntry {
    Active(usize),
    Done(bool),
}

/// Strong `Rc` references kept alive for the duration of one top-level taint
/// query so no address stored in `taint_done_false` can be freed and reused
/// (preventing ABA pointer-reuse collisions).
#[allow(dead_code)]
pub(crate) enum PinnedRc<'a> {
    Values(Rc<Vec<Value<'a>>>),
    Obj(Rc<Obj<'a>>),
    CondObj(Rc<CondObj<'a>>),
    Instance(Rc<Instance<'a>>),
    Func(Rc<Func<'a>>),
}

/// An entity: a model whose `status` field is typed by an enum, or one a
/// user promise names.
#[derive(Clone)]
pub(crate) struct EntityInfo {
    pub name: String,
    /// Index in `schema.models`.
    pub model: usize,
    /// `None` when the model has no status enum.
    pub status_field: Option<String>,
    pub states: Vec<String>,
    /// The `Int` and `Decimal` fields user promises name, and the `Int`
    /// fields a write that changes what a promise sees filters on (see
    /// `extract`), in schema order (and every required `Int`, for an entity
    /// with a lease).
    pub nums: Vec<String>,
    /// Some user promise names this entity.
    pub promised: bool,
    /// Of those, the `Decimal` ones: Decimal.js values in the code.
    pub decimals: BTreeSet<String>,
    /// The `DateTime` fields leases name, in schema order.
    pub times: Vec<String>,
    /// Unique fields whose value is made when the row is created and that no
    /// create seen so far sets (see `ir::Entity::generated`).
    pub generated: BTreeSet<String>,
    /// Foreign keys to other entities, in schema order: the field and the
    /// entity it names a row of.
    pub rels: Vec<(String, String)>,
    /// Logical scalar links declared in `rows(...)` promises (not Prisma
    /// `@relation`s): `(child_field, target_entity, target_ref_field)`.
    pub logical_rels: Vec<(String, String, String)>,
    /// Fields of `generated` with no random default that some create set to
    /// a random id: only those are generated (a row nothing creates that way
    /// may carry any id).
    pub made: BTreeSet<String>,
    /// Optional unique fields with no default that nothing seen so far may
    /// have given a value but a write the IR shows (see
    /// `ir::Entity::set_later`).
    pub set_later: BTreeSet<String>,
    /// The tracked enum fields (some of `nums`), with their values.
    pub enums: BTreeMap<String, Vec<String>>,
    /// For required `String` fields tracked via synthetic finite domains from
    /// `rows(...)` filters: the sentinel label representing any other string.
    pub other_labels: BTreeMap<String, String>,
    /// For an outbox some consumer is fed by: the text fields its delivery
    /// filters on, which a create records when it sets them to a literal.
    pub tags: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum BindKind {
    Create,
    Read,
    ReadMany,
    Write,
    Element,
    /// What a call to a provider answered.
    Answer,
    /// The number a `count` or `aggregate` returned.
    Aggregate,
    /// Whether an insert that skips duplicates inserted.
    Claim,
}

/// A callback link named in the terms of one process.
struct CallbackNames {
    provider: String,
    field: String,
    row: Name,
    outcome: Name,
}

/// A name rooted at a parameter, as the IR writes it.
fn render(name: &Name) -> String {
    let mut out = match &name.root {
        ops::Root::Param(p) => p.clone(),
        ops::Root::Bind(_) => unreachable!("callback names are rooted at parameters"),
    };
    for key in &name.path {
        out.push('.');
        out.push_str(key);
    }
    out
}

pub(crate) struct BindInfo {
    pub kind: BindKind,
    pub entity: Option<usize>,
    /// The name to start from; `None` for a loop element named after its source.
    pub base: Option<String>,
    pub source: Option<BindId>,
    /// A read without `select` or `omit`: its rows carry every field.
    pub whole_row: bool,
    /// For a read, the row it selected.
    pub row: Option<ops::IRow>,
}

pub(crate) struct Frame<'a> {
    pub file: FileId,
    pub locals: HashMap<SymbolId, Value<'a>>,
    /// Captured lexical environment of the closure running in this frame.
    pub env: Option<Rc<HashMap<SymbolId, Value<'a>>>>,
    pub this: Value<'a>,
    pub via: Rc<Vec<Loc>>,
    /// Where `return` goes.
    pub exit: ExitId,
    pub returns: Vec<Value<'a>>,
    /// The function this frame runs, to stop at recursion.
    pub func: usize,
    /// Where `break` and `continue` go: the enclosing loops, switches and
    /// labeled blocks, innermost last.
    pub breakables: Vec<Breakable>,
    /// The class that declares the running method, for `super`.
    pub home: Option<ClassRef<'a>>,
}

pub(crate) struct Extractor<'p, 'a> {
    pub p: &'p Project<'a>,
    pub ents: Vec<EntityInfo>,
    /// For each schema model, its entity index if it is tracked.
    pub model_entity: Vec<Option<usize>>,
    pub uncovered: BTreeSet<Uncovered>,
    /// Declared trust assumptions (`[trust]` in `anabasis.toml`) relied upon
    /// during extraction.
    pub assumptions: BTreeSet<ir::Assumption>,
    /// Visible contradictions between `[trust]` in `anabasis.toml` and the
    /// project's DI graph (surfaced as a configuration error, exit 2).
    pub trust_errors: Vec<String>,
    /// Database call sites the interpreter went through: (file, span start).
    pub visited: HashSet<(FileId, u32)>,
    /// Export wrapper calls cleanly unwrapped by generic mode: (file, span start).
    pub unwrapped_exports: HashSet<(FileId, u32)>,
    /// Bare identifier arguments inside `unwrapped_exports` whose callbacks were
    /// already extracted as entry points: (file, span start).
    pub unwrapped_export_args: HashSet<(FileId, u32)>,
    /// What each call site ran: one target, several, or havoc.
    pub callees: callees::Callees,
    module_values: HashMap<(FileId, SymbolId), Value<'a>>,
    summary_module_values: HashMap<(FileId, SymbolId), Value<'a>>,
    module_pending: HashSet<(FileId, SymbolId)>,
    fn_taint: HashMap<(usize, usize), TaintEntry>,
    active_taint_funcs: HashMap<usize, usize>,
    taint_depth: u32,
    taint_query_depth: u32,
    taint_active_depth: usize,
    taint_min_cycle: usize,
    /// 1-based lowest `self.frames` index read during a taint query (`0` =
    /// lookup missed a non-root local; `idx + 1` = read `frames[idx]`;
    /// `usize::MAX` = no frame dependency).
    taint_min_frame: usize,
    taint_done_false: HashSet<(u8, usize)>,
    taint_pinned: Vec<PinnedRc<'a>>,
    class_taint: HashMap<(usize, usize), TaintEntry>,
    class_taint_with_classes: HashMap<(usize, usize), TaintEntry>,
    class_static_taint: HashMap<usize, TaintEntry>,
    /// Functions whose database calls were already counted as reached.
    marked: HashSet<usize>,
    /// The framework layer: entry points and dependency injection.
    pub(crate) framework: Framework,
    /// Properties written in memory anywhere in the project (shared across fixpoint passes).
    pub writes: Rc<writes::WriteSet<'a>>,
    /// Pre-indexed classes across the project (shared across fixpoint passes).
    pub classes: Rc<ClassIndex<'a>>,
    /// Values of reads and inputs handed to code the extractor cannot
    /// follow, which may have changed what they hold: names below them are
    /// unknown. Handing out `event.id` changes nothing above it (`event.type`
    /// is still what it was); handing out `event` changes every field.
    pub dirty: HashSet<ops::Name>,
    /// `Name`s proven at runtime (e.g. via `typeof x === 'string' | 'number'`)
    /// to hold an immutable JS primitive value in the current branch, so handing
    /// the value itself out cannot mutate it in place (ancestor mutations still
    /// invalidate via `self.changed`).
    pub primitive_names: HashSet<ops::Name>,
    /// Above zero while evaluating module-level initializers: no calls run.
    pub(crate) pure: u32,
    /// Some entity has tracked numeric fields: comparisons of integers are
    /// conditions.
    pub track_nums: bool,
    /// Some lease names a time field: the clock is read.
    pub track_times: bool,
    /// The models some promise counts or totals the rows of
    /// (`rows<Child>`): their unique keys go into the IR.
    keyed: BTreeSet<String>,
    /// Functions whose return value is any value (`cut` in the promises file).
    cuts: HashSet<usize>,
    /// The dependency-injection modules, read on first use.
    modules: Option<Rc<adapter::ModuleGraph<'a>>>,
    /// Per entity, `Int` fields not tracked yet that the `where` of a write
    /// changing a tracked field or the status of a promised entity tests.
    pub wanted: BTreeMap<String, BTreeSet<String>>,
    /// Functions that ask a provider about a row (`answers`), by key.
    answers: HashMap<usize, Link>,
    /// Entry points a provider calls (`callback`), by key, and whether some
    /// process was made from each.
    callbacks: HashMap<usize, (Link, bool)>,
    /// Consumers fed by an outbox (`delivers`), by key, and whether some
    /// process was made from each.
    deliveries: HashMap<usize, (DeliveryDecl, bool)>,
    /// Functions a promise counts the calls of (`calls`), by key.
    counted: HashMap<usize, CallsDecl>,
    /// Writes of models that are not entities (a model name, where): an
    /// insert-if-absent on such a model is no marker anyone can trust.
    pub untracked_writes: Vec<(String, Loc)>,
    /// The outcome input of the process being extracted, when the provider
    /// calls it.
    pub callback_outcome: Option<Name>,
    // Per process.
    pub binds: Vec<BindInfo>,
    pub frames: Vec<Frame<'a>>,
    pub block: Vec<IOp>,
    pub txs: Vec<u32>,
    /// The transaction an ambient wrapper has open, where ambient clients
    /// send their calls.
    pub ambient: Option<u32>,
    /// The callback of the ambient wrapper whose body is being inlined, and
    /// whether that body opened its transaction yet.
    pub ambient_pending: Option<(Rc<value::Func<'a>>, bool)>,
    /// The depth of the frame that runs that wrapper's body.
    pub ambient_body_depth: Option<usize>,
    /// Nesting depth of active `after_commit_run` executions (allows at most one
    /// outer after-commit replay of pre-hook stack frames without disabling
    /// recursion detection on truly recursive `afterCommit` hooks).
    pub after_commit_depth: u32,
    /// The store of the ambient wrapper whose body is being inlined.
    pub ambient_store: Option<interp::AmbientStore>,
    /// The store of the open ambient transaction, with its id: inside it,
    /// `getStore()` on that store is the context the wrapper put there.
    pub ambient_ctx: Option<(interp::AmbientStore, u32)>,
    /// Memoized `declaration_through_barrels` results by `(file, symbol)`.
    pub decl_barrel_cache: std::cell::RefCell<HashMap<DeclKey, Option<DeclKey>>>,
    /// Memoized `module_references` results by `(file, symbol)`.
    #[allow(clippy::type_complexity)]
    pub module_refs_cache:
        std::cell::RefCell<HashMap<DeclKey, Option<Vec<(FileId, oxc_semantic::NodeId)>>>>,
    /// The transaction the last ambient wrapper body opened.
    pub ambient_opened: Option<u32>,
    /// What each hook queued on an ambient transaction's after-commit
    /// queue does, run outside every transaction.
    pub after_commit: HashMap<u32, Vec<Vec<IOp>>>,
    /// Ambient transactions whose after-commit queue some code the
    /// extractor does not follow may have received.
    pub lost_queues: HashSet<u32>,
    /// How many `for ... of` loops the run is inside, and how many it was
    /// inside when the open ambient transaction began.
    pub loops: u32,
    pub ambient_loops: u32,
    /// Monotonic loop instance counter and current active loop id (`0` outside loops).
    pub loop_seq: u64,
    pub current_loop: u64,
    /// How many bodies of a `try` around database work the run is inside
    /// (`ops::route_to_catch`).
    pub tries: u32,
    next_id: u32,
    /// Grows at every database statement and loop iteration: a clock read
    /// with an older value was taken before a statement that came after it.
    pub clock: u64,
    pub pending_name: Option<String>,
    /// Whether the expression being evaluated is awaited (see `eval`).
    pub awaited: bool,
    /// How much of `block` was emitted by expressions already awaited: an
    /// unawaited call does not detach statements its arguments awaited.
    pub settled: usize,
    /// Foreign keys some code may change on an existing row (`None`: any
    /// of the entity's): a lock on the parent row through one of them does
    /// not stay on one parent.
    pub moved_keys: BTreeSet<(usize, Option<String>)>,
    /// The text that opens the key of each lock on a parent row, and the
    /// entity and foreign key it goes through.
    pub parent_locks: HashMap<String, (usize, String)>,
    /// The keys the run is split on, and what each branch chose (`lookup`).
    pub(crate) choices: lookup::Choices,
    /// The labels of the loop or switch about to run (`a: b: for ...`).
    pub labels: Vec<String>,
    /// The span of the `void` call whose method a write summary may stand
    /// for, and the summary `call_func` used for it (`summary`).
    pub summarize_at: Option<(FileId, Span)>,
    pub summarized: Option<summary::Summary>,
    /// Write summaries of methods, once computed; those being computed,
    /// outermost first; and the outermost of those the current computation
    /// read.
    pub summaries: HashMap<summary::SummaryKey, summary::Summary>,
    pub summarizing: Vec<summary::SummaryKey>,
    pub summary_read: usize,
    /// Cross-process DB-reaching writes to shared state (class fields, module
    /// bindings, or untracked objects), converged by `extract`'s fixed point.
    pub(crate) shared_db: SharedDbState,
    /// Module-level `Value::Mutable(id)` containers mapped back to their
    /// declaring `(file, symbol)`s so mutating them promotes to `shared_db.globals`.
    pub(crate) mutable_globals: HashMap<u32, Vec<(FileId, SymbolId)>>,
    /// Per-process DB-reaching mutation tracking (#73).
    pub(crate) process_db: ProcessDbState<'a>,
    /// The summary being computed called code it lost track of.
    pub summary_lost: bool,
    /// True during the non-class shared-write probe pass inside `run_detached`
    /// so only genuine (non-class) DB writes propagate to `shared_db` (#205).
    pub(crate) summary_shared_probe: bool,
    /// `Value::Mutable(id)` containers written with a `Value::SummaryArg`
    /// inside the current detached summary run (#131).
    pub(crate) summary_arg_containers: HashSet<u32>,
    /// `Value::Mutable(id)` containers passed to an external call or `new`
    /// inside the current detached summary run whose later genuine DB writes
    /// must promote to `shared_db` (#205).
    pub(crate) summary_escaped_mutables: HashSet<u32>,
    /// Module-level bindings written with a `Value::SummaryArg` inside the
    /// current detached summary run (#131).
    pub(crate) summary_arg_globals: HashSet<(FileId, SymbolId)>,
    /// Class/instance fields written with a `Value::SummaryArg` inside the
    /// current detached summary run (#131).
    pub(crate) summary_arg_fields: HashSet<String>,
    /// Pre-evaluated arguments handed to `data.model_call` while expanding a
    /// conditional object argument (`Value::CondObj`) or normalized `where` (#100).
    pub(crate) pre_eval_args: Option<Vec<Value<'a>>>,
    /// Whether the call currently being evaluated invoked an `async` function
    /// whose rejection would not throw synchronously when unawaited (#100).
    pub(crate) ran_async: bool,
}

#[derive(Default, Clone, PartialEq, Eq)]
pub(crate) struct SharedDbState {
    pub fields: HashSet<(usize, String)>,
    pub any_field: HashSet<usize>,
    pub static_fields: HashSet<(usize, String)>,
    pub any_static_field: HashSet<usize>,
    pub globals: HashSet<(FileId, SymbolId)>,
    pub props: HashSet<String>,
    pub any_prop: bool,
}

#[derive(Default)]
pub(crate) struct ProcessDbState<'a> {
    pub containers: HashSet<u32>,
    /// Process-local `Value::Mutable(id)` containers that hold a DB-reaching
    /// `Value::Class` without poisoning global `shared_db` (#205).
    pub class_containers: HashSet<u32>,
    /// Mutable container ids that may also carry a dynamic SQL fragment (#100 R2 #1/#2).
    pub sql_containers: HashSet<u32>,
    pub container_links: HashMap<u32, Vec<u32>>,
    pub container_sites: HashMap<u32, Vec<Value<'a>>>,
    /// `(class_key, field_name_or_any, is_static)` targets holding a `Value::Mutable`.
    pub mutable_fields: HashMap<u32, Vec<(usize, Option<String>, bool)>>,
    /// Property names on unknown objects holding a `Value::Mutable`.
    pub mutable_props: HashMap<u32, Vec<Option<String>>>,
    pub marked_containers: HashSet<u32>,
    pub marked_func_ptrs: HashSet<usize>,
    /// Keeps marked `Rc<Func>` allocations alive until `process_db` resets so
    /// raw pointers in `marked_func_ptrs` cannot suffer ABA reuse.
    pub marked_funcs_pinned: Vec<Rc<Func<'a>>>,
    pub assigned_locals: HashMap<(FileId, SymbolId), Vec<Value<'a>>>,
    pub written_props: HashSet<String>,
    pub written_any_prop: bool,
    /// Non-DB in-memory property names written during this process (kept
    /// separate from `written_props` / `written_any_prop` so ordinary object
    /// mutations do not DB-taint `this.prisma` / service instances).
    pub non_db_written_props: HashSet<String>,
    /// Whether a computed/dynamic non-DB property write occurred in this process.
    pub non_db_written_any_prop: bool,
    /// Monotonic counter bumped whenever a DB or non-DB property write occurs
    /// in the current process, so rows read *after* an unrelated earlier write
    /// are not retroactively invalidated.
    pub written_epoch: u64,
    /// Local `Value::Mutable(id)` arrays initialized from an array literal of
    /// objects that have only been appended to via `.push(...)` (even across
    /// inlined helper calls and loops). `Some(elems)` is the deduplicated set of
    /// pushed element shapes; `None` means invalidated by an untracked mutation
    /// or escape.
    pub pushed_arrays: HashMap<u32, Option<Vec<Value<'a>>>>,
    /// Local `Value::Mutable(id)` objects whose top-level scalar properties are
    /// snapshotted at creation alongside the active `current_loop` id and
    /// optional closed key list (`Some(keys)` when the source literal was
    /// non-opaque), invalidated on any mutation, unknown call, or shared escape.
    pub tracked_objs: HashMap<u32, Option<TrackedObj<'a>>>,
}

pub(crate) type TrackedObj<'a> = (u64, Rc<value::Obj<'a>>, Option<Vec<String>>);

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum BreakKind {
    Loop,
    Switch,
    /// A labeled statement that is not a loop or switch: only `break label`
    /// leaves it.
    Block,
}

/// The code of an entry point, a method or an exported function.
struct Entry<'a> {
    file: FileId,
    /// The class that declares it, for a method.
    home: Option<ClassRef<'a>>,
    this: Value<'a>,
    params: &'a oxc_ast::ast::FormalParameters<'a>,
    body: Option<&'a oxc_ast::ast::FunctionBody<'a>>,
    /// An arrow function's code, in place of `body`.
    arrow: Option<&'a oxc_ast::ast::ArrowFunctionExpression<'a>>,
    /// Its key (`Func::key`).
    func: usize,
    span: Span,
    /// Where it starts, past its decorators.
    at: Loc,
    /// Parameters bound by their declared types (generic mode).
    typed: HashMap<SymbolId, Value<'a>>,
}

pub(crate) struct Breakable {
    pub exit: ExitId,
    pub kind: BreakKind,
    pub labels: Vec<String>,
}

impl Breakable {
    /// Whether `break label` (or a plain `break`) goes here.
    pub fn takes_break(&self, label: Option<&str>) -> bool {
        match label {
            Some(l) => self.labels.iter().any(|x| x == l),
            None => self.kind != BreakKind::Block,
        }
    }

    /// Whether `continue label` (or a plain `continue`) goes here.
    pub fn takes_continue(&self, label: Option<&str>) -> bool {
        self.kind == BreakKind::Loop && label.is_none_or(|l| self.labels.iter().any(|x| x == l))
    }
}

/// The IR of the project, and how its call sites were resolved.
pub fn extract(
    project: &Project<'_>,
    promises: &Promises,
) -> Result<(Ir, CallCounts), miette::Report> {
    let framework = Framework::new(
        project.files.iter().map(|f| f.text),
        &project.config.entry_points,
    );
    // An `Int` field a promise does not name, but that the filter of a write
    // changing what it names tests, decides that write: it is tracked too,
    // and so are the writes of it, until the set closes (backward slicing).
    // Extraction is cheap, so it runs again with the wider set.
    let writes = Rc::new(writes::WriteSet::of(project));
    let classes = Rc::new(ClassIndex::of(project));
    let mut extra: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    let mut shared = SharedDbState::default();
    loop {
        let (ir, wanted, next_shared, counts) = extract_once(
            project,
            promises,
            &extra,
            &shared,
            framework.clone(),
            &writes,
            &classes,
        )?;
        let mut grew = false;
        for (entity, fields) in wanted {
            let set = extra.entry(entity).or_default();
            for f in fields {
                grew |= set.insert(f);
            }
        }
        if next_shared != shared {
            shared = next_shared;
            grew = true;
        }
        if !grew {
            return Ok((ir, counts));
        }
    }
}

type Wanted = BTreeMap<String, BTreeSet<String>>;

fn extract_once<'a>(
    project: &Project<'a>,
    promises: &Promises,
    extra: &Wanted,
    shared: &SharedDbState,
    framework: Framework,
    writes: &Rc<writes::WriteSet<'a>>,
    classes: &Rc<ClassIndex<'a>>,
) -> Result<(Ir, Wanted, SharedDbState, CallCounts), miette::Report> {
    let mut ex = Extractor::new(
        project,
        promises,
        extra,
        shared,
        framework,
        writes.clone(),
        classes.clone(),
    );
    ex.resolve_cuts(&promises.cuts)?;
    ex.resolve_links(promises)?;
    let mut processes = Vec::new();
    let mut processed = HashSet::new();
    let mut exported_classes = HashSet::new();
    for file in 0..project.files.len() {
        for class in top_level_classes(project, file) {
            let cref = ClassRef { file, class };
            ex.extract_class(cref, None, false, &mut processes, &mut processed);
            if ex.framework.exported_trigger().is_some()
                && !class.r#abstract
                && generic::is_exported(project, cref)
            {
                exported_classes.insert(cref.key());
            }
        }
        if let Some(trigger) = ex.framework.exported_trigger() {
            let (items, unread) = ex.exported_generic(file);
            for item in items {
                match item {
                    generic::GenericExport::Func {
                        id,
                        func_file,
                        kind,
                        at,
                        any_this,
                    } => {
                        // A method of an object or a callback handed to a wrapper
                        // may reach anything through `this`.
                        let this = match kind {
                            FuncKind::Function(_) if any_this => {
                                Value::Reaching(Rc::new(Vec::new()))
                            }
                            _ => Value::Unknown,
                        };
                        let process =
                            ex.generic_entry(func_file, None, this, kind, id, at, trigger.clone());
                        processes.extend(process);
                    }
                    generic::GenericExport::Class { name, class } => {
                        if !class.class.r#abstract && exported_classes.insert(class.key()) {
                            ex.extract_class(
                                class,
                                Some(&name),
                                true,
                                &mut processes,
                                &mut processed,
                            );
                        }
                    }
                }
            }
            for at in unread {
                ex.uncovered
                    .insert(Uncovered::new(at, generic::UNREAD.to_owned()));
            }
        }
    }
    processes.sort_by(|a, b| a.at.cmp(&b.at));
    // A process read later may have taken a field off `set_later`: a write
    // names only the fields still on it.
    for process in &mut processes {
        keep_set_later(&mut process.body, &ex.ents);
    }
    // A lock on a parent row through a foreign key some code may change is
    // not on one parent: it protects nothing.
    for process in &mut processes {
        drop_moved_parent_locks(&mut process.body, &ex);
    }
    let transition_tables = ex.transition_tables();
    ex.process_db = ProcessDbState::default();
    ex.report_unrecognized_entry_points(&processed);
    ex.report_unused_callbacks();
    ex.unused_deliveries()?;
    ex.untrust_claims(&mut processes);
    ex.report_unreached_sites();
    ex.report_secondary_db_drivers();
    if !ex.trust_errors.is_empty() {
        ex.trust_errors.sort();
        ex.trust_errors.dedup();
        return Err(miette::miette!(
            "contradiction in [trust] configuration:\n  - {}",
            ex.trust_errors.join("\n  - ")
        ));
    }
    // After the processes: which ids no create sets is known only then.
    let entities = ex.entities_ir();
    let ir = Ir {
        ir: ir::VERSION,
        entities,
        processes,
        transition_tables,
        promises: promises.promises.clone(),
        providers: promises.providers.clone(),
        assumptions: ex.assumptions.into_iter().collect(),
        uncovered: ex.uncovered.into_iter().collect(),
    };
    Ok((ir, ex.wanted, ex.shared_db, ex.callees.counts()))
}

/// Whether generic mode keeps an entry point: its code reaches the database
/// by the syntactic scan, or its run did something (the scan may miss what
/// a value the run resolves reaches, so it never decides alone).
fn keep_generic(
    reaches: bool,
    process: ir::Process,
    uncovered_before: usize,
    uncovered_after: usize,
) -> Option<ir::Process> {
    (reaches || !process.body.is_empty() || uncovered_after > uncovered_before).then_some(process)
}

fn pattern_has_default(pattern: &BindingPattern<'_>) -> bool {
    match pattern {
        BindingPattern::AssignmentPattern(_) => true,
        BindingPattern::ObjectPattern(p) => {
            p.properties
                .iter()
                .any(|prop| pattern_has_default(&prop.value))
                || p.rest
                    .as_ref()
                    .is_some_and(|r| pattern_has_default(&r.argument))
        }
        BindingPattern::ArrayPattern(p) => {
            p.elements.iter().flatten().any(pattern_has_default)
                || p.rest
                    .as_ref()
                    .is_some_and(|r| pattern_has_default(&r.argument))
        }
        BindingPattern::BindingIdentifier(_) => false,
    }
}

/// Collects binding identifiers that sit outside any default initializer
/// (`AssignmentPattern`) and outside any rest element (`...rest`), so only
/// plain/external-DTO bindings may strip `Value::Reaching([])` to `Value::Name`.
fn collect_strip_eligible_bindings(pattern: &BindingPattern<'_>, out: &mut HashSet<SymbolId>) {
    match pattern {
        BindingPattern::BindingIdentifier(id) => {
            if let Some(sym) = id.symbol_id.get() {
                out.insert(sym);
            }
        }
        BindingPattern::ObjectPattern(p) => {
            for prop in &p.properties {
                collect_strip_eligible_bindings(&prop.value, out);
            }
        }
        BindingPattern::ArrayPattern(p) => {
            for el in p.elements.iter().flatten() {
                collect_strip_eligible_bindings(el, out);
            }
        }
        BindingPattern::AssignmentPattern(_) => {}
    }
}

fn root_type_ident<'a>(
    name: &'a TSTypeName<'a>,
) -> Option<&'a oxc_ast::ast::IdentifierReference<'a>> {
    match name {
        TSTypeName::IdentifierReference(id) => Some(id),
        TSTypeName::QualifiedName(q) => root_type_ident(&q.left),
        TSTypeName::ThisExpression(_) => None,
    }
}

/// What `this` is in a method of an instance of `class` the entry point
/// runs on: the instance, or the class for a static method.
fn this_of<'a>(class: ClassRef<'a>, method: &MethodDefinition<'a>) -> Value<'a> {
    if method.r#static {
        Value::Class(class)
    } else {
        Value::Instance(Rc::new(Instance {
            class,
            fields: None,
            container: true,
        }))
    }
}

pub(crate) fn top_level_classes<'a>(project: &Project<'a>, file: FileId) -> Vec<&'a Class<'a>> {
    let mut out = Vec::new();
    for stmt in &project.files[file].program.body {
        match stmt {
            Statement::ClassDeclaration(c) => out.push(&**c),
            Statement::ExportDeclaration(e) => {
                if let Declaration::ClassDeclaration(c) = &e.declaration {
                    out.push(&**c);
                }
            }
            Statement::ExportDefaultDeclaration(e) => {
                if let ExportDefaultDeclarationKind::ClassDeclaration(c) = &e.declaration {
                    out.push(&**c);
                }
            }
            _ => {}
        }
    }
    out
}

impl<'p, 'a> Extractor<'p, 'a> {
    fn new(
        p: &'p Project<'a>,
        promises: &Promises,
        extra: &Wanted,
        shared: &SharedDbState,
        framework: Framework,
        writes: Rc<writes::WriteSet<'a>>,
        classes: Rc<ClassIndex<'a>>,
    ) -> Self {
        let mut ents = Vec::new();
        let mut model_entity = vec![None; p.schema.models.len()];
        // The foreign keys (and logical scalar keys) a count or sum of related
        // rows ties to a promise's row, by the model they are fields of.
        let mut counted: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
        // Logical scalar links from `rows(...)` promises that have no schema
        // `@relation`: child_model -> set of `(child_field, parent_model, parent_ref)`.
        let mut logical_links: BTreeMap<String, BTreeSet<(String, String, String)>> =
            BTreeMap::new();
        // String literals referenced by `rows(...)` filters on `String` fields:
        // `(child_model, field)` -> set of literals.
        let mut string_domains: BTreeMap<(String, String), BTreeSet<String>> = BTreeMap::new();
        fn collect_string_literals(
            expr: &ir::Expr,
            model: &crate::adapter::prisma::schema::ModelDef,
            out: &mut BTreeMap<(String, String), BTreeSet<String>>,
        ) {
            match expr {
                ir::Expr::Cmp { left, right, .. } => {
                    for (a, b) in [(left, right), (right, left)] {
                        if let (ir::Term::Field { field, .. }, ir::Term::State(lit)) = (a, b)
                            && model.field(field).is_some_and(|f| f.ty == "String")
                        {
                            out.entry((model.name.clone(), field.clone()))
                                .or_default()
                                .insert(lit.clone());
                        }
                    }
                }
                ir::Expr::Outcome { .. } => {}
                ir::Expr::Not(e) | ir::Expr::Ever(e) => collect_string_literals(e, model, out),
                ir::Expr::And(es) | ir::Expr::Or(es) => {
                    for e in es {
                        collect_string_literals(e, model, out);
                    }
                }
            }
        }
        for promise in &promises.promises {
            for r in promise.related() {
                counted
                    .entry(r.entity.clone())
                    .or_default()
                    .insert(r.field.clone());
                if let Some(child_model) = p.schema.model(&r.entity) {
                    let has_schema_rel = child_model
                        .relations()
                        .iter()
                        .any(|(fk, ..)| fk.name == r.field);
                    if !has_schema_rel {
                        let refd = r.references.clone().unwrap_or_else(|| "id".to_owned());
                        logical_links.entry(r.entity.clone()).or_default().insert((
                            r.field.clone(),
                            promise.entity.clone(),
                            refd,
                        ));
                    }
                    if let Some(filter) = &r.filter {
                        collect_string_literals(filter, child_model, &mut string_domains);
                    }
                }
            }
        }
        // An outbox a consumer is fed by: its foreign keys name the rows the
        // message is about.
        for d in &promises.deliveries {
            if let Some(model) = p.schema.model(&d.entity) {
                counted
                    .entry(d.entity.clone())
                    .or_default()
                    .extend(model.relations().iter().map(|(fk, ..)| fk.name.clone()));
            }
        }
        // The fields of `model` some promise reads: of its own rows, or of
        // the related rows it counts or sums.
        let named_of = |model: &str| {
            let mut named = BTreeSet::new();
            for promise in &promises.promises {
                promise.fields_of(model, &mut named);
            }
            named.extend(counted.get(model).into_iter().flatten().cloned());
            named
        };
        // A model whose rows a foreign key a promise names point at is an
        // entity, and so are the models its own foreign keys point at: the
        // model needs their rows to relate the promise's rows (a lock on the
        // parent row, a filter through it).
        let mut related: BTreeSet<String> = BTreeSet::new();
        // The models whose relations the IR lists: the ones a promise names
        // a foreign key of, and the related ones. Nothing else reads them.
        let mut relational: BTreeSet<String> = BTreeSet::new();
        let mut todo: Vec<String> = Vec::new();
        for model in &p.schema.models {
            let named = named_of(&model.name);
            for (fk, target, _) in model.relations() {
                if named.contains(&fk.name) {
                    relational.insert(model.name.clone());
                    todo.push(target.to_owned());
                }
            }
            if let Some(links) = logical_links.get(&model.name) {
                relational.insert(model.name.clone());
                for (_, target, _) in links {
                    todo.push(target.clone());
                }
            }
        }
        while let Some(name) = todo.pop() {
            if !related.insert(name.clone()) {
                continue;
            }
            if let Some(model) = p.schema.model(&name) {
                todo.extend(model.relations().into_iter().map(|(_, t, _)| t.to_owned()));
            }
        }
        for (index, model) in p.schema.models.iter().enumerate() {
            let status = model
                .field("status")
                .and_then(|f| Some((f, p.schema.enum_def(&f.ty)?)));
            let mut named = counted.get(&model.name).cloned().unwrap_or_default();
            let mut times = BTreeSet::new();
            let mut leased = false;
            for promise in &promises.promises {
                match &promise.rule {
                    ir::Rule::Lease(l) if promise.entity == model.name => {
                        times.insert(l.field.clone());
                        leased = true;
                    }
                    ir::Rule::Lease(_) => {}
                    ir::Rule::Holds(_) => promise.fields_of(&model.name, &mut named),
                }
            }
            let promised = promises.promises.iter().any(|u| u.entity == model.name);
            if let Some(fields) = extra.get(&model.name) {
                named.extend(fields.iter().cloned());
            }
            if status.is_none() && named.is_empty() && !leased && !related.contains(&model.name) {
                continue;
            }
            model_entity[index] = Some(ents.len());
            // A random default, or no default at all (the code must give a
            // value, maybe a random id).
            let generated = model
                .unique_fields()
                .filter(|f| match f.default.as_deref() {
                    Some(d) => p.data.generated_default(d),
                    None => !f.optional,
                })
                .map(|f| f.name.clone())
                .collect();
            // A field a relation stores its key in gets a value through the
            // relation too (`connect`), which no `data` names.
            let keys: BTreeSet<&str> = model
                .fields
                .iter()
                .flat_map(|f| f.relation_fields.iter().map(String::as_str))
                .collect();
            let set_later = model
                .unique_fields()
                .filter(|f| f.optional && !f.list && f.default.is_none())
                .filter(|f| !keys.contains(f.name.as_str()))
                .map(|f| f.name.clone())
                .collect();
            // A field a promise names that is typed by an enum (not the
            // status), or a required String field filtered against literals in
            // a `rows(...)` promise: tracked over a finite domain.
            let mut enums: BTreeMap<String, Vec<String>> = model
                .fields
                .iter()
                .filter(|f| named.contains(&f.name) && !f.list)
                .filter(|f| status.is_none_or(|(s, _)| s.name != f.name))
                .filter_map(|f| {
                    let e = p.schema.enum_def(&f.ty)?;
                    Some((
                        f.name.clone(),
                        e.values.iter().map(|(n, _)| n.clone()).collect(),
                    ))
                })
                .collect();
            let mut other_labels: BTreeMap<String, String> = BTreeMap::new();
            for f in model
                .fields
                .iter()
                .filter(|f| f.ty == "String" && !f.optional && !f.list && named.contains(&f.name))
            {
                if let Some(literals) = string_domains.get(&(model.name.clone(), f.name.clone()))
                    && !literals.is_empty()
                {
                    let mut sentinel = "__other__".to_owned();
                    while literals.contains(&sentinel) {
                        sentinel.push('_');
                    }
                    let mut values: Vec<String> = literals.iter().cloned().collect();
                    values.push(sentinel.clone());
                    enums.insert(f.name.clone(), values);
                    other_labels.insert(f.name.clone(), sentinel);
                }
            }
            ents.push(EntityInfo {
                name: model.name.clone(),
                model: index,
                status_field: status.map(|(f, _)| f.name.clone()),
                states: status
                    .map(|(_, e)| e.values.iter().map(|(n, _)| n.clone()).collect())
                    .unwrap_or_default(),
                // A lease's model compares the fields that fence a takeover:
                // every required integer of the row.
                nums: model
                    .fields
                    .iter()
                    .filter(|f| {
                        ((f.ty == "Int" || f.scale.is_some())
                            && (named.contains(&f.name)
                                || (leased && f.ty == "Int" && !f.optional && !f.list)))
                            || (enums.contains_key(&f.name) && named.contains(&f.name))
                    })
                    .map(|f| f.name.clone())
                    .collect(),
                decimals: model
                    .fields
                    .iter()
                    .filter(|f| f.scale.is_some() && named.contains(&f.name))
                    .map(|f| f.name.clone())
                    .collect(),
                times: model
                    .fields
                    .iter()
                    .filter(|f| times.contains(&f.name))
                    .map(|f| f.name.clone())
                    .collect(),
                promised,
                generated,
                rels: Vec::new(),
                logical_rels: Vec::new(),
                made: BTreeSet::new(),
                set_later,
                enums,
                other_labels,
                tags: promises
                    .deliveries
                    .iter()
                    .filter(|d| d.entity == model.name)
                    .flat_map(|d| d.filter.keys().cloned())
                    .collect::<BTreeSet<_>>()
                    .into_iter()
                    .collect(),
            });
        }
        relational.extend(related.iter().cloned());
        let is_entity = |name: &str| ents.iter().any(|e: &EntityInfo| e.name == name);
        type EntityRels = (Vec<(String, String)>, Vec<(String, String, String)>);
        let rels: Vec<EntityRels> = ents
            .iter()
            .map(|e| {
                if !relational.contains(&e.name) {
                    return (Vec::new(), Vec::new());
                }
                let mut schema_rels: Vec<(String, String)> = p.schema.models[e.model]
                    .relations()
                    .into_iter()
                    .filter(|(_, target, refd)| {
                        is_entity(target)
                            && p.schema
                                .model(target)
                                .and_then(|m| m.field(refd))
                                .is_some_and(|f| f.id || f.unique)
                    })
                    .map(|(fk, target, _)| (fk.name.clone(), target.to_owned()))
                    .collect();
                let mut logical = Vec::new();
                if let Some(links) = logical_links.get(&e.name) {
                    for (fk, target, refd) in links {
                        if is_entity(target) && !schema_rels.iter().any(|(f, _)| f == fk) {
                            schema_rels.push((fk.clone(), target.clone()));
                            logical.push((fk.clone(), target.clone(), refd.clone()));
                        }
                    }
                }
                (schema_rels, logical)
            })
            .collect();
        for (e, (r, lr)) in ents.iter_mut().zip(rels) {
            e.rels = r;
            e.logical_rels = lr;
        }
        // Counts and sums of related rows are numbers the code compares.
        let track_nums = ents.iter().any(|e| !e.nums.is_empty())
            || promises.promises.iter().any(|p| p.rewrites_related());
        let track_times = ents.iter().any(|e| !e.times.is_empty());
        let keyed = promises
            .promises
            .iter()
            .flat_map(|p| p.related().into_iter().map(|r| r.entity.clone()))
            .collect();
        Extractor {
            p,
            ents,
            model_entity,
            uncovered: BTreeSet::new(),
            assumptions: BTreeSet::new(),
            trust_errors: Vec::new(),
            visited: HashSet::new(),
            unwrapped_exports: HashSet::new(),
            unwrapped_export_args: HashSet::new(),
            callees: callees::Callees::default(),
            module_values: HashMap::new(),
            summary_module_values: HashMap::new(),
            module_pending: HashSet::new(),
            fn_taint: HashMap::new(),
            active_taint_funcs: HashMap::new(),
            taint_depth: 0,
            taint_query_depth: 0,
            taint_active_depth: 0,
            taint_min_cycle: usize::MAX,
            taint_min_frame: usize::MAX,
            taint_done_false: HashSet::new(),
            taint_pinned: Vec::new(),
            class_taint: HashMap::new(),
            class_taint_with_classes: HashMap::new(),
            class_static_taint: HashMap::new(),
            marked: HashSet::new(),
            framework,
            writes,
            classes,
            dirty: HashSet::new(),
            primitive_names: HashSet::new(),
            pure: 0,
            track_nums,
            track_times,
            keyed,
            cuts: HashSet::new(),
            modules: None,
            wanted: BTreeMap::new(),
            answers: HashMap::new(),
            callbacks: HashMap::new(),
            deliveries: HashMap::new(),
            counted: HashMap::new(),
            untracked_writes: Vec::new(),
            callback_outcome: None,
            binds: Vec::new(),
            frames: Vec::new(),
            block: Vec::new(),
            txs: Vec::new(),
            ambient: None,
            ambient_pending: None,
            ambient_body_depth: None,
            after_commit_depth: 0,
            ambient_store: None,
            ambient_ctx: None,
            decl_barrel_cache: std::cell::RefCell::new(HashMap::new()),
            module_refs_cache: std::cell::RefCell::new(HashMap::new()),
            ambient_opened: None,
            after_commit: HashMap::new(),
            lost_queues: HashSet::new(),
            loops: 0,
            ambient_loops: 0,
            loop_seq: 0,
            current_loop: 0,
            tries: 0,
            next_id: 0,
            clock: 0,
            pending_name: None,
            awaited: false,
            choices: lookup::Choices::default(),
            labels: Vec::new(),
            summarize_at: None,
            summarized: None,
            summaries: HashMap::new(),
            summarizing: Vec::new(),
            summary_read: usize::MAX,
            shared_db: shared.clone(),
            mutable_globals: HashMap::new(),
            process_db: ProcessDbState::default(),
            summary_lost: false,
            summary_shared_probe: false,
            summary_arg_containers: HashSet::new(),
            summary_escaped_mutables: HashSet::new(),
            summary_arg_globals: HashSet::new(),
            summary_arg_fields: HashSet::new(),
            pre_eval_args: None,
            ran_async: false,
            settled: 0,
            moved_keys: BTreeSet::new(),
            parent_locks: HashMap::new(),
        }
    }

    fn entities_ir(&mut self) -> Vec<ir::Entity> {
        let schema = &self.p.schema;
        let rel = &self.p.schema_rel;
        let loc = |pos: crate::adapter::Pos| Loc {
            file: rel.clone(),
            line: pos.line,
            column: pos.column,
        };
        let mut out = Vec::new();
        for ent in &self.ents {
            let model = &schema.models[ent.model];
            let fields = ent
                .nums
                .iter()
                .map(|f| {
                    let def = model.field(f).expect("a field of the model");
                    let values = ent.enums.get(f).cloned().unwrap_or_default();
                    ir::NumField {
                        name: f.clone(),
                        enum_name: (!values.is_empty() && schema.enum_def(&def.ty).is_some())
                            .then(|| def.ty.clone()),
                        values,
                        at: loc(def.at),
                        scale: def.scale,
                    }
                })
                .collect();
            let times = ent
                .times
                .iter()
                .map(|f| ir::NumField {
                    name: f.clone(),
                    enum_name: None,
                    values: Vec::new(),
                    at: loc(model.field(f).expect("a field of the model").at),
                    scale: None,
                })
                .collect();
            let generated: Vec<String> = model
                .unique_fields()
                .filter(|f| ent.generated.contains(&f.name))
                .filter(|f| f.default.is_some() || ent.made.contains(&f.name))
                .map(|f| f.name.clone())
                .collect();
            let set_later: Vec<String> = model
                .unique_fields()
                .filter(|f| ent.set_later.contains(&f.name))
                .map(|f| f.name.clone())
                .collect();
            let mut relations: Vec<ir::Relation> = model
                .relations()
                .into_iter()
                .filter(|(fk, ..)| ent.rels.iter().any(|(f, _)| *f == fk.name))
                .map(|(fk, target, refd)| ir::Relation {
                    field: fk.name.clone(),
                    entity: target.to_owned(),
                    references: refd.to_owned(),
                    optional: fk.optional,
                    at: loc(fk.at),
                })
                .collect();
            for (fk_name, target, refd) in &ent.logical_rels {
                if let Some(fk) = model.field(fk_name) {
                    relations.push(ir::Relation {
                        field: fk.name.clone(),
                        entity: target.clone(),
                        references: refd.clone(),
                        optional: fk.optional,
                        at: loc(fk.at),
                    });
                }
            }
            // A key of random ids only never collides.
            let keys: Vec<Vec<String>> = if self.keyed.contains(&ent.name) {
                model
                    .keys()
                    .into_iter()
                    .filter(|k| !k.iter().all(|f| generated.contains(f)))
                    .collect()
            } else {
                Vec::new()
            };
            let Some(status_field) = &ent.status_field else {
                out.push(ir::Entity {
                    name: ent.name.clone(),
                    status: None,
                    states: Vec::new(),
                    default: None,
                    terminal: Vec::new(),
                    generated,
                    set_later,
                    fields,
                    relations,
                    times,
                    keys,
                });
                continue;
            };
            let field = model
                .field(status_field)
                .expect("entity has its status field");
            let enum_def = schema.enum_def(&field.ty).expect("status enum exists");
            let terminal = self
                .p
                .config
                .entities
                .get(&ent.name)
                .map(|c| c.terminal.clone())
                .unwrap_or_default();
            let default = field
                .default
                .as_ref()
                .filter(|d| ent.states.contains(d))
                .cloned();
            out.push(ir::Entity {
                name: ent.name.clone(),
                status: Some(ir::StatusField {
                    field: field.name.clone(),
                    enum_name: field.ty.clone(),
                    at: loc(field.at),
                }),
                states: enum_def
                    .values
                    .iter()
                    .map(|(name, pos)| ir::State {
                        name: name.clone(),
                        at: loc(*pos),
                    })
                    .collect(),
                default,
                terminal,
                generated,
                set_later,
                fields,
                relations,
                times,
                keys,
            });
            if field.optional {
                self.uncovered.insert(Uncovered::new(
                    loc(field.at),
                    format!(
                        "{}.{} is optional: a NULL status is not one of the modeled states",
                        ent.name, field.name
                    ),
                ));
            }
        }
        out
    }

    fn extract_class(
        &mut self,
        class: ClassRef<'a>,
        name_override: Option<&str>,
        force_exported: bool,
        processes: &mut Vec<ir::Process>,
        processed: &mut HashSet<(usize, String)>,
    ) {
        let class_name = name_override
            .map(str::to_owned)
            .unwrap_or_else(|| class.name());
        let class_decorators = self.decorators(class.file, &class.class.decorators);
        // Generic mode: every public method of an exported concrete class
        // that reaches the database, unless the framework says more.
        let exported = self.framework.exported_trigger().filter(|_| {
            !class.class.r#abstract && (force_exported || generic::is_exported(self.p, class))
        });
        // Entry points can be inherited: walk the class and its parents, the
        // nearest declaration of each name winning within fields and within
        // methods separately (a subclass prototype method does not override an
        // inherited own-property field, and a field does not hide a method).
        let mut seen_fields = HashSet::new();
        let mut seen_methods = HashSet::new();
        let mut home = Some(class);
        while let Some(declaring) = home {
            for element in &declaring.class.body.body {
                if let ClassElement::PropertyDefinition(prop) = element
                    && let Some(trigger) = &exported
                {
                    self.extract_class_prop_generic(
                        class,
                        &class_name,
                        declaring,
                        prop,
                        trigger,
                        &mut seen_fields,
                        processes,
                        processed,
                    );
                    continue;
                }
                let ClassElement::MethodDefinition(method) = element else {
                    continue;
                };
                // A static method is an entry point of generic mode only. An
                // overload signature has no code: the implementation is the
                // method.
                if (method.r#static && exported.is_none())
                    || method.kind != MethodDefinitionKind::Method
                    || method.value.body.is_none()
                {
                    continue;
                }
                let Some(name) = interp::key_name(&method.key) else {
                    continue;
                };
                if !seen_methods.insert((method.r#static, name.clone())) {
                    continue;
                }
                let method_decorators = self.decorators(declaring.file, &method.decorators);
                let private = method.key.is_private_identifier()
                    || method.accessibility == Some(TSAccessibility::Private);
                let framework = if method.r#static {
                    None
                } else {
                    self.framework
                        .trigger_with_source(&class_decorators, &name, &method_decorators)
                };
                if let Some((trigger, is_custom_decorator)) = framework {
                    let generic_callable = is_custom_decorator && exported.is_some() && !private;
                    let process = self.run_process(
                        class,
                        &class_name,
                        declaring,
                        method,
                        &name,
                        trigger,
                        is_custom_decorator,
                        generic_callable,
                    );
                    processes.push(process);
                    processed.insert((declaring.key(), name.clone()));
                    continue;
                }
                // A private method runs only inside the others.
                let Some(trigger) = exported.clone().filter(|_| !private) else {
                    continue;
                };
                let f = Rc::new(Func {
                    file: declaring.file,
                    kind: FuncKind::Function(&method.value),
                    this: this_of(class, method),
                    lexical_via: None,
                    name: None,
                    home: Some(declaring),
                    bound: Vec::new(),
                    env: None,
                    this_bound: false,
                });
                let typed = self.typed_params(declaring.file, &method.value.params);
                let reaches = self.generic_reaches_db(&f, &typed);
                let before = self.uncovered.len();
                let process = self.run_process(
                    class,
                    &class_name,
                    declaring,
                    method,
                    &name,
                    trigger,
                    false,
                    true,
                );
                if let Some(process) = keep_generic(reaches, process, before, self.uncovered.len())
                {
                    processes.push(process);
                    // A static method does not stand for an instance method
                    // of its name, which the framework may still recognize.
                    if !method.r#static {
                        processed.insert((declaring.key(), name.clone()));
                    }
                }
            }
            home = self.super_class(declaring);
        }
    }

    /// The decorators the framework adapter can see: each one imported by
    /// name from a package (others are left out).
    pub(crate) fn decorators(
        &self,
        file: FileId,
        decorators: &'a [Decorator<'a>],
    ) -> Vec<adapter::Decorator<'a>> {
        decorators
            .iter()
            .filter_map(|dec| self.decorator_parts(file, dec))
            .map(|(package, name, args)| adapter::Decorator {
                package,
                name,
                args,
                source: self.p.files[file].text,
            })
            .collect()
    }

    /// `(package, imported name, arguments)` of a decorator.
    fn decorator_parts(
        &self,
        file: FileId,
        dec: &'a Decorator<'a>,
    ) -> Option<(String, String, &'a [Argument<'a>])> {
        let (callee, args): (&Expression<'a>, &'a [Argument<'a>]) = match &dec.expression {
            Expression::CallExpression(call) => (&call.callee, &call.arguments),
            other => (other, &[]),
        };
        let Expression::Identifier(id) = callee else {
            return None;
        };
        let sem = &self.p.files[file].semantic;
        let symbol = sem
            .scoping()
            .get_reference(id.reference_id.get()?)
            .symbol_id()?;
        let import = self.p.files[file].imports.get(&symbol)?;
        let ImportName::Named(imported) = &import.name else {
            return None;
        };
        Some((import.specifier.clone(), imported.clone(), args))
    }

    #[allow(clippy::too_many_arguments)]
    fn run_process(
        &mut self,
        class: ClassRef<'a>,
        class_name: &str,
        home: ClassRef<'a>,
        method: &'a MethodDefinition<'a>,
        name: &str,
        trigger: Trigger,
        custom_decorator: bool,
        generic_callable: bool,
    ) -> ir::Process {
        let this = this_of(class, method);
        let generic_params = trigger == Trigger::Exported || generic_callable;
        let typed = if generic_params {
            self.typed_params(home.file, &method.value.params)
        } else if custom_decorator {
            self.custom_decorator_typed_params(home.file, &method.value.params)
        } else {
            HashMap::new()
        };
        let entry = Entry {
            typed,
            file: home.file,
            home: Some(home),
            this,
            params: &method.value.params,
            body: method.value.body.as_deref(),
            arrow: None,
            func: std::ptr::from_ref(&*method.value) as usize,
            span: method.span,
            at: self
                .p
                .loc(home.file, method_start(self.p, home.file, method)),
        };
        let delivery = |ex: &mut Self, params: &[String]| ex.delivery_of(home, method, params);
        let callback = |ex: &mut Self| ex.callback_of(home, method);
        self.run_entry_with(
            &entry,
            format!("{class_name}.{name}"),
            trigger,
            &delivery,
            &callback,
            generic_params,
            custom_decorator,
        )
    }

    /// Resolves parameters of a configured custom-decorator method in framework
    /// mode using a fail-closed positive allowlist: keeps full `typed_params`
    /// resolution (project classes, DB clients, callables, defaults, rest
    /// bindings, and unknown/dynamic/complex types as `Value::Reaching`),
    /// explicitly collapses non-destructured parameters whose type fails the
    /// allowlist to `Value::Reaching([])`, and only strips `Value::Reaching([])`
    /// back to `Value::Name` for non-rest, non-default bindings whose type is
    /// provably plain data or an external-package DTO (e.g. `Stripe.Event`),
    /// preserving webhook row-id correlation without false passes.
    fn custom_decorator_typed_params(
        &mut self,
        file: FileId,
        params: &'a FormalParameters<'a>,
    ) -> HashMap<SymbolId, Value<'a>> {
        let mut typed = self.typed_params(file, params);
        let mut strip_eligible = HashSet::new();
        for param in &params.items {
            let allow_dto = param.type_annotation.as_deref().is_some_and(|t| {
                self.is_plain_or_external_dto_type(file, &t.type_annotation, &mut HashSet::new())
            });
            if allow_dto && param.initializer.is_none() {
                collect_strip_eligible_bindings(&param.pattern, &mut strip_eligible);
            } else if !allow_dto && !matches!(param.pattern, BindingPattern::ObjectPattern(_)) {
                // Fail closed even when `typed_params` returned `ParamShape::Plain`
                // for a non-destructured unimplemented interface holding services.
                for id in param.pattern.get_binding_identifiers() {
                    if let Some(sym) = id.symbol_id.get() {
                        typed
                            .entry(sym)
                            .or_insert_with(|| Value::Reaching(Rc::new(Vec::new())));
                    }
                }
            }
        }
        typed.retain(|sym, v| {
            !matches!(v, Value::Reaching(alts) if alts.is_empty()) || !strip_eligible.contains(sym)
        });
        typed
    }

    /// Strict positive allowlist: returns `true` only when `ty` is provably
    /// plain data or an external non-DB package DTO (e.g. `Stripe.Event`).
    /// Any unrecognized, dynamic, untyped, or code-carrying type returns
    /// `false` so callers fail closed to `Value::Reaching([])`.
    fn is_plain_or_external_dto_type(
        &self,
        file: FileId,
        ty: &TSType<'a>,
        seen: &mut HashSet<(FileId, SymbolId)>,
    ) -> bool {
        match ty {
            TSType::TSStringKeyword(_)
            | TSType::TSNumberKeyword(_)
            | TSType::TSBooleanKeyword(_)
            | TSType::TSBigIntKeyword(_)
            | TSType::TSNullKeyword(_)
            | TSType::TSUndefinedKeyword(_)
            | TSType::TSVoidKeyword(_)
            | TSType::TSLiteralType(_)
            | TSType::TSTemplateLiteralType(_) => true,
            TSType::TSParenthesizedType(p) => {
                self.is_plain_or_external_dto_type(file, &p.type_annotation, seen)
            }
            TSType::TSTypeOperatorType(o) if o.operator == TSTypeOperatorOperator::Readonly => {
                self.is_plain_or_external_dto_type(file, &o.type_annotation, seen)
            }
            TSType::TSArrayType(a) => {
                self.is_plain_or_external_dto_type(file, &a.element_type, seen)
            }
            TSType::TSUnionType(u) => u
                .types
                .iter()
                .all(|t| self.is_plain_or_external_dto_type(file, t, seen)),
            TSType::TSIntersectionType(i) => i
                .types
                .iter()
                .all(|t| self.is_plain_or_external_dto_type(file, t, seen)),
            TSType::TSTupleType(t) => t.element_types.iter().all(|el| match el {
                oxc_ast::ast::TSTupleElement::TSOptionalType(_)
                | oxc_ast::ast::TSTupleElement::TSRestType(_)
                | oxc_ast::ast::TSTupleElement::TSNamedTupleMember(_) => false,
                other => other
                    .as_ts_type()
                    .is_some_and(|inner| self.is_plain_or_external_dto_type(file, inner, seen)),
            }),
            TSType::TSTypeLiteral(l) => {
                !l.members.is_empty() && self.signatures_are_plain_or_dto(file, &l.members, seen)
            }
            TSType::TSTypeReference(r) => {
                if let Some(args) = &r.type_arguments
                    && !args
                        .params
                        .iter()
                        .all(|t| self.is_plain_or_external_dto_type(file, t, seen))
                {
                    return false;
                }
                let Some(root_id) = root_type_ident(&r.type_name) else {
                    return false;
                };
                if root_id.name == "Function"
                    || self
                        .p
                        .config
                        .transactions
                        .ambient
                        .iter()
                        .any(|a| a == root_id.name.as_str())
                {
                    return false;
                }
                let root_sym = self.symbol_of(file, root_id);
                if matches!(r.type_name, TSTypeName::IdentifierReference(_)) && root_sym.is_none() {
                    return match root_id.name.as_str() {
                        "Date" => r.type_arguments.is_none(),
                        "Array" | "ReadonlyArray" | "Readonly" | "Partial" | "Required"
                        | "Record" => r.type_arguments.is_some(),
                        _ => false,
                    };
                }
                if let Some(sym) = root_sym
                    && let Some(imp) = self.p.files[file].imports.get(&sym)
                {
                    if let ImportName::Named(imported) = &imp.name {
                        if self.p.data.is_client_class(imported)
                            || self.p.data.table.namespace.import.as_deref() == Some(imported)
                            || self
                                .p
                                .config
                                .transactions
                                .ambient
                                .iter()
                                .any(|a| a == imported)
                        {
                            return false;
                        }
                        if self.p.schema.enum_def(imported).is_some()
                            || self.p.data.table.namespace.enums.as_deref() == Some(imported)
                        {
                            return true;
                        }
                    }
                    let is_external_pkg = !imp.specifier.starts_with('.')
                        && !imp.specifier.starts_with('/')
                        && self.p.resolve(file, &imp.specifier).is_none()
                        && imp.specifier != "@prisma/client"
                        && !imp.specifier.starts_with("@prisma/");
                    if is_external_pkg {
                        return true;
                    }
                }
                // Project-local declaration: only plain identifier references
                // (never project namespace `QualifiedName` like `svc.Service`).
                let TSTypeName::IdentifierReference(id) = &r.type_name else {
                    return false;
                };
                let Some((df, ds)) = self.declaration_through_barrels(file, id) else {
                    return false;
                };
                let sem = &self.p.files[df].semantic;
                if sem.scoping().symbol_redeclarations(ds).len() > 1 {
                    return false;
                }
                if !seen.insert((df, ds)) {
                    return true;
                }
                match sem.symbol_declaration(ds).kind() {
                    oxc_ast::AstKind::TSEnumDeclaration(_) => true,
                    oxc_ast::AstKind::TSTypeAliasDeclaration(a) => {
                        self.is_plain_or_external_dto_type(df, &a.type_annotation, seen)
                    }
                    oxc_ast::AstKind::TSInterfaceDeclaration(i) => {
                        self.interface_is_plain_or_dto(df, i, seen)
                    }
                    _ => false,
                }
            }
            _ => false,
        }
    }

    fn interface_is_plain_or_dto(
        &self,
        file: FileId,
        iface: &oxc_ast::ast::TSInterfaceDeclaration<'a>,
        seen: &mut HashSet<(FileId, SymbolId)>,
    ) -> bool {
        if iface.body.body.is_empty() && iface.extends.is_empty() {
            return false;
        }
        let bases_ok = iface.extends.iter().all(|h| {
            if let Some(args) = &h.type_arguments
                && !args
                    .params
                    .iter()
                    .all(|t| self.is_plain_or_external_dto_type(file, t, seen))
            {
                return false;
            }
            let TSTypeName::IdentifierReference(base_id) = &h.type_name else {
                return false;
            };
            let Some((bf, bs)) = self.declaration_through_barrels(file, base_id) else {
                return false;
            };
            let sem = &self.p.files[bf].semantic;
            if sem.scoping().symbol_redeclarations(bs).len() > 1 {
                return false;
            }
            if !seen.insert((bf, bs)) {
                return true;
            }
            match sem.symbol_declaration(bs).kind() {
                oxc_ast::AstKind::TSInterfaceDeclaration(bi) => {
                    self.interface_is_plain_or_dto(bf, bi, seen)
                }
                oxc_ast::AstKind::TSTypeAliasDeclaration(ba) => {
                    self.is_plain_or_external_dto_type(bf, &ba.type_annotation, seen)
                }
                _ => false,
            }
        });
        bases_ok && self.signatures_are_plain_or_dto(file, &iface.body.body, seen)
    }

    fn signatures_are_plain_or_dto(
        &self,
        file: FileId,
        members: &[TSSignature<'a>],
        seen: &mut HashSet<(FileId, SymbolId)>,
    ) -> bool {
        members.iter().all(|m| match m {
            TSSignature::TSPropertySignature(p) => p.type_annotation.as_deref().is_some_and(|t| {
                self.is_plain_or_external_dto_type(file, &t.type_annotation, seen)
            }),
            _ => false,
        })
    }

    fn run_entry(
        &mut self,
        entry: &Entry<'a>,
        id: String,
        trigger: Trigger,
        delivery_of: &dyn Fn(&mut Self, &[String]) -> Option<ir::Delivery>,
        callback_of: &dyn Fn(&mut Self) -> Option<CallbackNames>,
    ) -> ir::Process {
        let generic_params = trigger == Trigger::Exported;
        self.run_entry_with(
            entry,
            id,
            trigger,
            delivery_of,
            callback_of,
            generic_params,
            false,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn run_entry_with(
        &mut self,
        entry: &Entry<'a>,
        id: String,
        trigger: Trigger,
        delivery_of: &dyn Fn(&mut Self, &[String]) -> Option<ir::Delivery>,
        callback_of: &dyn Fn(&mut Self) -> Option<CallbackNames>,
        generic_params: bool,
        custom_decorator: bool,
    ) -> ir::Process {
        self.binds.clear();
        self.dirty.clear();
        self.primitive_names.clear();
        self.block.clear();
        self.txs.clear();
        self.ambient = None;
        self.ambient_pending = None;
        self.ambient_body_depth = None;
        self.after_commit_depth = 0;
        self.ambient_store = None;
        self.ambient_ctx = None;
        self.ambient_opened = None;
        self.after_commit.clear();
        self.lost_queues.clear();
        self.loops = 0;
        self.ambient_loops = 0;
        self.loop_seq = 0;
        self.current_loop = 0;
        self.pending_name = None;
        self.callback_outcome = None;
        self.process_db = ProcessDbState::default();
        let exit = self.fresh_id();
        self.frames = vec![Frame {
            file: entry.file,
            locals: HashMap::new(),
            env: None,
            this: entry.this.clone(),
            via: Rc::new(Vec::new()),
            exit,
            returns: Vec::new(),
            func: entry.func,
            breakables: Vec::new(),
            home: entry.home,
        }];
        let mut params = Vec::new();
        for param in &entry.params.items {
            let http_data_param = matches!(trigger, Trigger::Http { .. })
                && self
                    .decorators(entry.file, &param.decorators)
                    .iter()
                    .any(|d| {
                        d.package == "@nestjs/common"
                            && matches!(
                                d.name.as_str(),
                                "Body" | "Param" | "Query" | "Headers" | "Ip"
                            )
                    });
            let fn_param = !http_data_param
                && param
                    .type_annotation
                    .as_deref()
                    .is_some_and(|t| self.is_function_type(entry.file, &t.type_annotation, 0));
            for id in param.pattern.get_binding_identifiers() {
                let pname = id.name.as_str().to_owned();
                if let Some(symbol) = id.symbol_id.get() {
                    let v = if let Some(v) = entry.typed.get(&symbol) {
                        v.clone()
                    } else if fn_param {
                        Value::Reaching(Rc::new(Vec::new()))
                    } else if self.is_mutated(entry.file, symbol) {
                        Value::Unknown
                    } else {
                        Value::Name(Name::param(&pname))
                    };
                    self.frames[0].locals.insert(symbol, v);
                }
                params.push(pname);
            }
        }
        if let Some(rest) = &entry.params.rest {
            let fn_rest = rest
                .type_annotation
                .as_deref()
                .is_some_and(|t| self.is_function_type(entry.file, &t.type_annotation, 0))
                || (custom_decorator
                    && (pattern_has_default(&rest.rest.argument)
                        || rest.type_annotation.as_deref().is_none_or(|t| {
                            !self.is_plain_or_external_dto_type(
                                entry.file,
                                &t.type_annotation,
                                &mut HashSet::new(),
                            )
                        })))
                || (generic_params
                    && rest
                        .type_annotation
                        .as_deref()
                        .is_none_or(|t| !inject::is_primitive_ts_type(&t.type_annotation)));
            for id in rest.rest.argument.get_binding_identifiers() {
                let pname = id.name.as_str().to_owned();
                if let Some(symbol) = id.symbol_id.get() {
                    let v = if let Some(v) = entry.typed.get(&symbol) {
                        v.clone()
                    } else if fn_rest {
                        Value::Reaching(Rc::new(Vec::new()))
                    } else if self.is_mutated(entry.file, symbol) {
                        Value::Unknown
                    } else {
                        Value::Name(Name::param(&pname))
                    };
                    self.frames[0].locals.insert(symbol, v);
                }
                params.push(pname);
            }
        }
        let delivery = delivery_of(self, &params);
        let callback = callback_of(self);
        if let Some(cb) = &callback {
            self.callback_outcome = Some(cb.outcome.clone());
        }
        if generic_params || custom_decorator {
            self.eval_entry_param_defaults(entry.params);
        }
        if let Some(body) = entry.body {
            self.exec_block(&body.statements);
        } else if let Some(arrow) = entry.arrow {
            self.run_arrow(arrow);
        }
        self.settled = 0;
        let site = self.site(entry.span);
        let ops = ops::eliminate_exits(std::mem::take(&mut self.block), exit, &site);
        self.frames.clear();
        self.callback_outcome = None;
        self.process_db = ProcessDbState::default();
        let body = finalize::finalize(ops, &self.binds, &params, &self.ents);
        ir::Process {
            id,
            trigger,
            at: entry.at.clone(),
            callback: callback.map(|cb| ir::Callback {
                provider: cb.provider,
                row: ir::Row::Unique {
                    field: cb.field,
                    value: render(&cb.row),
                },
                outcome: render(&cb.outcome),
            }),
            delivery,
            body,
        }
    }

    /// The outbox an entry point is fed by, with the parameter that holds the
    /// row. A parameter the extractor cannot name (destructured, reassigned)
    /// leaves the consumer free, with a not-covered entry.
    fn delivery_of(
        &mut self,
        home: ClassRef<'a>,
        method: &'a MethodDefinition<'a>,
        params: &[String],
    ) -> Option<ir::Delivery> {
        let key = std::ptr::from_ref(&*method.value) as usize;
        let (decl, seen) = self.deliveries.get_mut(&key)?;
        *seen = true;
        let decl = decl.clone();
        let param = method.value.params.items.first().and_then(|p| {
            let id = p.pattern.get_binding_identifier()?;
            let symbol = id.symbol_id.get()?;
            (p.initializer.is_none() && !self.is_mutated(home.file, symbol))
                .then(|| id.name.as_str().to_owned())
        });
        match param {
            Some(param) if params.first() == Some(&param) => Some(ir::Delivery {
                entity: decl.entity,
                param,
                filter: decl.filter,
                at: decl.at,
            }),
            _ => {
                self.uncovered.insert(Uncovered::new(
                    decl.at,
                    "a consumer whose message is not a plain first parameter: it stays free, any message may reach it",
                ));
                None
            }
        }
    }

    /// A claim on a model the code also writes another way (a delete, an
    /// update, raw SQL) proves nothing: its key is unknown, so it dedupes
    /// nothing, and each such write is listed.
    fn untrust_claims(&mut self, processes: &mut [ir::Process]) {
        fn walk(ops: &mut [ir::Op], models: &BTreeSet<String>) {
            for op in ops {
                match op {
                    ir::Op::Claim { entity, key, .. } if models.contains(entity) => {
                        for v in key.values_mut() {
                            *v = "?".into();
                        }
                    }
                    ir::Op::Transaction { body, .. }
                    | ir::Op::ForEach { body, .. }
                    | ir::Op::Block { body, .. } => {
                        walk(body, models);
                    }
                    ir::Op::If {
                        then, otherwise, ..
                    } => {
                        walk(then, models);
                        walk(otherwise, models);
                    }
                    _ => {}
                }
            }
        }
        fn claimed(ops: &[ir::Op], out: &mut BTreeSet<String>) {
            for op in ops {
                match op {
                    ir::Op::Claim { entity, .. } => {
                        out.insert(entity.clone());
                    }
                    ir::Op::Transaction { body, .. }
                    | ir::Op::ForEach { body, .. }
                    | ir::Op::Block { body, .. } => {
                        claimed(body, out);
                    }
                    ir::Op::If {
                        then, otherwise, ..
                    } => {
                        claimed(then, out);
                        claimed(otherwise, out);
                    }
                    _ => {}
                }
            }
        }
        let mut models = BTreeSet::new();
        for p in processes.iter() {
            claimed(&p.body, &mut models);
        }
        let mut written: BTreeSet<String> = self
            .untracked_writes
            .iter()
            .filter(|(m, _)| models.contains(m))
            .map(|(m, _)| m.clone())
            .collect();
        // A marker with a relation may lose rows the code never names: a
        // cascade from the row it points at, a nested write from the other
        // side. Not trusted either, listed at the model.
        let rel = self.p.schema_rel.clone();
        for model in &models {
            let Some(def) = self.p.schema.model(model) else {
                continue;
            };
            let related = def
                .fields
                .iter()
                .find(|f| self.p.schema.model(&f.ty).is_some());
            if let Some(f) = related {
                written.insert(model.clone());
                self.uncovered.insert(Uncovered::new(
                    Loc {
                        file: rel.clone(),
                        line: f.at.line,
                        column: f.at.column,
                    },
                    format!(
                        "{model}, whose rows an insert that skips duplicates marks, is related to another model: a cascade or a nested write may remove a marker, so it is not trusted and dedupes nothing"
                    ),
                ));
            }
        }
        for (model, at) in &self.untracked_writes {
            if written.contains(model) {
                self.uncovered.insert(Uncovered::new(
                    at.clone(),
                    format!(
                        "a write of {model}, whose rows an insert that skips duplicates marks: the marker is not trusted, it dedupes nothing"
                    ),
                ));
            }
        }
        for p in processes.iter_mut() {
            walk(&mut p.body, &written);
        }
    }

    /// `delivers` links whose method no entry point was made from.
    fn unused_deliveries(&self) -> Result<(), miette::Report> {
        match self.deliveries.values().find(|(_, seen)| !seen) {
            Some((d, _)) => Err(miette::miette!(
                "{}: `delivers` names a method that is not an entry point (a controller route, message handler, queue processor or cron)",
                d.at
            )),
            None => Ok(()),
        }
    }

    /// The `calls` declaration of the function with this key.
    pub(crate) fn counted_calls(&self, key: usize) -> Option<&CallsDecl> {
        self.counted.get(&key)
    }

    /// The callback link of an entry point, with its row and outcome named
    /// by the method's parameters. A link the extractor cannot name (a
    /// destructured or reassigned parameter) is listed as not covered, and
    /// the process stays adversarial.
    fn callback_of(
        &mut self,
        home: ClassRef<'a>,
        method: &'a MethodDefinition<'a>,
    ) -> Option<CallbackNames> {
        let key = std::ptr::from_ref(&*method.value) as usize;
        let (link, seen) = self.callbacks.get_mut(&key)?;
        *seen = true;
        let link = link.clone();
        let outcome = link.outcome.clone().expect("a callback has an outcome");
        let name_of = |x: &Self, arg: &ArgPath| -> Option<Name> {
            let param = method.value.params.items.get(arg.index)?;
            let id = param.pattern.get_binding_identifier()?;
            let symbol = id.symbol_id.get()?;
            if x.is_mutated(home.file, symbol) || param.initializer.is_some() {
                return None;
            }
            let mut name = Name::param(id.name.as_str());
            for key in &arg.path {
                name = name.child(key);
            }
            Some(name)
        };
        match (name_of(self, &link.row.1), name_of(self, &outcome)) {
            (Some(row), Some(outcome)) => Some(CallbackNames {
                provider: link.provider.clone(),
                field: link.row.0.clone(),
                row,
                outcome,
            }),
            _ => {
                self.uncovered.insert(Uncovered::new(
                    link.at.clone(),
                    "a callback whose row or outcome is not a plain parameter of the method: what it says stays any value",
                ));
                None
            }
        }
    }

    /// Callback links whose method no entry point was made from: their
    /// outcome is not read anywhere, which the report says.
    fn report_unused_callbacks(&mut self) {
        let unused: Vec<Loc> = self
            .callbacks
            .values()
            .filter(|(_, seen)| !seen)
            .map(|(link, _)| link.at.clone())
            .collect();
        for at in unused {
            self.uncovered.insert(Uncovered::new(
                at,
                "`callback` names a method that is not an entry point: nothing hears from the provider there",
            ));
        }
    }

    /// The `answers` link of the function with this key.
    pub(crate) fn answer_link(&self, key: usize) -> Option<&Link> {
        self.answers.get(&key)
    }

    pub(crate) fn fresh_id(&mut self) -> u32 {
        self.next_id += 1;
        self.next_id
    }

    fn is_mutated(&self, file: FileId, symbol: SymbolId) -> bool {
        self.p.files[file]
            .semantic
            .scoping()
            .symbol_is_mutated(symbol)
    }

    pub(crate) fn frame(&self) -> &Frame<'a> {
        self.frames
            .last()
            .expect("a frame is always open while interpreting")
    }

    pub(crate) fn frame_mut(&mut self) -> &mut Frame<'a> {
        self.frames
            .last_mut()
            .expect("a frame is always open while interpreting")
    }

    pub(crate) fn file(&self) -> FileId {
        self.frame().file
    }

    pub(crate) fn loc(&self, span: Span) -> Loc {
        self.p.loc(self.file(), span.start)
    }

    pub(crate) fn site(&self, span: Span) -> Site {
        Site {
            at: self.loc(span),
            via: self.frame().via.to_vec(),
        }
    }

    pub(crate) fn emit(&mut self, op: IOp) {
        if !matches!(
            op,
            IOp::If { .. }
                | IOp::Tx { .. }
                | IOp::ForEach { .. }
                | IOp::Throw { .. }
                | IOp::Exit(_)
                | IOp::Block { .. }
        ) {
            self.clock += 1;
        }
        self.block.push(op);
    }

    pub(crate) fn uncover(&mut self, span: Span, why: impl Into<String>) {
        let at = self.loc(span);
        self.uncovered.insert(Uncovered::new(at, why));
    }

    /// Records an uncovered entry whose omission from the IR matches database
    /// runtime semantics exactly (`exact: true`).
    pub(crate) fn uncover_exact(&mut self, span: Span, why: impl Into<String>) {
        let at = self.loc(span);
        self.uncovered.insert(Uncovered::exact(at, why));
    }

    /// Anything may happen to `entity` here.
    pub(crate) fn havoc(&mut self, entity: usize, span: Span, why: impl Into<String>) {
        // Code the extractor cannot follow may create rows with any id, and
        // give any field a value.
        self.ents[entity].generated.clear();
        self.ents[entity].set_later.clear();
        self.moved_keys.insert((entity, None));
        let site = self.site(span);
        self.emit(IOp::Havoc {
            entity,
            fields: None,
            site,
        });
        self.uncover(span, why);
    }

    /// Anything may happen to every tracked entity here.
    pub(crate) fn havoc_all(&mut self, span: Span, why: impl Into<String>) {
        let site = self.site(span);
        for entity in 0..self.ents.len() {
            self.ents[entity].generated.clear();
            self.ents[entity].set_later.clear();
            self.moved_keys.insert((entity, None));
            self.emit(IOp::Havoc {
                entity,
                fields: None,
                site: site.clone(),
            });
        }
        if !self.ents.is_empty() {
            self.uncover(span, why);
        }
    }

    /// Flags any loaded project file that imports a secondary database driver
    /// (`pg`, `knex`, `typeorm`, `kysely`, `drizzle-orm`, `pg-boss`, etc.).
    /// Under soundness assumption H1, writes outside the configured data-access
    /// adapter are not modeled and must surface as `not covered`.
    fn report_secondary_db_drivers(&mut self) {
        let mut hits: Vec<(FileId, Span, String)> = Vec::new();
        for (file, source) in self.p.files.iter().enumerate() {
            for node in source.semantic.nodes().iter() {
                match node.kind() {
                    oxc_ast::AstKind::ImportDeclaration(imp) if imp.import_kind.is_value() => {
                        if let Some(spec) = imp.source.value.as_str()
                            && self.p.resolve(file, spec).is_none()
                            && crate::config::is_secondary_db_driver(spec)
                        {
                            hits.push((file, imp.span, spec.to_owned()));
                        }
                    }
                    oxc_ast::AstKind::TSImportEqualsDeclaration(ie)
                        if ie.import_kind.is_value() =>
                    {
                        if let oxc_ast::ast::TSModuleReference::ExternalModuleReference(ext) =
                            &ie.module_reference
                            && let Some(spec) = ext.expression.value.as_str()
                            && self.p.resolve(file, spec).is_none()
                            && crate::config::is_secondary_db_driver(spec)
                        {
                            hits.push((file, ie.span, spec.to_owned()));
                        }
                    }
                    oxc_ast::AstKind::CallExpression(call) => {
                        if interp::strip_parens(&call.callee).is_specific_id("require")
                            && let Some(oxc_ast::ast::Argument::StringLiteral(s)) =
                                call.arguments.first()
                            && let Some(spec) = s.value.as_str()
                            && self.p.resolve(file, spec).is_none()
                            && crate::config::is_secondary_db_driver(spec)
                        {
                            hits.push((file, call.span, spec.to_owned()));
                        }
                    }
                    oxc_ast::AstKind::ExportAllDeclaration(exp) if exp.export_kind.is_value() => {
                        if let Some(spec) = exp.source.value.as_str()
                            && self.p.resolve(file, spec).is_none()
                            && crate::config::is_secondary_db_driver(spec)
                        {
                            hits.push((file, exp.span, spec.to_owned()));
                        }
                    }
                    oxc_ast::AstKind::ExportFromDeclaration(exp) if exp.export_kind.is_value() => {
                        if let Some(spec) = exp.source.value.as_str()
                            && self.p.resolve(file, spec).is_none()
                            && crate::config::is_secondary_db_driver(spec)
                        {
                            hits.push((file, exp.span, spec.to_owned()));
                        }
                    }
                    oxc_ast::AstKind::ImportExpression(imp) => {
                        if let oxc_ast::ast::Expression::StringLiteral(s) =
                            interp::strip_parens(&imp.source)
                            && let Some(spec) = s.value.as_str()
                            && self.p.resolve(file, spec).is_none()
                            && crate::config::is_secondary_db_driver(spec)
                        {
                            hits.push((file, imp.span, spec.to_owned()));
                        }
                    }
                    _ => {}
                }
            }
        }
        for (file, span, spec) in hits {
            let at = self.p.loc(file, span.start);
            self.uncovered.insert(Uncovered::new(
                at,
                format!(
                    "imports secondary database driver `{spec}`: writes through clients other than the configured data-access adapter are not modeled"
                ),
            ));
        }
    }

    pub(crate) fn new_bind(
        &mut self,
        kind: BindKind,
        entity: Option<usize>,
        base: Option<String>,
        source: Option<BindId>,
    ) -> BindId {
        self.binds.push(BindInfo {
            kind,
            entity,
            base,
            source,
            whole_row: true,
            row: None,
        });
        self.binds.len() - 1
    }

    /// Where a call through `h` goes from here: an ambient client follows the
    /// open ambient transaction.
    pub(crate) fn here(&self, h: Handle) -> Handle {
        match (h, self.ambient) {
            (Handle::Ambient, Some(tx)) => Handle::Tx(tx),
            (Handle::Ambient, None) => Handle::Client,
            (h, _) => h,
        }
    }

    /// The handle a statement must use to run where the code puts it.
    pub(crate) fn handle_ok(&self, h: Handle) -> bool {
        match self.txs.last() {
            Some(tx) => h == Handle::Tx(*tx),
            None => h == Handle::Client,
        }
    }

    pub(crate) fn entity_name(&self, entity: usize) -> &str {
        &self.ents[entity].name
    }

    /// The functions the promises file cuts, by the key `Func::key` gives
    /// them. A cut that names nothing in the project is an error.
    fn resolve_cuts(&mut self, cuts: &[Cut]) -> Result<(), miette::Report> {
        for cut in cuts {
            match self.resolve_target(&cut.target) {
                Some(key) => {
                    self.cuts.insert(key);
                }
                None => {
                    return Err(miette::miette!(
                        "{}: `cut` names no function or method of the project's code",
                        cut.at
                    ));
                }
            }
        }
        Ok(())
    }

    /// The functions `answers` and `callback` link to a provider. A link
    /// that names nothing in the project is an error.
    fn resolve_links(&mut self, promises: &Promises) -> Result<(), miette::Report> {
        for (link, callback) in promises
            .answers
            .iter()
            .map(|l| (l, false))
            .chain(promises.callbacks.iter().map(|l| (l, true)))
        {
            let what = if callback { "callback" } else { "answers" };
            let Some(key) = self.resolve_target(&link.target) else {
                return Err(miette::miette!(
                    "{}: `{what}` names no function or method of the project's code",
                    link.at
                ));
            };
            let taken = if callback {
                self.callbacks.insert(key, (link.clone(), false)).is_some()
            } else {
                self.answers.insert(key, link.clone()).is_some()
            };
            if taken {
                return Err(miette::miette!(
                    "{}: `{what}` links this function a second time",
                    link.at
                ));
            }
        }
        for d in &promises.deliveries {
            let Some(key) = self.resolve_target(&d.target) else {
                return Err(miette::miette!(
                    "{}: `delivers` names no function or method of the project's code",
                    d.at
                ));
            };
            self.deliveries.insert(key, (d.clone(), false));
        }
        for c in &promises.calls {
            let Some(key) = self.resolve_target(&c.target) else {
                return Err(miette::miette!(
                    "{}: `calls` names no function or method of the project's code",
                    c.at
                ));
            };
            self.counted.insert(key, c.clone());
        }
        Ok(())
    }

    /// The key `Func::key` gives the function a target names.
    fn resolve_target(&mut self, target: &CutTarget) -> Option<usize> {
        {
            let (specifier, name, member) = match target {
                CutTarget::Function { specifier, name } => (specifier, name, None),
                CutTarget::Method {
                    specifier,
                    class,
                    method,
                    is_static,
                } => (specifier, class, Some((method.as_str(), *is_static))),
            };
            let export = match name {
                ImportName::Named(n) => n.as_str(),
                ImportName::Default => "default",
                ImportName::Namespace => "",
            };
            let value = match self.p.resolve_from_root(specifier) {
                Some(file) if !export.is_empty() => self.export_value_of(file, export),
                _ => Value::Unknown,
            };
            match (value, member) {
                (Value::Func(f), None) => Some(f.key()),
                (Value::Class(class), Some((method, is_static))) => {
                    class.class.body.body.iter().find_map(|e| match e {
                        ClassElement::MethodDefinition(m)
                            if m.r#static == is_static
                                && m.kind == MethodDefinitionKind::Method
                                && m.value.body.is_some()
                                && interp::key_name(&m.key).as_deref() == Some(method) =>
                        {
                            Some(std::ptr::from_ref(&*m.value) as usize)
                        }
                        _ => None,
                    })
                }
                _ => None,
            }
        }
    }

    /// Whether the promises file cuts the function with this key.
    pub(crate) fn is_cut(&self, key: usize) -> bool {
        self.cuts.contains(&key)
    }

    fn transition_tables(&mut self) -> Vec<ir::TransitionTable> {
        let mut out = Vec::new();
        for file in 0..self.p.files.len() {
            for stmt in &self.p.files[file].program.body {
                let decl = match stmt {
                    Statement::VariableDeclaration(v) => &**v,
                    Statement::ExportDeclaration(e) => match &e.declaration {
                        Declaration::VariableDeclaration(v) => &**v,
                        _ => continue,
                    },
                    _ => continue,
                };
                for d in &decl.declarations {
                    let Some(id) = d.id.get_binding_identifier() else {
                        continue;
                    };
                    let name = id.name.as_str();
                    if !name.ends_with("_PREDECESSORS") {
                        continue;
                    }
                    if let Some(table) = self.transition_table(file, d, name) {
                        out.push(table);
                    } else {
                        let at = self.p.loc(file, id.span.start);
                        self.uncovered.insert(Uncovered::new(
                            at,
                            format!(
                                "{name} looks like a transition table, but the extractor cannot read it, so follows-transition-table cannot use it"
                            ),
                        ));
                    }
                }
            }
        }
        out
    }

    fn transition_table(
        &mut self,
        file: FileId,
        decl: &'a oxc_ast::ast::VariableDeclarator<'a>,
        name: &str,
    ) -> Option<ir::TransitionTable> {
        let id = decl.id.get_binding_identifier()?;
        let value = self.module_value(file, id.symbol_id.get()?);
        let Value::Object(obj) = value else {
            return None;
        };
        if obj.opaque {
            return None;
        }
        // The entity: from the annotation `Record<XStatus, XStatus[]>` when
        // it names a database enum, or else the one entity whose states
        // cover the keys (`Partial<...>`, an enum of the code that mirrors
        // the database's, no annotation).
        let annotated = decl
            .type_annotation
            .as_ref()
            .and_then(|t| match &t.type_annotation {
                TSType::TSTypeReference(r) => r.type_arguments.as_ref().and_then(|args| match args
                    .params
                    .first()?
                {
                    TSType::TSTypeReference(k) => Some(k.type_name.to_string()),
                    _ => None,
                }),
                _ => None,
            })
            .filter(|name| self.p.schema.enum_def(name).is_some());
        let entity = match annotated {
            Some(enum_name) => self.ents.iter().position(|e| {
                e.status_field.as_ref().is_some_and(|field| {
                    self.p.schema.models[e.model]
                        .field(field)
                        .is_some_and(|f| f.ty == enum_name)
                })
            })?,
            None => {
                let fits: Vec<usize> = (0..self.ents.len())
                    .filter(|&e| {
                        self.ents[e].status_field.is_some()
                            && obj
                                .props
                                .iter()
                                .all(|(k, _)| self.ents[e].states.contains(k))
                    })
                    .collect();
                match fits.as_slice() {
                    [one] => *one,
                    _ => return None,
                }
            }
        };
        let states = self.ents[entity].states.clone();
        let mut predecessors = Vec::new();
        for state in &states {
            let Some((_, v)) = obj.props.iter().rev().find(|(k, _)| k == state) else {
                continue;
            };
            let Value::Array(items) = v else {
                return None;
            };
            let mut from = Vec::new();
            for item in items.iter() {
                let s = item.as_str().filter(|s| states.iter().any(|x| x == s))?;
                from.push(s.to_owned());
            }
            from.sort_by_key(|s| states.iter().position(|x| x == s));
            predecessors.push((state.clone(), from));
        }
        if obj.props.iter().any(|(k, _)| !states.contains(k)) {
            return None;
        }
        Some(ir::TransitionTable {
            name: name.into(),
            entity: self.ents[entity].name.clone(),
            at: self.p.loc(file, id.span.start),
            predecessors,
        })
    }
}

/// Where a method starts, after its decorators.
pub(crate) fn method_start(p: &Project<'_>, file: FileId, method: &MethodDefinition<'_>) -> u32 {
    let Some(last) = method.decorators.iter().map(|d| d.span.end).max() else {
        return method.span.start;
    };
    let text = p.files[file].text;
    let mut i = last as usize;
    let bytes = text.as_bytes();
    loop {
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if text[i..].starts_with("//") {
            i += text[i..].find('\n').unwrap_or(text.len() - i);
        } else if text[i..].starts_with("/*") {
            i += text[i..].find("*/").map_or(text.len() - i, |e| e + 2);
        } else {
            break;
        }
    }
    u32::try_from(i).unwrap_or(method.span.start)
}

/// Makes unknown the key of each lock on a parent row whose key field some
/// write moves: the lock no longer names one parent.
fn drop_moved_parent_locks(ops: &mut [ir::Op], ex: &Extractor<'_, '_>) {
    for op in ops {
        match op {
            ir::Op::Lock {
                lock: ir::Lock::Key { key },
                ..
            } => {
                let moved = match key {
                    ir::Key::Known { parts, .. } => match parts.first() {
                        Some(ir::KeyPart::Text(t)) => {
                            ex.parent_locks.get(t).is_some_and(|(e, fk)| {
                                ex.moved_keys.contains(&(*e, None))
                                    || ex.moved_keys.contains(&(*e, Some(fk.clone())))
                            })
                        }
                        _ => false,
                    },
                    ir::Key::Unknown => false,
                };
                if moved {
                    *key = ir::Key::Unknown;
                }
            }
            ir::Op::If {
                then, otherwise, ..
            } => {
                drop_moved_parent_locks(then, ex);
                drop_moved_parent_locks(otherwise, ex);
            }
            ir::Op::Transaction { body, .. }
            | ir::Op::ForEach { body, .. }
            | ir::Op::Block { body, .. } => drop_moved_parent_locks(body, ex),
            _ => {}
        }
    }
}

/// Keeps in each write's `sets` only the fields the entity sets after it is
/// created.
fn keep_set_later(ops: &mut [ir::Op], ents: &[EntityInfo]) {
    for op in ops {
        match op {
            ir::Op::Write { entity, sets, .. } => {
                let later = ents
                    .iter()
                    .find(|e| e.name == *entity)
                    .map(|e| &e.set_later);
                sets.retain(|f| later.is_some_and(|l| l.contains(f)));
            }
            ir::Op::If {
                then, otherwise, ..
            } => {
                keep_set_later(then, ents);
                keep_set_later(otherwise, ents);
            }
            ir::Op::Transaction { body, .. }
            | ir::Op::ForEach { body, .. }
            | ir::Op::Block { body, .. } => keep_set_later(body, ents),
            _ => {}
        }
    }
}
