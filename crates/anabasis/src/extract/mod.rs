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
mod escape;
mod finalize;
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
    Argument, Class, ClassElement, Declaration, Decorator, ExportDefaultDeclarationKind,
    Expression, MethodDefinition, MethodDefinitionKind, ObjectPropertyKind, Statement,
    TSAccessibility, TSType,
};
use oxc_semantic::SymbolId;
use oxc_span::{GetSpan, Span};

use crate::adapter::framework::NestJs;
use crate::adapter::generic::Generic;
use crate::adapter::{self, Framework};
use crate::check::report::CallCounts;
use crate::config::EntryPointMode;
use crate::ir::{self, Ir, Loc, Trigger, Uncovered};
use crate::project::{FileId, ImportName, Project};
use crate::promises::{ArgPath, CallsDecl, Cut, CutTarget, DeliveryDecl, Link, Promises};
use ops::{BindId, ExitId, IOp, Name, Site};
use value::{ClassRef, Func, FuncKind, Handle, Instance, Value};

/// An entity: a model whose `status` field is typed by an enum, or one a
/// user promise names.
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
    /// For an outbox some consumer is fed by: the text fields its delivery
    /// filters on, which a create records when it sets them to a literal.
    pub tags: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum BindKind {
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
    /// Database call sites the interpreter went through: (file, span start).
    pub visited: HashSet<(FileId, u32)>,
    /// What each call site ran: one target, several, or havoc.
    pub callees: callees::Callees,
    module_values: HashMap<(FileId, SymbolId), Value<'a>>,
    module_pending: HashSet<(FileId, SymbolId)>,
    fn_taint: HashMap<(usize, usize), Option<bool>>,
    class_taint: HashMap<(usize, usize), Option<bool>>,
    /// Functions whose database calls were already counted as reached.
    marked: HashSet<usize>,
    /// The framework adapter: entry points and dependency injection.
    pub(crate) framework: Rc<dyn Framework>,
    /// Properties written in memory anywhere in the project.
    pub writes: writes::WriteSet<'a>,
    /// Values of reads and inputs handed to code the extractor cannot
    /// follow, which may have changed what they hold: names below them are
    /// unknown. Handing out `event.id` changes nothing above it (`event.type`
    /// is still what it was); handing out `event` changes every field.
    pub dirty: HashSet<ops::Name>,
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
    /// The store of the ambient wrapper whose body is being inlined.
    pub ambient_store: Option<interp::AmbientStore>,
    /// The store of the open ambient transaction, with its id: inside it,
    /// `getStore()` on that store is the context the wrapper put there.
    pub ambient_ctx: Option<(interp::AmbientStore, u32)>,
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
    /// The summary being computed called code it lost track of.
    pub summary_lost: bool,
}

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
    start: u32,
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
    let nestjs = Box::new(NestJs::new(project.files.iter().map(|f| f.text)));
    let framework: Box<dyn Framework> = match project.config.entry_points.mode {
        EntryPointMode::Framework => nestjs,
        EntryPointMode::Generic => Box::new(Generic::new(nestjs)),
    };
    extract_with_counts(project, promises, framework)
}

/// [`extract`] with another framework adapter.
#[cfg(test)]
pub(crate) fn extract_with(
    project: &Project<'_>,
    promises: &Promises,
    framework: Box<dyn Framework>,
) -> Result<Ir, miette::Report> {
    extract_with_counts(project, promises, framework).map(|(ir, _)| ir)
}

fn extract_with_counts(
    project: &Project<'_>,
    promises: &Promises,
    framework: Box<dyn Framework>,
) -> Result<(Ir, CallCounts), miette::Report> {
    let framework: Rc<dyn Framework> = Rc::from(framework);
    // An `Int` field a promise does not name, but that the filter of a write
    // changing what it names tests, decides that write: it is tracked too,
    // and so are the writes of it, until the set closes (backward slicing).
    // Extraction is cheap, so it runs again with the wider set.
    let mut extra: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    loop {
        let (ir, wanted, counts) = extract_once(project, promises, &extra, framework.clone())?;
        let mut grew = false;
        for (entity, fields) in wanted {
            let set = extra.entry(entity).or_default();
            for f in fields {
                grew |= set.insert(f);
            }
        }
        if !grew {
            return Ok((ir, counts));
        }
    }
}

type Wanted = BTreeMap<String, BTreeSet<String>>;

