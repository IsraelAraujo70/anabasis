//! TypeScript + Prisma schema in, IR out.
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

mod escape;
mod finalize;
mod interp;
mod ops;
mod prisma;
mod sql;
mod taint;
mod value;
mod writes;

use std::collections::{BTreeSet, HashMap, HashSet};
use std::rc::Rc;

use oxc_ast::ast::{
    Argument, Class, ClassElement, Declaration, Decorator, ExportDefaultDeclarationKind,
    Expression, MethodDefinition, MethodDefinitionKind, Statement, TSType,
};
use oxc_semantic::SymbolId;
use oxc_span::{GetSpan, Span};

use crate::ir::{self, Ir, Loc, Trigger, Uncovered};
use crate::project::{FileId, ImportName, Project};
use crate::promises::{Cut, CutTarget, Promises};
use ops::{BindId, ExitId, IOp, Name, Site};
use value::{ClassRef, Handle, Instance, Value};

/// An entity: a model whose `status` field is typed by an enum, or one a
/// user promise names.
pub(crate) struct EntityInfo {
    pub name: String,
    /// Index in `schema.models`.
    pub model: usize,
    /// `None` when the model has no status enum.
    pub status_field: Option<String>,
    pub states: Vec<String>,
    /// The `Int` fields user promises name, in schema order.
    pub nums: Vec<String>,
    /// Unique fields whose value is made when the row is created and that no
    /// create seen so far sets (see `ir::Entity::generated`).
    pub generated: BTreeSet<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum BindKind {
    Read,
    ReadMany,
    Write,
    Element,
}

pub(crate) struct BindInfo {
    pub kind: BindKind,
    pub entity: Option<usize>,
    /// The name to start from; `None` for a loop element named after its source.
    pub base: Option<String>,
    pub source: Option<BindId>,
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
    /// Enclosing switches and loops: (exit id, is a loop).
    pub breakables: Vec<(ExitId, bool)>,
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
    module_values: HashMap<(FileId, SymbolId), Value<'a>>,
    module_pending: HashSet<(FileId, SymbolId)>,
    fn_taint: HashMap<usize, Option<bool>>,
    class_taint: HashMap<usize, Option<bool>>,
    /// Functions whose database calls were already counted as reached.
    marked: HashSet<usize>,
    kafka: bool,
    /// Properties written in memory anywhere in the project.
    pub writes: writes::WriteSet,
    /// Roots of reads and inputs that code the extractor cannot follow may
    /// have changed in memory: names through them are unknown.
    pub dirty: HashSet<ops::Root>,
    /// Above zero while evaluating module-level initializers: no calls run.
    pure: u32,
    /// Some entity has tracked numeric fields: comparisons of integers are
    /// conditions.
    pub track_nums: bool,
    /// Functions whose return value is any value (`cut` in the promises file).
    cuts: HashSet<usize>,
    // Per process.
    pub binds: Vec<BindInfo>,
    pub frames: Vec<Frame<'a>>,
    pub block: Vec<IOp>,
    pub txs: Vec<u32>,
    next_id: u32,
    pub pending_name: Option<String>,
    /// Whether the expression being evaluated is awaited (see `eval`).
    pub awaited: bool,
}

pub fn extract(project: &Project<'_>, promises: &Promises) -> Result<Ir, miette::Report> {
    let mut ex = Extractor::new(project, promises);
    ex.resolve_cuts(&promises.cuts)?;
    let mut processes = Vec::new();
    let mut processed = HashSet::new();
    for file in 0..project.files.len() {
        for class in top_level_classes(project, file) {
            ex.extract_class(ClassRef { file, class }, &mut processes, &mut processed);
        }
    }
    processes.sort_by(|a, b| a.at.cmp(&b.at));
    let transition_tables = ex.transition_tables();
    ex.report_unrecognized_entry_points(&processed);
    ex.report_unreached_sites();
    // After the processes: which ids no create sets is known only then.
    let entities = ex.entities_ir();
    Ok(Ir {
        ir: ir::VERSION,
        entities,
        processes,
        transition_tables,
        promises: promises.promises.clone(),
        uncovered: ex.uncovered.into_iter().collect(),
    })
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

const HTTP_METHODS: [(&str, &str); 8] = [
    ("Get", "GET"),
    ("Post", "POST"),
    ("Put", "PUT"),
    ("Patch", "PATCH"),
    ("Delete", "DELETE"),
    ("Options", "OPTIONS"),
    ("Head", "HEAD"),
    ("All", "ALL"),
];

impl<'p, 'a> Extractor<'p, 'a> {
    fn new(p: &'p Project<'a>, promises: &Promises) -> Self {
        let mut ents = Vec::new();
        let mut model_entity = vec![None; p.schema.models.len()];
        for (index, model) in p.schema.models.iter().enumerate() {
            let status = model
                .field("status")
                .and_then(|f| Some((f, p.schema.enum_def(&f.ty)?)));
            let mut named = BTreeSet::new();
            for promise in promises.promises.iter().filter(|u| u.entity == model.name) {
                promise.holds.fields(&mut named);
            }
            if status.is_none() && named.is_empty() {
                continue;
            }
            model_entity[index] = Some(ents.len());
            let generated = model
                .unique_fields()
                .filter(|f| f.default.as_deref().is_some_and(generated_default))
                .map(|f| f.name.clone())
                .collect();
            ents.push(EntityInfo {
                name: model.name.clone(),
                model: index,
                status_field: status.map(|(f, _)| f.name.clone()),
                states: status
                    .map(|(_, e)| e.values.iter().map(|(n, _)| n.clone()).collect())
                    .unwrap_or_default(),
                nums: model
                    .fields
                    .iter()
                    .filter(|f| f.ty == "Int" && named.contains(&f.name))
                    .map(|f| f.name.clone())
                    .collect(),
                generated,
            });
        }
        let track_nums = ents.iter().any(|e| !e.nums.is_empty());
        let kafka = p.files.iter().any(|f| f.text.contains("Transport.KAFKA"));
        Extractor {
            p,
            ents,
            model_entity,
            uncovered: BTreeSet::new(),
            visited: HashSet::new(),
            module_values: HashMap::new(),
            module_pending: HashSet::new(),
            fn_taint: HashMap::new(),
            class_taint: HashMap::new(),
            marked: HashSet::new(),
            kafka,
            writes: writes::WriteSet::of(p),
            dirty: HashSet::new(),
            pure: 0,
            track_nums,
            cuts: HashSet::new(),
            binds: Vec::new(),
            frames: Vec::new(),
            block: Vec::new(),
            txs: Vec::new(),
            next_id: 0,
            pending_name: None,
            awaited: false,
        }
    }

    fn entities_ir(&mut self) -> Vec<ir::Entity> {
        let schema = &self.p.schema;
        let rel = &self.p.schema_rel;
        let loc = |pos: crate::schema::Pos| Loc {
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
                .map(|f| ir::NumField {
                    name: f.clone(),
                    at: loc(model.field(f).expect("a field of the model").at),
                })
                .collect();
            let generated = model
                .unique_fields()
                .filter(|f| ent.generated.contains(&f.name))
                .map(|f| f.name.clone())
                .collect();
            let Some(status_field) = &ent.status_field else {
                out.push(ir::Entity {
                    name: ent.name.clone(),
                    status: None,
                    states: Vec::new(),
                    default: None,
                    terminal: Vec::new(),
                    generated,
                    fields,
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
                fields,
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
        let decorators = &class.class.decorators;
        let controller = self
            .decorator(class.file, decorators, &["@nestjs/common"], "Controller")
            .map(route_prefix);
        let processor = self
            .decorator(
                class.file,
                decorators,
                &["@nestjs/bullmq", "@nestjs/bull"],
                "Processor",
            )
            .map(|args| first_string(args).unwrap_or_default());
        // Entry points can be inherited: walk the class and its parents, the
        // nearest declaration of each method name winning.
        let mut seen = HashSet::new();
        let mut home = Some(class);
        while let Some(declaring) = home {
            for element in &declaring.class.body.body {
                let ClassElement::MethodDefinition(method) = element else {
                    continue;
                };
                if method.r#static || method.kind != MethodDefinitionKind::Method {
                    continue;
                }
                let Some(name) = interp::key_name(&method.key) else {
                    continue;
                };
                if !seen.insert(name.clone()) {
                    continue;
                }
                let trigger =
                    self.trigger(declaring, method, controller.as_deref(), &name, &processor);
                if let Some(trigger) = trigger {
                    let process = self.run_process(class, declaring, method, &name, trigger);
                    processes.push(process);
                    processed.insert((declaring.key(), name.clone()));
                }
            }
            home = self.super_class(declaring);
        }
    }

    fn trigger(
        &self,
        class: ClassRef<'a>,
        method: &'a MethodDefinition<'a>,
        controller: Option<&str>,
        name: &str,
        processor: &Option<String>,
    ) -> Option<Trigger> {
        for dec in &method.decorators {
            let Some((specifier, imported, args)) = self.decorator_parts(class.file, dec) else {
                continue;
            };
            match (specifier.as_str(), imported.as_str()) {
                ("@nestjs/common", http) if controller.is_some() => {
                    if let Some((_, verb)) = HTTP_METHODS.iter().find(|(d, _)| *d == http) {
                        let path = first_string(args).unwrap_or_default();
                        let route = join_route(controller.unwrap_or_default(), &path);
                        return Some(Trigger::Http {
                            route: format!("{verb} {route}"),
                        });
                    }
                }
                ("@nestjs/microservices", "EventPattern" | "MessagePattern") => {
                    let pattern = first_string(args).unwrap_or_else(|| {
                        args.first()
                            .map(|a| self.p.span_text(class.file, a.span()).to_owned())
                            .unwrap_or_default()
                    });
                    return Some(if self.kafka {
                        Trigger::Kafka { topic: pattern }
                    } else {
                        Trigger::Event { pattern }
                    });
                }
                ("@nestjs/schedule", "Cron") => {
                    let schedule = match args.first() {
                        Some(Argument::StringLiteral(s)) => {
                            s.value.as_str().unwrap_or_default().to_owned()
                        }
                        Some(Argument::StaticMemberExpression(m)) => {
                            m.property.name.as_str().to_owned()
                        }
                        Some(other) => self.p.span_text(class.file, other.span()).to_owned(),
                        None => String::new(),
                    };
                    return Some(Trigger::Cron { schedule });
                }
                _ => {}
            }
        }
        match processor {
            Some(queue) if name == "process" => Some(Trigger::Bullmq {
                queue: queue.clone(),
            }),
            _ => None,
        }
    }

    /// The arguments of a decorator imported as `name` from one of `packages`.
    fn decorator(
        &self,
        file: FileId,
        decorators: &'a [Decorator<'a>],
        packages: &[&str],
        name: &str,
    ) -> Option<&'a [Argument<'a>]> {
        decorators.iter().find_map(|dec| {
            let (specifier, imported, args) = self.decorator_parts(file, dec)?;
            (packages.contains(&specifier.as_str()) && imported == name).then_some(args)
        })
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
        self.binds.clear();
        self.dirty.clear();
        self.block.clear();
        self.txs.clear();
        self.pending_name = None;
        let exit = self.fresh_id();
        let this = Value::Instance(Rc::new(Instance {
            class,
            fields: None,
        }));
        self.frames = vec![Frame {
            file: home.file,
            locals: HashMap::new(),
            this,
            via: Rc::new(Vec::new()),
            exit,
            returns: Vec::new(),
            func: std::ptr::from_ref(&*method.value) as usize,
            breakables: Vec::new(),
            home: Some(home),
        }];
        let mut params = Vec::new();
        for param in &method.value.params.items {
            for id in param.pattern.get_binding_identifiers() {
                let pname = id.name.as_str().to_owned();
                if let Some(symbol) = id.symbol_id.get() {
                    let v = if self.is_mutated(home.file, symbol) {
                        Value::Unknown
                    } else {
                        Value::Name(Name::param(&pname))
                    };
                    self.frames[0].locals.insert(symbol, v);
                }
                params.push(pname);
            }
        }
        if let Some(body) = &method.value.body {
            self.exec_block(&body.statements);
        }
        let ops = ops::eliminate_exits(std::mem::take(&mut self.block), exit);
        self.frames.clear();
        let body = finalize::finalize(ops, &self.binds, &params, &self.ents);
        ir::Process {
            id: format!("{}.{}", class.name(), name),
            trigger,
            at: self
                .p
                .loc(home.file, method_start(self.p, home.file, method)),
            body,
        }
    }

    fn fresh_id(&mut self) -> u32 {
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
        // Code the extractor cannot follow may create rows with any id.
        self.ents[entity].generated.clear();
        let site = self.site(span);
        self.emit(IOp::Havoc { entity, site });
        self.uncover(span, why);
    }

    /// Anything may happen to every tracked entity here.
    pub(crate) fn havoc_all(&mut self, span: Span, why: impl Into<String>) {
        let site = self.site(span);
        for entity in 0..self.ents.len() {
            self.ents[entity].generated.clear();
            self.emit(IOp::Havoc {
                entity,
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
        });
        self.binds.len() - 1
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
            let (specifier, name, member) = match &cut.target {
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
            let key = match (value, member) {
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
            };
            match key {
                Some(key) => {
                    self.cuts.insert(key);
                }
                None => {
                    return Err(miette::miette!(
                        "{}: `cut` names no function or method of the project's code (from `{specifier}`)",
                        cut.at
                    ));
                }
            }
        }
        Ok(())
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
        // The entity: from the annotation `Record<XStatus, XStatus[]>`, or
        // the one entity whose states cover the keys.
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
            });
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

fn route_prefix(args: &[Argument<'_>]) -> String {
    if let Some(path) = first_string(args) {
        return path;
    }
    if let Some(Argument::ObjectExpression(obj)) = args.first() {
        for prop in &obj.properties {
            if let oxc_ast::ast::ObjectPropertyKind::ObjectProperty(prop) = prop
                && prop.key.is_specific_static_name("path")
                && let Expression::StringLiteral(s) = &prop.value
            {
                return s.value.as_str().unwrap_or_default().to_owned();
            }
        }
    }
    String::new()
}

fn first_string(args: &[Argument<'_>]) -> Option<String> {
    match args.first()? {
        Argument::StringLiteral(s) => s.value.as_str().map(str::to_owned),
        Argument::ArrayExpression(a) => match a.elements.first()? {
            oxc_ast::ast::ArrayExpressionElement::StringLiteral(s) => {
                s.value.as_str().map(str::to_owned)
            }
            _ => None,
        },
        Argument::ObjectExpression(obj) => obj.properties.iter().find_map(|prop| {
            let oxc_ast::ast::ObjectPropertyKind::ObjectProperty(prop) = prop else {
                return None;
            };
            if !prop.key.is_specific_static_name("name") {
                return None;
            }
            match &prop.value {
                Expression::StringLiteral(s) => s.value.as_str().map(str::to_owned),
                _ => None,
            }
        }),
        _ => None,
    }
}

fn join_route(prefix: &str, path: &str) -> String {
    let parts: Vec<&str> = [prefix, path]
        .iter()
        .flat_map(|p| p.split('/'))
        .filter(|s| !s.is_empty())
        .collect();
    format!("/{}", parts.join("/"))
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

/// A `@default(...)` whose value Prisma or the database draws at random when
/// the row is created, so nobody can know it before. `autoincrement()` and
/// `sequence()` are not: the next number can be guessed.
fn generated_default(default: &str) -> bool {
    ["uuid", "cuid", "nanoid", "ulid"]
        .iter()
        .any(|f| default.starts_with(&format!("{f}(")))
}