fn extract_once(
    project: &Project<'_>,
    promises: &Promises,
    extra: &Wanted,
    framework: Rc<dyn Framework>,
) -> Result<(Ir, Wanted, CallCounts), miette::Report> {
    let mut ex = Extractor::new(project, promises, extra);
    ex.framework = framework;
    ex.resolve_cuts(&promises.cuts)?;
    ex.resolve_links(promises)?;
    let mut processes = Vec::new();
    let mut processed = HashSet::new();
    for file in 0..project.files.len() {
        for class in top_level_classes(project, file) {
            ex.extract_class(ClassRef { file, class }, &mut processes, &mut processed);
        }
        if let Some(trigger) = ex.framework.exported_trigger() {
            let (functions, unread) = exported_functions(project, file);
            for (id, kind, start, member) in functions {
                // A method of an object may reach anything through `this`.
                let this = match kind {
                    FuncKind::Function(_) if member => Value::Reaching(Rc::new(Vec::new())),
                    _ => Value::Unknown,
                };
                let process = ex.generic_entry(file, None, this, kind, id, start, trigger.clone());
                processes.extend(process);
            }
            for start in unread {
                ex.uncovered.insert(Uncovered {
                    at: project.loc(file, start),
                    why: UNREAD.to_owned(),
                });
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
    ex.report_unrecognized_entry_points(&processed);
    ex.report_unused_callbacks();
    ex.unused_deliveries()?;
    ex.untrust_claims(&mut processes);
    ex.report_unreached_sites();
    // After the processes: which ids no create sets is known only then.
    let entities = ex.entities_ir();
    let ir = Ir {
        ir: ir::VERSION,
        entities,
        processes,
        transition_tables,
        promises: promises.promises.clone(),
        providers: promises.providers.clone(),
        uncovered: ex.uncovered.into_iter().collect(),
    };
    Ok((ir, ex.wanted, ex.callees.counts()))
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

/// The top-level declarations a file exports (`export class`, `export
/// function`, `export const`, `export default`, `export { name }`), by
/// their binding.
fn exported_symbols(project: &Project<'_>, file: FileId) -> HashSet<SymbolId> {
    project.files[file]
        .exports
        .values()
        .filter_map(|e| match e {
            crate::project::Export::Local(symbol) => Some(*symbol),
            crate::project::Export::From { .. } => None,
        })
        .collect()
}

/// Whether a top-level class is exported from its file. An anonymous
/// `export default class` is.
fn is_exported(project: &Project<'_>, class: ClassRef<'_>) -> bool {
    match class.class.id.as_ref().and_then(|id| id.symbol_id.get()) {
        Some(symbol) => exported_symbols(project, class.file).contains(&symbol),
        None => true,
    }
}

/// A function generic mode may take as an entry point: its id, its code,
/// where it starts, and whether it is a member of an object (its `this` is
/// that object).
type GenericFn<'a> = (String, FuncKind<'a>, u32, bool);

/// What `uncovered` says of exported code generic mode does not read.
const UNREAD: &str = "exported code generic mode does not take as an entry point: what it does is in the model only where an entry point calls it";

/// The exported top-level functions of a file: declarations, `const`
/// bindings of a function or arrow (or of another such function of the
/// file), the function members of an exported object literal (`obj.key`),
/// and the default export. Any other exported value holding code (a class
/// expression, a method shorthand, a nested object, a function handed to a
/// call) is not read: its start, for `uncovered`, is in the second list.
fn exported_functions<'a>(project: &Project<'a>, file: FileId) -> (Vec<GenericFn<'a>>, Vec<u32>) {
    let exported = exported_symbols(project, file);
    let is_exported = |id: &oxc_ast::ast::BindingIdentifier<'_>| {
        id.symbol_id.get().is_some_and(|s| exported.contains(&s))
    };
    let mut out = Vec::new();
    let mut unread = Vec::new();
    for stmt in &project.files[file].program.body {
        let decl = match stmt {
            Statement::ExportDeclaration(e) => &e.declaration,
            Statement::ExportDefaultDeclaration(e) => {
                match &e.declaration {
                    ExportDefaultDeclarationKind::FunctionDeclaration(f) => {
                        let name = f.id.as_ref().map_or("default", |id| id.name.as_str());
                        out.push((name.to_owned(), FuncKind::Function(f), f.span.start, false));
                    }
                    other => {
                        if let Some(e) = other.as_expression() {
                            generic_value(project, file, "default", e, &mut out, &mut unread);
                        }
                    }
                }
                continue;
            }
            // Exported by a list (`export { name }`).
            other => match other.as_declaration() {
                Some(d) => d,
                None => continue,
            },
        };
        match decl {
            Declaration::FunctionDeclaration(f) => {
                // An overload signature has no body: the implementation
                // comes as a declaration of its own.
                if let Some(id) = f.id.as_ref().filter(|id| is_exported(id))
                    && f.body.is_some()
                {
                    out.push((
                        id.name.as_str().to_owned(),
                        FuncKind::Function(f),
                        f.span.start,
                        false,
                    ));
                }
            }
            Declaration::VariableDeclaration(v) => {
                for d in &v.declarations {
                    let Some(id) = d.id.get_binding_identifier().filter(|id| is_exported(id))
                    else {
                        continue;
                    };
                    if let Some(init) = &d.init {
                        generic_value(project, file, id.name.as_str(), init, &mut out, &mut unread);
                    }
                }
            }
            _ => {}
        }
    }
    (out, unread)
}

/// The functions of an exported value named `name`.
fn generic_value<'a>(
    project: &Project<'a>,
    file: FileId,
    name: &str,
    e: &'a Expression<'a>,
    out: &mut Vec<GenericFn<'a>>,
    unread: &mut Vec<u32>,
) {
    match interp::strip_parens(e) {
        Expression::ArrowFunctionExpression(f) => {
            out.push((name.to_owned(), FuncKind::Arrow(f), f.span.start, false));
        }
        Expression::FunctionExpression(f) => {
            out.push((name.to_owned(), FuncKind::Function(f), f.span.start, false));
        }
        Expression::Identifier(id) => match local_function(project, file, id) {
            Some(kind) => out.push((name.to_owned(), kind, id.span.start, false)),
            None if names_code(project, file, id) => unread.push(id.span.start),
            None => {}
        },
        Expression::ObjectExpression(o) => {
            for prop in &o.properties {
                let ObjectPropertyKind::ObjectProperty(p) = prop else {
                    if prop_has_code(prop) {
                        unread.push(prop.span().start);
                    }
                    continue;
                };
                let key = interp::key_name(&p.key);
                let read = key.and_then(|key| {
                    let member = format!("{name}.{key}");
                    match interp::strip_parens(&p.value) {
                        Expression::ArrowFunctionExpression(f) => {
                            Some((member, FuncKind::Arrow(f), p.span.start, true))
                        }
                        Expression::FunctionExpression(f) => {
                            Some((member, FuncKind::Function(f), p.span.start, true))
                        }
                        Expression::Identifier(id) => local_function(project, file, id)
                            .map(|kind| (member, kind, p.span.start, true)),
                        _ => None,
                    }
                });
                match read {
                    Some(entry) => out.push(entry),
                    None => {
                        let value_names_code = match interp::strip_parens(&p.value) {
                            Expression::Identifier(id) => names_code(project, file, id),
                            _ => false,
                        };
                        if value_names_code || has_code(&p.value) {
                            unread.push(p.span.start);
                        }
                    }
                }
            }
        }
        other => {
            if has_code(other) {
                unread.push(other.span().start);
            }
        }
    }
}

/// Finds code (a function, an arrow or a class) anywhere in a node.
#[derive(Default)]
struct CodeFinder(bool);

impl<'a> oxc_ast_visit::Visit<'a> for CodeFinder {
    fn visit_function(&mut self, _: &oxc_ast::ast::Function<'a>, _: oxc_semantic::ScopeFlags) {
        self.0 = true;
    }
    fn visit_arrow_function_expression(&mut self, _: &oxc_ast::ast::ArrowFunctionExpression<'a>) {
        self.0 = true;
    }
    fn visit_class(&mut self, _: &oxc_ast::ast::Class<'a>) {
        self.0 = true;
    }
}

/// Whether an expression holds code anywhere inside it.
fn has_code(e: &Expression<'_>) -> bool {
    use oxc_ast_visit::Visit;
    let mut f = CodeFinder::default();
    f.visit_expression(e);
    f.0
}

/// Whether a member of an object literal holds code (a method shorthand,
/// a getter, a spread of an object holding methods).
fn prop_has_code(p: &ObjectPropertyKind<'_>) -> bool {
    use oxc_ast_visit::Visit;
    let mut f = CodeFinder::default();
    f.visit_object_property_kind(p);
    f.0
}

/// Whether a top-level identifier of `file` that is no function generic
/// mode reads names code anyway: a function overload signature, or a
/// `const` whose value holds code (a class expression, an object of
/// methods).
fn names_code<'a>(
    project: &Project<'a>,
    file: FileId,
    id: &oxc_ast::ast::IdentifierReference<'a>,
) -> bool {
    let sem = &project.files[file].semantic;
    let Some(symbol) = id
        .reference_id
        .get()
        .and_then(|r| sem.scoping().get_reference(r).symbol_id())
    else {
        return false;
    };
    match sem.symbol_declaration(symbol).kind() {
        oxc_ast::AstKind::Function(_) => true,
        oxc_ast::AstKind::VariableDeclarator(d) => d.init.as_ref().is_some_and(|e| has_code(e)),
        _ => false,
    }
}

/// The function a top-level identifier of `file` names: a function
/// declaration, or a `const` bound to a function or arrow.
fn local_function<'a>(
    project: &Project<'a>,
    file: FileId,
    id: &oxc_ast::ast::IdentifierReference<'a>,
) -> Option<FuncKind<'a>> {
    let sem = &project.files[file].semantic;
    let symbol = sem
        .scoping()
        .get_reference(id.reference_id.get()?)
        .symbol_id()?;
    match sem.symbol_declaration(symbol).kind() {
        oxc_ast::AstKind::Function(f) if f.body.is_some() => Some(FuncKind::Function(f)),
        oxc_ast::AstKind::VariableDeclarator(d) => {
            match d.init.as_ref().map(interp::strip_parens)? {
                Expression::ArrowFunctionExpression(f) => Some(FuncKind::Arrow(f)),
                Expression::FunctionExpression(f) => Some(FuncKind::Function(f)),
                _ => None,
            }
        }
        _ => None,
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
    fn new(p: &'p Project<'a>, promises: &Promises, extra: &Wanted) -> Self {
        let mut ents = Vec::new();
        let mut model_entity = vec![None; p.schema.models.len()];
        // The foreign keys a count of related rows ties to a promise's row,
        // by the model they are fields of.
        let mut counted: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
        for promise in &promises.promises {
            if let ir::Rule::Holds(e) = &promise.rule {
                let mut terms = Vec::new();
                e.counts(&mut terms);
                for t in terms {
                    if let ir::Term::Count { count } = t {
                        counted
                            .entry(count.entity.clone())
                            .or_default()
                            .insert(count.field.clone());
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
            // status): tracked as a value of that enum.
            let enums: BTreeMap<String, Vec<String>> = model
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
                made: BTreeSet::new(),
                set_later,
                enums,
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
        let rels: Vec<Vec<(String, String)>> = ents
            .iter()
            .map(|e| {
                if !relational.contains(&e.name) {
                    return Vec::new();
                }
                p.schema.models[e.model]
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
                    .collect()
            })
            .collect();
        for (e, r) in ents.iter_mut().zip(rels) {
            e.rels = r;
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
            visited: HashSet::new(),
            callees: callees::Callees::default(),
            module_values: HashMap::new(),
            module_pending: HashSet::new(),
            fn_taint: HashMap::new(),
            class_taint: HashMap::new(),
            marked: HashSet::new(),
            framework: Rc::new(NestJs::new(p.files.iter().map(|f| f.text))),
            writes: writes::WriteSet::of(p),
            dirty: HashSet::new(),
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
            ambient_store: None,
            ambient_ctx: None,
            ambient_opened: None,
            after_commit: HashMap::new(),
            lost_queues: HashSet::new(),
            loops: 0,
            ambient_loops: 0,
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
            summary_lost: false,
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
                        enum_name: (!values.is_empty()).then(|| def.ty.clone()),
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
            let relations: Vec<ir::Relation> = model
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
                self.uncovered.insert(Uncovered {
                    at: loc(field.at),
                    why: format!(
                        "{}.{} is optional: a NULL status is not one of the modeled states",
                        ent.name, field.name
                    ),
                });
            }
        }
        out
    }

    fn extract_class(
        &mut self,
        class: ClassRef<'a>,
        processes: &mut Vec<ir::Process>,
        processed: &mut HashSet<(usize, String)>,
    ) {
        let class_decorators = self.decorators(class.file, &class.class.decorators);
        // Generic mode: every public method of an exported concrete class
        // that reaches the database, unless the framework says more.
        let exported = self
            .framework
            .exported_trigger()
            .filter(|_| !class.class.r#abstract && is_exported(self.p, class));
        // Entry points can be inherited: walk the class and its parents, the
        // nearest declaration of each method name winning.
        let mut seen = HashSet::new();
        let mut home = Some(class);
        while let Some(declaring) = home {
            for element in &declaring.class.body.body {
                if let ClassElement::PropertyDefinition(prop) = element
                    && let Some(trigger) = &exported
                {
                    // A function field (`cancel = async (id) => ...`).
                    let kind = match prop.value.as_ref().map(interp::strip_parens) {
                        Some(Expression::ArrowFunctionExpression(f)) => FuncKind::Arrow(f),
                        Some(Expression::FunctionExpression(f)) => FuncKind::Function(f),
                        // A public field that may hold a function generic
                        // mode does not read (`cancel = doCancel`).
                        Some(value)
                            if prop.accessibility != Some(TSAccessibility::Private)
                                && !prop.key.is_private_identifier()
                                && (has_code(value)
                                    || matches!(
                                        value,
                                        Expression::Identifier(_)
                                            | Expression::StaticMemberExpression(_)
                                            | Expression::ComputedMemberExpression(_)
                                            | Expression::CallExpression(_)
                                            | Expression::ConditionalExpression(_)
                                            | Expression::LogicalExpression(_)
                                    )) =>
                        {
                            self.uncovered.insert(Uncovered {
                                at: self.p.loc(declaring.file, prop.span.start),
                                why: UNREAD.to_owned(),
                            });
                            continue;
                        }
                        _ => continue,
                    };
                    let Some(name) = interp::key_name(&prop.key) else {
                        continue;
                    };
                    if prop.accessibility == Some(TSAccessibility::Private)
                        || !seen.insert((prop.r#static, name.clone()))
                    {
                        continue;
                    }
                    let this = if prop.r#static {
                        Value::Class(class)
                    } else {
                        Value::Instance(Rc::new(Instance {
                            class,
                            fields: None,
                            container: true,
                        }))
                    };
                    let id = format!("{}.{}", class.name(), name);
                    let start = prop.span.start;
                    let entry = self.generic_entry(
                        declaring.file,
                        Some(declaring),
                        this,
                        kind,
                        id,
                        start,
                        trigger.clone(),
                    );
                    if let Some(process) = entry {
                        processes.push(process);
                        if !prop.r#static {
                            processed.insert((declaring.key(), name));
                        }
                    }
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
                if !seen.insert((method.r#static, name.clone())) {
                    continue;
                }
                let method_decorators = self.decorators(declaring.file, &method.decorators);
                let framework = if method.r#static {
                    None
                } else {
                    self.framework
                        .trigger(&class_decorators, &name, &method_decorators)
                };
                if let Some(trigger) = framework {
                    let process = self.run_process(class, declaring, method, &name, trigger);
                    processes.push(process);
                    processed.insert((declaring.key(), name.clone()));
                    continue;
                }
                // A private method runs only inside the others.
                let private = method.key.is_private_identifier()
                    || method.accessibility == Some(TSAccessibility::Private);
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
                });
                let typed = self.typed_params(declaring.file, &method.value.params);
                let reaches = self.generic_reaches_db(&f, &typed);
                let before = self.uncovered.len();
                let process = self.run_process(class, declaring, method, &name, trigger);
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

    fn run_process(
        &mut self,
        class: ClassRef<'a>,
        home: ClassRef<'a>,
        method: &'a MethodDefinition<'a>,
        name: &str,
        trigger: Trigger,
    ) -> ir::Process {
        let this = this_of(class, method);
        let typed = if trigger == Trigger::Exported {
            self.typed_params(home.file, &method.value.params)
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
            start: method_start(self.p, home.file, method),
        };
        let delivery = |ex: &mut Self, params: &[String]| ex.delivery_of(home, method, params);
        let callback = |ex: &mut Self| ex.callback_of(home, method);
        self.run_entry(
            &entry,
            format!("{}.{}", class.name(), name),
            trigger,
            &delivery,
            &callback,
        )
    }

    /// The parameters of an entry point of generic mode, by what their
    /// declared types say. One that holds database access (an instance of a
    /// project class that reaches it, the client, an interface some project
    /// class implements) is that value, as an injected dependency is. Plain
    /// data stays an input. Anything else (no type, `any`, a union holding
    /// a class, a destructured object of such) is a value that may reach the
    /// database: a call through it is a havoc, never silence.
    fn typed_params(
        &mut self,
        file: FileId,
        params: &'a oxc_ast::ast::FormalParameters<'a>,
    ) -> HashMap<SymbolId, Value<'a>> {
        let mut out = HashMap::new();
        for param in &params.items {
            let ty = param.type_annotation.as_deref();
            let ids = param.pattern.get_binding_identifiers();
            let single = param.pattern.get_binding_identifier();
            if let (Some(id), Some(ty)) = (single, ty)
                && let Some(symbol) = id.symbol_id.get()
            {
                let v = self.value_of_type(file, ty);
                let holds = match &v {
                    Value::Db(_) => true,
                    Value::Instance(_) => self.value_reaches_db(&v),
                    Value::Unresolved(dep) => {
                        let dep = dep.clone();
                        !self.implementations(&dep).is_empty()
                    }
                    _ => false,
                };
                if holds {
                    if !self.is_mutated(file, symbol) {
                        out.insert(symbol, v);
                    } else {
                        out.insert(symbol, Value::Reaching(Rc::new(Vec::new())));
                    }
                    continue;
                }
            }
            let plain = match ty {
                Some(ty) => self.plain_data(file, &ty.type_annotation, 0),
                // `now = new Date()`: what the default makes.
                None => param.initializer.is_some(),
            };
            if !plain {
                for id in ids {
                    if let Some(symbol) = id.symbol_id.get() {
                        out.insert(symbol, Value::Reaching(Rc::new(Vec::new())));
                    }
                }
            }
        }
        out
    }

    /// Whether a declared type holds only data: primitives, literals,
    /// `Date`, arrays and object types of those, and project interfaces,
    /// type aliases and classes that do not reach the database.
    fn plain_data(&mut self, file: FileId, ty: &'a TSType<'a>, depth: u32) -> bool {
        if depth > 8 {
            return false;
        }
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
            TSType::TSArrayType(a) => self.plain_data(file, &a.element_type, depth + 1),
            TSType::TSUnionType(u) => u.types.iter().all(|t| self.plain_data(file, t, depth + 1)),
            TSType::TSTypeLiteral(l) => l.members.iter().all(|m| match m {
                oxc_ast::ast::TSSignature::TSPropertySignature(p) => p
                    .type_annotation
                    .as_ref()
                    .is_some_and(|t| self.plain_data(file, &t.type_annotation, depth + 1)),
                _ => false,
            }),
            TSType::TSTypeReference(r) => {
                let oxc_ast::ast::TSTypeName::IdentifierReference(id) = &r.type_name else {
                    return false;
                };
                if matches!(
                    id.name.as_str(),
                    "Date" | "Array" | "ReadonlyArray" | "Record" | "Partial" | "Readonly"
                ) {
                    return r.type_arguments.as_ref().is_none_or(|args| {
                        args.params
                            .iter()
                            .all(|t| self.plain_data(file, t, depth + 1))
                    });
                }
                let Some((f, symbol)) = self.declaration(file, id) else {
                    return false;
                };
                match self.p.files[f].semantic.symbol_declaration(symbol).kind() {
                    oxc_ast::AstKind::TSInterfaceDeclaration(_)
                    | oxc_ast::AstKind::TSTypeAliasDeclaration(_)
                    | oxc_ast::AstKind::TSEnumDeclaration(_) => {
                        let dep = value::Unresolved {
                            name: id.name.as_str().to_owned(),
                            file: f,
                            symbol,
                        };
                        self.implementations(&dep).is_empty()
                    }
                    oxc_ast::AstKind::Class(_) => {
                        let v = self.lookup_in(file, id);
                        !self.value_reaches_db(&v)
                    }
                    _ => false,
                }
            }
            _ => false,
        }
    }

    /// Whether the code of an entry point of generic mode reaches the
    /// database, its parameters bound by their declared types.
    fn generic_reaches_db(
        &mut self,
        f: &Rc<Func<'a>>,
        typed: &HashMap<SymbolId, Value<'a>>,
    ) -> bool {
        if typed.is_empty() {
            self.func_reaches_db(f)
        } else {
            self.counted_calls(f.key()).is_some() || self.scan_func_with(f, false, typed.clone())
        }
    }

    /// A function of generic mode (exported, a member of an exported
    /// object, a function field of an exported class) as an entry point,
    /// when its code reaches the database.
    #[allow(clippy::too_many_arguments)]
    fn generic_entry(
        &mut self,
        file: FileId,
        home: Option<ClassRef<'a>>,
        this: Value<'a>,
        kind: FuncKind<'a>,
        id: String,
        start: u32,
        trigger: Trigger,
    ) -> Option<ir::Process> {
        let (params, body, arrow, span) = match kind {
            FuncKind::Function(f) => (&*f.params, f.body.as_deref(), None, f.span),
            FuncKind::Arrow(f) => (&*f.params, None, Some(f), f.span),
        };
        let typed = self.typed_params(file, params);
        let f = Rc::new(Func {
            file,
            kind,
            this: this.clone(),
            lexical_via: None,
            name: None,
            home,
            bound: Vec::new(),
        });
        let reaches = self.generic_reaches_db(&f, &typed);
        let entry = Entry {
            file,
            home,
            this,
            params,
            body,
            arrow,
            func: f.key(),
            span,
            start,
            typed,
        };
        let before = self.uncovered.len();
        let process = self.run_entry(&entry, id, trigger, &|_, _| None, &|_| None);
        keep_generic(reaches, process, before, self.uncovered.len())
    }

    fn run_entry(
        &mut self,
        entry: &Entry<'a>,
        id: String,
        trigger: Trigger,
        delivery_of: &dyn Fn(&mut Self, &[String]) -> Option<ir::Delivery>,
        callback_of: &dyn Fn(&mut Self) -> Option<CallbackNames>,
    ) -> ir::Process {
        self.binds.clear();
        self.dirty.clear();
        self.block.clear();
        self.txs.clear();
        self.ambient = None;
        self.ambient_pending = None;
        self.ambient_body_depth = None;
        self.ambient_store = None;
        self.ambient_ctx = None;
        self.ambient_opened = None;
        self.after_commit.clear();
        self.lost_queues.clear();
        self.loops = 0;
        self.ambient_loops = 0;
        self.pending_name = None;
        self.callback_outcome = None;
        let exit = self.fresh_id();
        self.frames = vec![Frame {
            file: entry.file,
            locals: HashMap::new(),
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
            for id in param.pattern.get_binding_identifiers() {
                let pname = id.name.as_str().to_owned();
                if let Some(symbol) = id.symbol_id.get() {
                    let v = if let Some(v) = entry.typed.get(&symbol) {
                        v.clone()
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
        let body = finalize::finalize(ops, &self.binds, &params, &self.ents);
        ir::Process {
            id,
            trigger,
            at: self.p.loc(entry.file, entry.start),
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
                self.uncovered.insert(Uncovered {
                    at: decl.at,
                    why: "a consumer whose message is not a plain first parameter: it stays free, any message may reach it".into(),
                });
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
                self.uncovered.insert(Uncovered {
                    at: Loc {
                        file: rel.clone(),
                        line: f.at.line,
                        column: f.at.column,
                    },
                    why: format!(
                        "{model}, whose rows an insert that skips duplicates marks, is related to another model: a cascade or a nested write may remove a marker, so it is not trusted and dedupes nothing"
                    ),
                });
            }
        }
        for (model, at) in &self.untracked_writes {
            if written.contains(model) {
                self.uncovered.insert(Uncovered {
                    at: at.clone(),
                    why: format!(
                        "a write of {model}, whose rows an insert that skips duplicates marks: the marker is not trusted, it dedupes nothing"
                    ),
                });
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
                self.uncovered.insert(Uncovered {
                    at: link.at.clone(),
                    why: "a callback whose row or outcome is not a plain parameter of the method: what it says stays any value".into(),
                });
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
            self.uncovered.insert(Uncovered {
                at,
                why: "`callback` names a method that is not an entry point: nothing hears from the provider there".into(),
            });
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
        self.uncovered.insert(Uncovered {
            at,
            why: why.into(),
        });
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
                        self.uncovered.insert(Uncovered {
                            at,
                            why: format!(
                                "{name} looks like a transition table, but the extractor cannot read it, so follows-transition-table cannot use it"
                            ),
                        });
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
