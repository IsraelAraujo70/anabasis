//! Can this reach the database? A conservative, syntactic answer for code
//! the interpreter does not run: closures handed to a library, statements it
//! does not model, recursive calls. Plus the last safety net: database calls
//! no entry point reaches.

use std::collections::{HashMap, HashSet};
use std::rc::Rc;

use oxc_ast::ast::{
    CallExpression, ClassElement, Expression, IdentifierReference, Statement,
    StaticMemberExpression, TSTypeName, TaggedTemplateExpression, ThisExpression,
};
use oxc_ast_visit::{Visit, walk};
use oxc_span::{GetSpan, Span};

use super::value::{ClassRef, CondLeaf, CondObj, Func, FuncKind, Instance, Obj, Unresolved, Value};
use super::{Extractor, Frame, PinnedRc, TaintEntry};
use crate::adapter::{CallShape, RawStatement};
use crate::ir::Uncovered;
use crate::project::Project;

impl<'p, 'a> Extractor<'p, 'a> {
    fn with_taint_memo<T>(&mut self, f: impl FnOnce(&mut Self) -> T) -> T {
        if self.taint_query_depth == 0 {
            self.taint_min_cycle = usize::MAX;
            self.taint_min_frame = usize::MAX;
        }
        self.taint_query_depth += 1;
        let out = f(self);
        self.taint_query_depth -= 1;
        if self.taint_query_depth == 0 {
            self.taint_done_false.clear();
            self.taint_pinned.clear();
            self.taint_min_cycle = usize::MAX;
            self.taint_min_frame = usize::MAX;
        }
        out
    }

    fn memo_taint_false(&mut self, tag: u8, ptr: usize, pinned: PinnedRc<'a>) {
        if self.taint_done_false.insert((tag, ptr)) {
            self.taint_pinned.push(pinned);
        }
    }

    pub(crate) fn value_reaches_db(&mut self, v: &Value<'a>) -> bool {
        self.with_taint_memo(|ex| ex.value_reaches_db_inner(v))
    }

    /// Whether `Value::Class` counts as DB-reaching in the current context:
    /// true during a detached write-summary run (#131), false outside detached
    /// summaries (keeping NestJS framework-mode class references out of DB
    /// taint) and during the non-class shared-write probe pass (#205).
    pub(crate) fn include_classes_in_ctx(&self) -> bool {
        !self.summarizing.is_empty() && !self.summary_shared_probe
    }

    pub(crate) fn value_reaches_db_in_ctx(&mut self, v: &Value<'a>) -> bool {
        if self.include_classes_in_ctx() {
            self.value_reaches_db_or_class(v)
        } else {
            self.value_reaches_db(v)
        }
    }

    pub(crate) fn expr_reaches_db_in_ctx(&mut self, e: &'a Expression<'a>, mark: bool) -> bool {
        if self.include_classes_in_ctx() {
            self.expr_reaches_db_or_class(e, mark)
        } else {
            self.expr_reaches_db(e, mark)
        }
    }

    pub(crate) fn stmt_reaches_db_in_ctx(&mut self, stmt: &'a Statement<'a>, mark: bool) -> bool {
        if self.include_classes_in_ctx() {
            self.stmt_reaches_db_or_class(stmt, mark)
        } else {
            self.stmt_reaches_db(stmt, mark)
        }
    }

    /// Like [`Self::value_reaches_db`], but also treats any `Value::Class(c)`
    /// (directly, inside a container, or referenced by a closure) whose
    /// static/instance methods or field initializers reach the database as
    /// DB-reaching, even in NestJS mode where module metadata normally keeps
    /// `Value::Class` out of `value_reaches_db` (#131).
    pub(crate) fn value_reaches_db_or_class(&mut self, v: &Value<'a>) -> bool {
        if self.value_reaches_db(v) {
            return true;
        }
        self.with_taint_memo(|ex| {
            let mut seen = HashSet::new();
            ex.value_has_db_class_inner(v, &mut seen, 0)
        })
    }

    fn value_has_db_class_inner(
        &mut self,
        v: &Value<'a>,
        seen: &mut HashSet<(u8, usize)>,
        depth: u32,
    ) -> bool {
        if depth > 32 {
            return true;
        }
        match v {
            Value::Class(c) => {
                let c = *c;
                if !seen.insert((0, c.key())) {
                    return false;
                }
                self.class_field_db_written(c, None, true)
                    || self.class_reaches_db_or_class(c, c, false)
            }
            Value::Instance(inst) => {
                let ptr = Rc::as_ptr(inst) as usize;
                if !seen.insert((1, ptr)) {
                    return false;
                }
                let inst = inst.clone();
                if let Some(fields) = &inst.fields
                    && fields
                        .values()
                        .any(|fv| self.value_has_db_class_inner(fv, seen, depth + 1))
                {
                    return true;
                }
                self.class_field_db_written(inst.class, None, false)
                    || self.class_reaches_db_or_class(inst.class, inst.class, inst.container)
            }
            Value::Unresolved(dep) => {
                let ptr = Rc::as_ptr(dep) as usize;
                if !seen.insert((9, ptr)) {
                    return false;
                }
                let dep = dep.clone();
                let implementations = self.implementations(&dep);
                if implementations.is_empty() {
                    return true;
                }
                implementations
                    .into_iter()
                    .any(|c| self.class_reaches_db_or_class(c, c, true))
            }
            Value::Func(f) => {
                let ptr = Rc::as_ptr(f) as usize;
                if !seen.insert((2, ptr)) {
                    return false;
                }
                let f = f.clone();
                if f.bound
                    .iter()
                    .any(|b| self.value_has_db_class_inner(b, seen, depth + 1))
                {
                    return true;
                }
                self.scan_func_include_classes(&f, false)
            }
            Value::Object(o) => {
                let ptr = Rc::as_ptr(o) as usize;
                if !seen.insert((3, ptr)) {
                    return false;
                }
                let o = o.clone();
                o.props
                    .iter()
                    .any(|(_, pv)| self.value_has_db_class_inner(pv, seen, depth + 1))
            }
            Value::CondObj(c) => self.cond_obj_has_db_class(c, seen, depth + 1),
            Value::Array(items) => {
                let ptr = Rc::as_ptr(items) as usize;
                if !seen.insert((5, ptr)) {
                    return false;
                }
                let items = items.clone();
                items
                    .iter()
                    .any(|iv| self.value_has_db_class_inner(iv, seen, depth + 1))
            }
            Value::Guarded {
                value, fallback, ..
            } => {
                let value = value.clone();
                let fallback = fallback.clone();
                self.value_has_db_class_inner(&value, seen, depth + 1)
                    || self.value_has_db_class_inner(&fallback, seen, depth + 1)
            }
            Value::OneOf(alts) => {
                let ptr = Rc::as_ptr(alts) as usize;
                if !seen.insert((6, ptr)) {
                    return false;
                }
                let alts = alts.clone();
                alts.iter()
                    .any(|av| self.value_has_db_class_inner(av, seen, depth + 1))
            }
            Value::Reaching(alts) => {
                let ptr = Rc::as_ptr(alts) as usize;
                if !seen.insert((7, ptr)) {
                    return false;
                }
                let alts = alts.clone();
                alts.iter()
                    .any(|av| self.value_has_db_class_inner(av, seen, depth + 1))
            }
            Value::Mutable(id) => {
                if self.process_db.containers.contains(id)
                    || self.process_db.class_containers.contains(id)
                {
                    return true;
                }
                let Some(vals) = self.process_db.container_sites.get(id).cloned() else {
                    return false;
                };
                if !seen.insert((8, *id as usize)) {
                    return false;
                }
                vals.iter()
                    .any(|val| self.value_has_db_class_inner(val, seen, depth + 1))
            }
            _ => false,
        }
    }

    fn cond_obj_has_db_class(
        &mut self,
        c: &Rc<CondObj<'a>>,
        seen: &mut HashSet<(u8, usize)>,
        depth: u32,
    ) -> bool {
        if depth > 32 {
            return true;
        }
        if !seen.insert((4, Rc::as_ptr(c) as usize)) {
            return false;
        }
        let c = c.clone();
        match c.as_ref() {
            CondObj::Leaf(CondLeaf::Obj(o)) => {
                if !seen.insert((3, Rc::as_ptr(o) as usize)) {
                    return false;
                }
                o.props
                    .iter()
                    .any(|(_, pv)| self.value_has_db_class_inner(pv, seen, depth + 1))
            }
            CondObj::Leaf(_) => false,
            CondObj::Branch {
                then, otherwise, ..
            } => {
                self.cond_obj_has_db_class(then, seen, depth + 1)
                    || self.cond_obj_has_db_class(otherwise, seen, depth + 1)
            }
        }
    }

    fn scan_func_include_classes(&mut self, f: &Rc<Func<'a>>, mark: bool) -> bool {
        if self.taint_depth > 32 {
            return true;
        }
        let ptr = Rc::as_ptr(f) as usize;
        if let Some(&d) = self.active_taint_funcs.get(&ptr) {
            self.taint_min_cycle = self.taint_min_cycle.min(d);
            return false;
        }
        let d = self.taint_active_depth;
        self.taint_active_depth += 1;
        self.active_taint_funcs.insert(ptr, d);
        let outer_min = std::mem::replace(&mut self.taint_min_cycle, usize::MAX);
        self.taint_depth += 1;
        let found = self.with_taint_memo(|ex| {
            ex.frames.push(Frame {
                file: f.file,
                locals: HashMap::new(),
                env: f.env.clone(),
                this: f.this.clone(),
                via: Rc::new(Vec::new()),
                exit: 0,
                returns: Vec::new(),
                func: f.key(),
                breakables: Vec::new(),
                home: f.home,
            });
            let mut scan = Scan {
                ex,
                found: false,
                mark,
                skip_functions: false,
                include_classes: true,
            };
            match f.kind {
                FuncKind::Function(func) => {
                    scan_param_defaults(&mut scan, &func.params);
                    if let Some(body) = &func.body {
                        scan.visit_function_body(body);
                    }
                }
                FuncKind::Arrow(arrow) => {
                    scan_param_defaults(&mut scan, &arrow.params);
                    match &arrow.body {
                        oxc_ast::ast::ArrowFunctionBody::FunctionBody(body) => {
                            scan.visit_function_body(body)
                        }
                        other => {
                            if let Some(e) = other.as_expression() {
                                scan.visit_expression(e);
                            }
                        }
                    }
                }
            }
            let found = scan.found;
            ex.frames.pop();
            found
        });
        let lowest = self.taint_min_cycle;
        self.taint_depth -= 1;
        self.taint_active_depth -= 1;
        self.active_taint_funcs.remove(&ptr);
        self.taint_min_cycle = if lowest >= d {
            outer_min
        } else {
            outer_min.min(lowest)
        };
        found
    }

    fn value_reaches_db_obj(&mut self, o: &Rc<Obj<'a>>) -> bool {
        let ptr = Rc::as_ptr(o) as usize;
        if self.taint_done_false.contains(&(3, ptr)) {
            return false;
        }
        let o = o.clone();
        let base_depth = self.taint_active_depth;
        let base_frame = self.frames.len();
        let outer_min = std::mem::replace(&mut self.taint_min_cycle, usize::MAX);
        let outer_frame = std::mem::replace(&mut self.taint_min_frame, usize::MAX);
        let found = o.props.iter().any(|(_, v)| self.value_reaches_db_inner(v));
        let lowest = self.taint_min_cycle;
        let min_frame = self.taint_min_frame;
        if !found && lowest >= base_depth && min_frame > base_frame {
            self.memo_taint_false(3, ptr, PinnedRc::Obj(o));
        }
        self.taint_min_cycle = if lowest >= base_depth {
            outer_min
        } else {
            outer_min.min(lowest)
        };
        self.taint_min_frame = if min_frame > base_frame {
            outer_frame
        } else {
            outer_frame.min(min_frame)
        };
        found
    }

    fn value_reaches_db_cond_obj(&mut self, c: &Rc<CondObj<'a>>) -> bool {
        let ptr = Rc::as_ptr(c) as usize;
        if self.taint_done_false.contains(&(4, ptr)) {
            return false;
        }
        let c = c.clone();
        let base_depth = self.taint_active_depth;
        let base_frame = self.frames.len();
        let outer_min = std::mem::replace(&mut self.taint_min_cycle, usize::MAX);
        let outer_frame = std::mem::replace(&mut self.taint_min_frame, usize::MAX);
        let found = match c.as_ref() {
            CondObj::Leaf(CondLeaf::Obj(o)) => self.value_reaches_db_obj(o),
            CondObj::Leaf(_) => false,
            CondObj::Branch {
                then, otherwise, ..
            } => self.value_reaches_db_cond_obj(then) || self.value_reaches_db_cond_obj(otherwise),
        };
        let lowest = self.taint_min_cycle;
        let min_frame = self.taint_min_frame;
        if !found && lowest >= base_depth && min_frame > base_frame {
            self.memo_taint_false(4, ptr, PinnedRc::CondObj(c));
        }
        self.taint_min_cycle = if lowest >= base_depth {
            outer_min
        } else {
            outer_min.min(lowest)
        };
        self.taint_min_frame = if min_frame > base_frame {
            outer_frame
        } else {
            outer_frame.min(min_frame)
        };
        found
    }

    fn value_reaches_db_inner(&mut self, v: &Value<'a>) -> bool {
        match v {
            Value::Db(_) | Value::Delegate(..) | Value::DbDynamic(..) | Value::Reaching(_) => true,
            Value::OneOf(alts) => {
                let ptr = Rc::as_ptr(alts) as usize;
                if self.taint_done_false.contains(&(0, ptr)) {
                    return false;
                }
                let alts = alts.clone();
                let base_depth = self.taint_active_depth;
                let base_frame = self.frames.len();
                let outer_min = std::mem::replace(&mut self.taint_min_cycle, usize::MAX);
                let outer_frame = std::mem::replace(&mut self.taint_min_frame, usize::MAX);
                let found = alts.iter().any(|v| self.value_reaches_db_inner(v));
                let lowest = self.taint_min_cycle;
                let min_frame = self.taint_min_frame;
                if !found && lowest >= base_depth && min_frame > base_frame {
                    self.memo_taint_false(0, ptr, PinnedRc::Values(alts));
                }
                self.taint_min_cycle = if lowest >= base_depth {
                    outer_min
                } else {
                    outer_min.min(lowest)
                };
                self.taint_min_frame = if min_frame > base_frame {
                    outer_frame
                } else {
                    outer_frame.min(min_frame)
                };
                found
            }
            Value::Instance(inst) => {
                let ptr = Rc::as_ptr(inst) as usize;
                if self.taint_done_false.contains(&(1, ptr)) {
                    return false;
                }
                let inst = inst.clone();
                let class = inst.class;
                let container = inst.container;
                let base_depth = self.taint_active_depth;
                let base_frame = self.frames.len();
                let outer_min = std::mem::replace(&mut self.taint_min_cycle, usize::MAX);
                let outer_frame = std::mem::replace(&mut self.taint_min_frame, usize::MAX);
                let fields_reach = match &inst.fields {
                    Some(fields) => fields.values().any(|f| self.value_reaches_db_inner(f)),
                    None => false,
                };
                let found = fields_reach
                    || self.class_field_db_written(class, None, false)
                    || self.class_reaches_db(class, class, container);
                let lowest = self.taint_min_cycle;
                let min_frame = self.taint_min_frame;
                if !found && lowest >= base_depth && min_frame > base_frame {
                    self.memo_taint_false(1, ptr, PinnedRc::Instance(inst));
                }
                self.taint_min_cycle = if lowest >= base_depth {
                    outer_min
                } else {
                    outer_min.min(lowest)
                };
                self.taint_min_frame = if min_frame > base_frame {
                    outer_frame
                } else {
                    outer_frame.min(min_frame)
                };
                found
            }
            Value::Func(f) => {
                let ptr = Rc::as_ptr(f) as usize;
                if self.taint_done_false.contains(&(2, ptr)) {
                    return false;
                }
                let f = f.clone();
                let base_depth = self.taint_active_depth;
                let base_frame = self.frames.len();
                let outer_min = std::mem::replace(&mut self.taint_min_cycle, usize::MAX);
                let outer_frame = std::mem::replace(&mut self.taint_min_frame, usize::MAX);
                let found = f.bound.iter().any(|b| self.value_reaches_db_inner(b))
                    || self.func_reaches_db_inner(&f);
                let lowest = self.taint_min_cycle;
                let min_frame = self.taint_min_frame;
                if !found && lowest >= base_depth && min_frame > base_frame {
                    self.memo_taint_false(2, ptr, PinnedRc::Func(f));
                }
                self.taint_min_cycle = if lowest >= base_depth {
                    outer_min
                } else {
                    outer_min.min(lowest)
                };
                self.taint_min_frame = if min_frame > base_frame {
                    outer_frame
                } else {
                    outer_frame.min(min_frame)
                };
                found
            }
            // Generic mode: its static members, and the instances code may
            // build of it. (The framework adapter's metadata names classes
            // as values too: there they are the container's to build.)
            // Inline `ClassExpression`s and classes whose static members or
            // static blocks reach the DB still count in framework mode (#205):
            // NestJS DI metadata only names `ClassDeclaration`s whose DB
            // access lives behind DI-constructed instances.
            Value::Class(c) => {
                let c = *c;
                self.class_field_db_written(c, None, true)
                    || ((self.framework.exported_trigger().is_some()
                        || c.class.r#type == oxc_ast::ast::ClassType::ClassExpression)
                        && self.class_reaches_db(c, c, false))
                    || self.class_static_reaches_db_inner(c)
            }
            // Code that gets the queue may queue anything on it, which runs
            // after the commit: the queue is lost (`ambient_wrapper_call`).
            Value::AfterCommit(tx) => {
                self.lost_queues.insert(*tx);
                false
            }
            // The context hands out the transaction client and the queue.
            Value::AmbientCtx(tx) => {
                self.lost_queues.insert(*tx);
                true
            }
            Value::Unresolved(dep) => {
                let dep = dep.clone();
                self.unresolved_reaches_db(&dep)
            }
            Value::Object(o) => self.value_reaches_db_obj(o),
            Value::CondObj(c) => self.value_reaches_db_cond_obj(c),
            Value::Guarded {
                value, fallback, ..
            } => {
                let value = value.clone();
                let fallback = fallback.clone();
                self.value_reaches_db_inner(&value) || self.value_reaches_db_inner(&fallback)
            }
            Value::Array(items) => {
                let ptr = Rc::as_ptr(items) as usize;
                if self.taint_done_false.contains(&(5, ptr)) {
                    return false;
                }
                let items = items.clone();
                let base_depth = self.taint_active_depth;
                let base_frame = self.frames.len();
                let outer_min = std::mem::replace(&mut self.taint_min_cycle, usize::MAX);
                let outer_frame = std::mem::replace(&mut self.taint_min_frame, usize::MAX);
                let found = items.iter().any(|v| self.value_reaches_db_inner(v));
                let lowest = self.taint_min_cycle;
                let min_frame = self.taint_min_frame;
                if !found && lowest >= base_depth && min_frame > base_frame {
                    self.memo_taint_false(5, ptr, PinnedRc::Values(items));
                }
                self.taint_min_cycle = if lowest >= base_depth {
                    outer_min
                } else {
                    outer_min.min(lowest)
                };
                self.taint_min_frame = if min_frame > base_frame {
                    outer_frame
                } else {
                    outer_frame.min(min_frame)
                };
                found
            }
            Value::Mutable(id) => self.process_db.containers.contains(id),
            _ => false,
        }
    }

    /// An interface or abstract class reaches the database when one of its
    /// implementations does, or when the extractor sees no implementation.
    fn unresolved_reaches_db(&mut self, dep: &Unresolved) -> bool {
        let implementations = self.implementations(dep);
        if implementations.is_empty() {
            return true;
        }
        implementations
            .into_iter()
            .any(|c| self.class_reaches_db(c, c, true))
    }

    /// The database calls of every implementation sit behind the `havoc` of
    /// a call through the interface.
    pub(crate) fn mark_implementations(&mut self, dep: &Unresolved) {
        for class in self.implementations(dep) {
            let instance = Value::Instance(Rc::new(Instance {
                class,
                fields: None,
                container: false,
            }));
            for element in &class.class.body.body {
                if let ClassElement::MethodDefinition(m) = element {
                    let f = Rc::new(Func {
                        home: Some(class),
                        bound: Vec::new(),
                        file: class.file,
                        kind: FuncKind::Function(&m.value),
                        this: instance.clone(),
                        lexical_via: None,
                        name: None,
                        env: None,
                        this_bound: false,
                    });
                    self.mark_func(&f);
                }
            }
        }
    }

    pub(crate) fn implementations(&mut self, dep: &Unresolved) -> Vec<ClassRef<'a>> {
        let mut implementations = Vec::new();
        for i in 0..self.classes.all.len() {
            let cref = self.classes.all[i];
            let file = cref.file;
            let class = cref.class;
            let implements = class.implements.iter().any(|i| match &i.expression {
                TSTypeName::IdentifierReference(id) => {
                    self.declaration(file, id) == Some((dep.file, dep.symbol))
                }
                _ => false,
            });
            let extends = match class.heritage.as_ref().map(|h| &h.expression) {
                Some(Expression::Identifier(id)) => {
                    self.declaration(file, id) == Some((dep.file, dep.symbol))
                }
                _ => false,
            };
            if implements || extends {
                implementations.push(cref);
            }
        }
        implementations
    }

    pub(crate) fn expr_reaches_db(&mut self, e: &'a Expression<'a>, mark: bool) -> bool {
        self.with_taint_memo(|ex| {
            let mut scan = Scan {
                ex,
                found: false,
                mark,
                skip_functions: false,
                include_classes: false,
            };
            scan.visit_expression(e);
            scan.found
        })
    }

    pub(crate) fn expr_reaches_db_or_class(&mut self, e: &'a Expression<'a>, mark: bool) -> bool {
        self.with_taint_memo(|ex| {
            let mut scan = Scan {
                ex,
                found: false,
                mark,
                skip_functions: false,
                include_classes: true,
            };
            scan.visit_expression(e);
            scan.found
        })
    }

    pub(crate) fn stmt_reaches_db(&mut self, stmt: &'a Statement<'a>, mark: bool) -> bool {
        self.with_taint_memo(|ex| {
            let mut scan = Scan {
                ex,
                found: false,
                mark,
                skip_functions: false,
                include_classes: false,
            };
            scan.visit_statement(stmt);
            scan.found
        })
    }

    pub(crate) fn stmt_reaches_db_or_class(&mut self, stmt: &'a Statement<'a>, mark: bool) -> bool {
        self.with_taint_memo(|ex| {
            let mut scan = Scan {
                ex,
                found: false,
                mark,
                skip_functions: false,
                include_classes: true,
            };
            scan.visit_statement(stmt);
            scan.found
        })
    }

    /// Counts the database calls inside `e` as reached: they sit behind a
    /// `havoc` now.
    pub(crate) fn mark_sites(&mut self, e: &'a Expression<'a>) {
        self.with_taint_memo(|ex| {
            let mut scan = Scan {
                ex,
                found: false,
                mark: true,
                skip_functions: false,
                include_classes: false,
            };
            scan.visit_expression(e);
        });
    }

    pub(crate) fn func_reaches_db(&mut self, f: &Rc<Func<'a>>) -> bool {
        self.with_taint_memo(|ex| ex.func_reaches_db_inner(f))
    }

    fn func_reaches_db_inner(&mut self, f: &Rc<Func<'a>>) -> bool {
        // A function a promise counts the calls of changes model state (a
        // count) as much as a query does: where the extractor loses it (a
        // callback it cannot follow, a recursion), the count is havoc.
        if self.counted_calls(f.key()).is_some() {
            return true;
        }
        // What `this.x` is depends on the instance's class (its module gives
        // its dependencies): the class is part of the key, and a function
        // whose `this` carries custom fields, a DB/Object/Reaching/OneOf
        // receiver, or a captured lexical env is never cached.
        let (this, this_cacheable) = match &f.this {
            Value::Instance(i) if i.fields.is_none() => {
                (i.class.key() * 2 + usize::from(i.container), true)
            }
            // A static method: `this` is the class.
            Value::Class(c) => (usize::MAX - c.key(), true),
            Value::Unknown | Value::SummaryArg | Value::Undefined | Value::Null => (0, true),
            _ => (0, false),
        };
        let cacheable = f.lexical_via.is_none()
            && f.env.is_none()
            && this_cacheable
            && f.home
                .is_none_or(|c| c.class.r#type != oxc_ast::ast::ClassType::ClassExpression);
        if cacheable {
            let process_db_clean =
                !self.process_db.written_any_prop && self.process_db.written_props.is_empty();
            let key = (f.key(), this);
            let mut prev_clean_false = false;
            match self.fn_taint.get(&key) {
                Some(TaintEntry::Done(true)) => return true,
                Some(TaintEntry::Done(false)) if process_db_clean => return false,
                Some(TaintEntry::Done(false)) => {
                    prev_clean_false = true;
                }
                Some(TaintEntry::Active(d)) => {
                    self.taint_min_cycle = self.taint_min_cycle.min(*d);
                    return false;
                }
                None => {}
            }
            let d = self.taint_active_depth;
            self.taint_active_depth += 1;
            self.fn_taint.insert(key, TaintEntry::Active(d));
            let outer_min = std::mem::replace(&mut self.taint_min_cycle, usize::MAX);
            let found = self.scan_func(f, false);
            let lowest = self.taint_min_cycle;
            self.taint_active_depth -= 1;
            if lowest >= d && (process_db_clean || !found) {
                self.fn_taint.insert(key, TaintEntry::Done(found));
            } else if prev_clean_false {
                self.fn_taint.insert(key, TaintEntry::Done(false));
            } else {
                self.fn_taint.remove(&key);
            }
            self.taint_min_cycle = if lowest >= d {
                outer_min
            } else {
                outer_min.min(lowest)
            };
            return found;
        }
        // Non-cacheable closures/instances: track active `Rc<Func>` pointers
        // independently of `fn_taint` so distinct `env`s or `fields` of the
        // same AST node never collide, memoize non-cyclic `false` results for
        // the current taint query, and return `true` past depth 32.
        if self.taint_depth > 32 {
            return true;
        }
        let ptr = Rc::as_ptr(f) as usize;
        if self.taint_done_false.contains(&(6, ptr)) {
            return false;
        }
        if let Some(&d) = self.active_taint_funcs.get(&ptr) {
            self.taint_min_cycle = self.taint_min_cycle.min(d);
            return false;
        }
        let d = self.taint_active_depth;
        let base_frame = self.frames.len();
        self.taint_active_depth += 1;
        self.active_taint_funcs.insert(ptr, d);
        self.taint_depth += 1;
        let outer_min = std::mem::replace(&mut self.taint_min_cycle, usize::MAX);
        let outer_frame = std::mem::replace(&mut self.taint_min_frame, usize::MAX);
        let found = self.scan_func(f, false);
        let lowest = self.taint_min_cycle;
        let min_frame = self.taint_min_frame;
        self.taint_depth -= 1;
        self.active_taint_funcs.remove(&ptr);
        self.taint_active_depth -= 1;
        if !found && lowest >= d && min_frame > base_frame {
            self.memo_taint_false(6, ptr, PinnedRc::Func(f.clone()));
        }
        self.taint_min_cycle = if lowest >= d {
            outer_min
        } else {
            outer_min.min(lowest)
        };
        self.taint_min_frame = if min_frame > base_frame {
            outer_frame
        } else {
            outer_frame.min(min_frame)
        };
        found
    }

    fn scan_func(&mut self, f: &Rc<Func<'a>>, mark: bool) -> bool {
        self.scan_func_with(f, mark, HashMap::new())
    }

    /// [`Self::scan_func`] with some locals already bound (the parameters
    /// of an entry point, by their declared types).
    pub(crate) fn scan_func_with(
        &mut self,
        f: &Rc<Func<'a>>,
        mark: bool,
        locals: HashMap<oxc_semantic::SymbolId, Value<'a>>,
    ) -> bool {
        self.with_taint_memo(|ex| {
            ex.frames.push(Frame {
                file: f.file,
                locals,
                env: f.env.clone(),
                this: f.this.clone(),
                via: Rc::new(Vec::new()),
                exit: 0,
                returns: Vec::new(),
                func: f.key(),
                breakables: Vec::new(),
                home: f.home,
            });
            let mut scan = Scan {
                ex,
                found: false,
                mark,
                skip_functions: false,
                include_classes: false,
            };
            match f.kind {
                FuncKind::Function(func) => {
                    scan_param_defaults(&mut scan, &func.params);
                    if let Some(body) = &func.body {
                        scan.visit_function_body(body);
                    }
                }
                FuncKind::Arrow(arrow) => {
                    scan_param_defaults(&mut scan, &arrow.params);
                    match &arrow.body {
                        oxc_ast::ast::ArrowFunctionBody::FunctionBody(body) => {
                            scan.visit_function_body(body)
                        }
                        other => {
                            if let Some(e) = other.as_expression() {
                                scan.visit_expression(e);
                            }
                        }
                    }
                }
            }
            let found = scan.found;
            ex.frames.pop();
            found
        })
    }

    /// Counts the database calls of every function inside `v` as reached.
    pub(crate) fn mark_value_sites(&mut self, v: &Value<'a>) {
        let mut visited = HashSet::new();
        self.mark_value_sites_inner(v, &mut visited);
    }

    fn mark_cond_obj_sites(&mut self, c: &Rc<CondObj<'a>>, visited: &mut HashSet<(u8, usize)>) {
        if !visited.insert((1, Rc::as_ptr(c) as usize)) {
            return;
        }
        match c.as_ref() {
            CondObj::Leaf(CondLeaf::Obj(o)) => {
                if visited.insert((0, Rc::as_ptr(o) as usize)) {
                    let o = o.clone();
                    for (_, v) in &o.props {
                        self.mark_value_sites_inner(v, visited);
                    }
                }
            }
            CondObj::Leaf(_) => {}
            CondObj::Branch {
                then, otherwise, ..
            } => {
                self.mark_cond_obj_sites(then, visited);
                self.mark_cond_obj_sites(otherwise, visited);
            }
        }
    }

    fn mark_value_sites_inner(&mut self, v: &Value<'a>, visited: &mut HashSet<(u8, usize)>) {
        match v {
            Value::Func(f) => {
                let ptr = Rc::as_ptr(f) as usize;
                if !visited.insert((6, ptr)) {
                    return;
                }
                let f = f.clone();
                self.mark_func(&f);
                if self.process_db.marked_func_ptrs.insert(ptr) {
                    self.process_db.marked_funcs_pinned.push(f.clone());
                    for b in &f.bound {
                        self.mark_value_sites_inner(b, visited);
                    }
                    if let Some(env) = &f.env {
                        for v in env.values() {
                            self.mark_value_sites_inner(v, visited);
                        }
                    }
                }
            }
            Value::Object(o) => {
                if !visited.insert((0, Rc::as_ptr(o) as usize)) {
                    return;
                }
                let o = o.clone();
                o.props
                    .iter()
                    .for_each(|(_, v)| self.mark_value_sites_inner(v, visited));
            }
            Value::CondObj(c) => {
                let c = c.clone();
                self.mark_cond_obj_sites(&c, visited);
            }
            Value::Array(items) => {
                if !visited.insert((2, Rc::as_ptr(items) as usize)) {
                    return;
                }
                let items = items.clone();
                items
                    .iter()
                    .for_each(|v| self.mark_value_sites_inner(v, visited));
            }
            Value::Guarded {
                value, fallback, ..
            } => {
                let value = value.clone();
                let fallback = fallback.clone();
                self.mark_value_sites_inner(&value, visited);
                self.mark_value_sites_inner(&fallback, visited);
            }
            Value::Reaching(items) => {
                if !visited.insert((3, Rc::as_ptr(items) as usize)) {
                    return;
                }
                let items = items.clone();
                items
                    .iter()
                    .for_each(|v| self.mark_value_sites_inner(v, visited));
            }
            Value::OneOf(items) => {
                if !visited.insert((4, Rc::as_ptr(items) as usize)) {
                    return;
                }
                let items = items.clone();
                items
                    .iter()
                    .for_each(|v| self.mark_value_sites_inner(v, visited));
            }
            Value::Unresolved(dep) => {
                if !visited.insert((5, Rc::as_ptr(dep) as usize)) {
                    return;
                }
                let dep = dep.clone();
                self.mark_implementations(&dep);
            }
            Value::Mutable(id) => {
                if self.process_db.marked_containers.insert(*id)
                    && let Some(vals) = self.process_db.container_sites.get(id).cloned()
                {
                    for val in vals {
                        self.mark_value_sites_inner(&val, visited);
                    }
                }
            }
            _ => {}
        }
    }

    fn mark_func(&mut self, f: &Rc<Func<'a>>) {
        let key = f.key();
        if self.marked.insert(key) {
            self.scan_func(f, true);
        }
    }

    /// Whether the parent class `parent`, reached through `super` from code
    /// whose `this` is `this`, reaches the database: its dependencies are
    /// those the container gives the class of `this`.
    pub(crate) fn parent_reaches_db(&mut self, parent: ClassRef<'a>, this: &Value<'a>) -> bool {
        self.parent_reaches_db_mode(parent, this, false)
    }

    pub(crate) fn parent_reaches_db_mode(
        &mut self,
        parent: ClassRef<'a>,
        this: &Value<'a>,
        include_classes: bool,
    ) -> bool {
        match this {
            Value::Instance(i) => {
                self.class_reaches_db_mode(parent, i.class, i.container, include_classes)
            }
            Value::OneOf(alts) => {
                let alts = alts.clone();
                alts.iter()
                    .any(|a| self.parent_reaches_db_mode(parent, a, include_classes))
            }
            _ => self.class_reaches_db_mode(parent, parent, false, include_classes),
        }
    }

    /// Whether `class`, as the declaring class of an instance of `into`
    /// (itself or a subclass), reaches the database: its dependencies are
    /// those the container gives `into`.
    pub(crate) fn class_reaches_db(
        &mut self,
        class: ClassRef<'a>,
        into: ClassRef<'a>,
        container: bool,
    ) -> bool {
        self.with_taint_memo(|ex| ex.class_reaches_db_mode(class, into, container, false))
    }

    /// Like [`Self::class_reaches_db`], but also follows references to other
    /// DB-reaching classes inside methods, fields, and static blocks (used by
    /// `value_reaches_db_or_class` so facade classes delegating to another
    /// DB-reaching class in NestJS mode cannot hide DB reachability, #131).
    pub(crate) fn class_reaches_db_or_class(
        &mut self,
        class: ClassRef<'a>,
        into: ClassRef<'a>,
        container: bool,
    ) -> bool {
        self.with_taint_memo(|ex| ex.class_reaches_db_mode(class, into, container, true))
    }

    fn class_reaches_db_mode(
        &mut self,
        class: ClassRef<'a>,
        into: ClassRef<'a>,
        container: bool,
        include_classes: bool,
    ) -> bool {
        let process_db_clean =
            !self.process_db.written_any_prop && self.process_db.written_props.is_empty();
        let key = (class.key(), into.key() * 2 + usize::from(container));
        let cached = if include_classes {
            self.class_taint_with_classes.get(&key).copied()
        } else {
            self.class_taint.get(&key).copied()
        };
        let mut prev_clean_false = false;
        match cached {
            Some(TaintEntry::Done(true)) => return true,
            Some(TaintEntry::Done(false)) if process_db_clean => return false,
            Some(TaintEntry::Done(false)) => {
                prev_clean_false = true;
            }
            Some(TaintEntry::Active(d)) => {
                self.taint_min_cycle = self.taint_min_cycle.min(d);
                return false;
            }
            None => {}
        }
        let d = self.taint_active_depth;
        self.taint_active_depth += 1;
        if include_classes {
            self.class_taint_with_classes
                .insert(key, TaintEntry::Active(d));
        } else {
            self.class_taint.insert(key, TaintEntry::Active(d));
        }
        let outer_min = std::mem::replace(&mut self.taint_min_cycle, usize::MAX);
        let counted = class.class.body.body.iter().any(|e| match e {
            oxc_ast::ast::ClassElement::MethodDefinition(m) => self
                .counted_calls(std::ptr::from_ref(&*m.value) as usize)
                .is_some(),
            _ => false,
        });
        let found = counted || self.scan_class_mode(class, into, container, include_classes);
        let lowest = self.taint_min_cycle;
        self.taint_active_depth -= 1;
        let cacheable = class.class.r#type != oxc_ast::ast::ClassType::ClassExpression
            && (process_db_clean || !found);
        if include_classes {
            if lowest >= d && cacheable {
                self.class_taint_with_classes
                    .insert(key, TaintEntry::Done(found));
            } else if prev_clean_false {
                self.class_taint_with_classes
                    .insert(key, TaintEntry::Done(false));
            } else {
                self.class_taint_with_classes.remove(&key);
            }
        } else if lowest >= d && cacheable {
            self.class_taint.insert(key, TaintEntry::Done(found));
        } else if prev_clean_false {
            self.class_taint.insert(key, TaintEntry::Done(false));
        } else {
            self.class_taint.remove(&key);
        }
        self.taint_min_cycle = if lowest >= d {
            outer_min
        } else {
            outer_min.min(lowest)
        };
        found
    }

    /// Whether any static method, static field/accessor initializer, static
    /// block, or inherited static member of `class` reaches the database
    /// without relying on NestJS DI instance construction (#205).
    fn class_static_reaches_db_inner(&mut self, class: ClassRef<'a>) -> bool {
        let process_db_clean =
            !self.process_db.written_any_prop && self.process_db.written_props.is_empty();
        let key = class.key();
        let mut prev_clean_false = false;
        match self.class_static_taint.get(&key).copied() {
            Some(TaintEntry::Done(true)) => return true,
            Some(TaintEntry::Done(false)) if process_db_clean => return false,
            Some(TaintEntry::Done(false)) => {
                prev_clean_false = true;
            }
            Some(TaintEntry::Active(d)) => {
                self.taint_min_cycle = self.taint_min_cycle.min(d);
                return false;
            }
            None => {}
        }
        let d = self.taint_active_depth;
        self.taint_active_depth += 1;
        self.class_static_taint.insert(key, TaintEntry::Active(d));
        let outer_min = std::mem::replace(&mut self.taint_min_cycle, usize::MAX);
        let found = self.scan_class_static(class);
        let lowest = self.taint_min_cycle;
        self.taint_active_depth -= 1;
        let cacheable = class.class.r#type != oxc_ast::ast::ClassType::ClassExpression
            && (process_db_clean || !found);
        if lowest >= d && cacheable {
            self.class_static_taint.insert(key, TaintEntry::Done(found));
        } else if prev_clean_false {
            self.class_static_taint.insert(key, TaintEntry::Done(false));
        } else {
            self.class_static_taint.remove(&key);
        }
        self.taint_min_cycle = if lowest >= d {
            outer_min
        } else {
            outer_min.min(lowest)
        };
        found
    }

    fn scan_class_static(&mut self, class: ClassRef<'a>) -> bool {
        let class_decs = self.decorators(class.file, &class.class.decorators);
        let is_module_class = self.framework.module(&class_decs).is_some();
        for element in &class.class.body.body {
            match element {
                ClassElement::MethodDefinition(m) if m.r#static => {
                    if self
                        .counted_calls(std::ptr::from_ref(&*m.value) as usize)
                        .is_some()
                    {
                        return true;
                    }
                    // NestJS dynamic module factories (`@Module({}) class M {
                    // static forRoot() { return { module: M, providers: [...] }; } }`)
                    // return module metadata rather than running DB work; scan the
                    // returned object literal with `scan_module_meta_expr` (keeping
                    // `skip_functions: true`) so `useFactory: (p) => new Service(p)`
                    // does not falsely flag `M` as DB-reaching (#205).
                    if is_module_class
                        && let Some(body) = &m.value.body
                        && let [Statement::ReturnStatement(ret)] = body.statements.as_slice()
                        && let Some(ret_expr) = &ret.argument
                        && matches!(
                            super::interp::strip_parens(ret_expr),
                            Expression::ObjectExpression(_)
                        )
                    {
                        self.frames.push(Frame {
                            file: class.file,
                            locals: HashMap::new(),
                            env: None,
                            this: Value::Class(class),
                            via: Rc::new(Vec::new()),
                            exit: 0,
                            returns: Vec::new(),
                            func: 0,
                            breakables: Vec::new(),
                            home: Some(class),
                        });
                        let mut scan = Scan {
                            ex: self,
                            found: false,
                            mark: false,
                            skip_functions: true,
                            include_classes: false,
                        };
                        scan_param_defaults(&mut scan, &m.value.params);
                        scan.scan_module_meta_expr(ret_expr, false);
                        let found = scan.found;
                        self.frames.pop();
                        if found {
                            return true;
                        }
                        continue;
                    }
                    let f = Rc::new(Func {
                        home: Some(class),
                        bound: Vec::new(),
                        file: class.file,
                        kind: FuncKind::Function(&m.value),
                        this: Value::Class(class),
                        lexical_via: None,
                        name: None,
                        env: None,
                        this_bound: false,
                    });
                    if self.func_reaches_db_inner(&f) {
                        return true;
                    }
                }
                ClassElement::PropertyDefinition(p) if p.r#static => {
                    if let Some(value) = &p.value {
                        self.frames.push(Frame {
                            file: class.file,
                            locals: HashMap::new(),
                            env: None,
                            this: Value::Class(class),
                            via: Rc::new(Vec::new()),
                            exit: 0,
                            returns: Vec::new(),
                            func: 0,
                            breakables: Vec::new(),
                            home: Some(class),
                        });
                        let mut scan = Scan {
                            ex: self,
                            found: false,
                            mark: false,
                            skip_functions: false,
                            include_classes: false,
                        };
                        scan.visit_expression(value);
                        let found = scan.found;
                        self.frames.pop();
                        if found {
                            return true;
                        }
                    }
                }
                ClassElement::AccessorProperty(a) if a.r#static => {
                    if let Some(value) = &a.value {
                        self.frames.push(Frame {
                            file: class.file,
                            locals: HashMap::new(),
                            env: None,
                            this: Value::Class(class),
                            via: Rc::new(Vec::new()),
                            exit: 0,
                            returns: Vec::new(),
                            func: 0,
                            breakables: Vec::new(),
                            home: Some(class),
                        });
                        let mut scan = Scan {
                            ex: self,
                            found: false,
                            mark: false,
                            skip_functions: false,
                            include_classes: false,
                        };
                        scan.visit_expression(value);
                        let found = scan.found;
                        self.frames.pop();
                        if found {
                            return true;
                        }
                    }
                }
                ClassElement::StaticBlock(b) => {
                    self.frames.push(Frame {
                        file: class.file,
                        locals: HashMap::new(),
                        env: None,
                        this: Value::Class(class),
                        via: Rc::new(Vec::new()),
                        exit: 0,
                        returns: Vec::new(),
                        func: 0,
                        breakables: Vec::new(),
                        home: Some(class),
                    });
                    let mut scan = Scan {
                        ex: self,
                        found: false,
                        mark: false,
                        skip_functions: false,
                        include_classes: false,
                    };
                    for stmt in &b.body {
                        scan.visit_statement(stmt);
                    }
                    let found = scan.found;
                    self.frames.pop();
                    if found {
                        return true;
                    }
                }
                _ => {}
            }
        }
        match self.super_class(class) {
            Some(parent) => self.class_static_reaches_db_inner(parent),
            None => false,
        }
    }

    fn scan_class_mode(
        &mut self,
        class: ClassRef<'a>,
        into: ClassRef<'a>,
        container: bool,
        include_classes: bool,
    ) -> bool {
        let instance = Value::Instance(Rc::new(Instance {
            class,
            fields: None,
            container,
        }));
        if container && let Some(ctor) = super::interp::constructor(class) {
            for param in &ctor.params.items {
                if param.type_annotation.is_some() || !param.decorators.is_empty() {
                    let v = self.injected(
                        class.file,
                        &param.decorators,
                        param.type_annotation.as_deref(),
                        class,
                        Some(into),
                        false,
                    );
                    let reaches = if include_classes {
                        self.value_reaches_db_or_class(&v)
                    } else {
                        self.value_reaches_db(&v)
                    };
                    if reaches {
                        return true;
                    }
                }
            }
        }
        for element in &class.class.body.body {
            match element {
                ClassElement::PropertyDefinition(p) => {
                    if container && let Some(ty) = &p.type_annotation {
                        let v = self.injected(
                            class.file,
                            &p.decorators,
                            Some(ty),
                            class,
                            Some(into),
                            true,
                        );
                        let reaches = if include_classes {
                            self.value_reaches_db_or_class(&v)
                        } else {
                            self.value_reaches_db(&v)
                        };
                        if reaches {
                            return true;
                        }
                    }
                    // A function field (e.g. an arrow field `shut = async () => ...`),
                    // or any property initializer, is code of the class too (#131).
                    if let Some(value) = &p.value {
                        let this = if p.r#static {
                            Value::Class(class)
                        } else {
                            instance.clone()
                        };
                        self.frames.push(Frame {
                            file: class.file,
                            locals: HashMap::new(),
                            env: None,
                            this,
                            via: Rc::new(Vec::new()),
                            exit: 0,
                            returns: Vec::new(),
                            func: 0,
                            breakables: Vec::new(),
                            home: Some(class),
                        });
                        let mut scan = Scan {
                            ex: self,
                            found: false,
                            mark: false,
                            skip_functions: false,
                            include_classes,
                        };
                        scan.visit_expression(value);
                        let found = scan.found;
                        self.frames.pop();
                        if found {
                            return true;
                        }
                    }
                }
                ClassElement::AccessorProperty(a) => {
                    if let Some(value) = &a.value {
                        let this = if a.r#static {
                            Value::Class(class)
                        } else {
                            instance.clone()
                        };
                        self.frames.push(Frame {
                            file: class.file,
                            locals: HashMap::new(),
                            env: None,
                            this,
                            via: Rc::new(Vec::new()),
                            exit: 0,
                            returns: Vec::new(),
                            func: 0,
                            breakables: Vec::new(),
                            home: Some(class),
                        });
                        let mut scan = Scan {
                            ex: self,
                            found: false,
                            mark: false,
                            skip_functions: false,
                            include_classes,
                        };
                        scan.visit_expression(value);
                        let found = scan.found;
                        self.frames.pop();
                        if found {
                            return true;
                        }
                    }
                }
                ClassElement::StaticBlock(b) => {
                    self.frames.push(Frame {
                        file: class.file,
                        locals: HashMap::new(),
                        env: None,
                        this: Value::Class(class),
                        via: Rc::new(Vec::new()),
                        exit: 0,
                        returns: Vec::new(),
                        func: 0,
                        breakables: Vec::new(),
                        home: Some(class),
                    });
                    let mut scan = Scan {
                        ex: self,
                        found: false,
                        mark: false,
                        skip_functions: false,
                        include_classes,
                    };
                    for stmt in &b.body {
                        scan.visit_statement(stmt);
                    }
                    let found = scan.found;
                    self.frames.pop();
                    if found {
                        return true;
                    }
                }
                ClassElement::MethodDefinition(m) => {
                    // `this` in a static method is the class; in an instance method, the instance.
                    let this = if m.r#static {
                        Value::Class(class)
                    } else {
                        instance.clone()
                    };
                    let f = Rc::new(Func {
                        home: Some(class),
                        bound: Vec::new(),
                        file: class.file,
                        kind: FuncKind::Function(&m.value),
                        this,
                        lexical_via: None,
                        name: None,
                        env: None,
                        this_bound: false,
                    });
                    let reaches = if include_classes {
                        self.scan_func_include_classes(&f, false)
                    } else {
                        self.func_reaches_db(&f)
                    };
                    if reaches {
                        return true;
                    }
                }
                _ => {}
            }
        }
        match self.super_class(class) {
            Some(parent) => self.class_reaches_db_mode(parent, into, container, include_classes),
            None => false,
        }
    }

    /// Whether `class` (or any superclass) declares a static member named `key`.
    pub(crate) fn class_has_static_member(&mut self, class: ClassRef<'a>, key: &str) -> bool {
        let mut cur = Some(class);
        for _ in 0..32 {
            let Some(c) = cur else { break };
            for el in &c.class.body.body {
                let hit = match el {
                    ClassElement::MethodDefinition(m) if m.r#static => {
                        m.key.is_specific_static_name(key) || m.key.static_name().is_none()
                    }
                    ClassElement::PropertyDefinition(p) if p.r#static => {
                        p.key.is_specific_static_name(key) || p.key.static_name().is_none()
                    }
                    ClassElement::AccessorProperty(a) if a.r#static => {
                        a.key.is_specific_static_name(key) || a.key.static_name().is_none()
                    }
                    _ => false,
                };
                if hit {
                    return true;
                }
            }
            cur = self.super_class(c);
        }
        false
    }

    /// The last net: a write to a tracked entity that no entry point reached
    /// is not in the model, and the report must say so.
    /// Code that may run without being one of the recognized entry points:
    /// methods with decorators the framework adapter does not read
    /// (`@OnEvent`, `@Interval`, `@Process`, ...), its lifecycle hooks, and
    /// module-level statements.
    /// When it reaches the database, it is not in the model.
    /// An instance of `class` or of any class that extends it: an inherited
    /// method runs on each, with the dependencies the container gives each.
    fn any_instance(&mut self, class: ClassRef<'a>) -> Value<'a> {
        let mut out = vec![Value::Instance(Rc::new(Instance {
            class,
            fields: None,
            container: true,
        }))];
        for i in 0..self.classes.all.len() {
            let cref = self.classes.all[i];
            let mut parent = self.super_class(cref);
            let mut depth = 0;
            while let Some(p) = parent
                && depth < 32
            {
                if p.key() == class.key() {
                    out.push(Value::Instance(Rc::new(Instance {
                        class: cref,
                        fields: None,
                        container: true,
                    })));
                    break;
                }
                parent = self.super_class(p);
                depth += 1;
            }
        }
        match out.len() {
            1 => out.pop().unwrap_or(Value::Unknown),
            _ => Value::OneOf(Rc::new(out)),
        }
    }

    pub(crate) fn report_unrecognized_entry_points(
        &mut self,
        processed: &HashSet<(usize, String)>,
    ) {
        let lifecycle = self.framework.lifecycle_hooks();
        for file in 0..self.p.files.len() {
            for ci in 0..self.classes.by_file[file].len() {
                let cref = self.classes.by_file[file][ci];
                let class = cref.class;
                for element in &class.body.body {
                    // A decorated field holding a function (`@OnEvent(...) handle = async () => ...`).
                    if let ClassElement::PropertyDefinition(prop) = element
                        && let Some(dec) = prop.decorators.first()
                        && let Some(value) = &prop.value
                    {
                        let kind = match value {
                            Expression::ArrowFunctionExpression(f) => Some(FuncKind::Arrow(f)),
                            Expression::FunctionExpression(f) => Some(FuncKind::Function(f)),
                            _ => None,
                        };
                        if let Some(kind) = kind {
                            let f = Rc::new(Func {
                                file,
                                kind,
                                this: self.any_instance(cref),
                                lexical_via: None,
                                name: None,
                                home: Some(cref),
                                bound: Vec::new(),
                                env: None,
                                this_bound: false,
                            });
                            if self.counted_calls(f.key()).is_some() || self.scan_func(&f, false) {
                                let text = self.p.span_text(file, dec.span);
                                let label =
                                    text.split('(').next().unwrap_or(text).trim().to_owned();
                                let name = super::interp::key_name(&prop.key).unwrap_or_default();
                                let at = self.p.loc(file, value.span().start);
                                self.uncovered.insert(Uncovered::new(
                                    at,
                                    format!(
                                        "the `{label}` field {}.{name} reaches the database, but v1 does not treat it as an entry point: not in the model",
                                        cref.name()
                                    ),
                                ));
                            }
                        }
                    }
                    let ClassElement::MethodDefinition(m) = element else {
                        continue;
                    };
                    if m.r#static || m.kind != oxc_ast::ast::MethodDefinitionKind::Method {
                        continue;
                    }
                    let Some(name) = super::interp::key_name(&m.key) else {
                        continue;
                    };
                    if processed.contains(&(cref.key(), name.clone())) {
                        continue;
                    }
                    let what = match m.decorators.first() {
                        Some(dec) => {
                            let text = self.p.span_text(file, dec.span);
                            let label = text.split('(').next().unwrap_or(text).trim().to_owned();
                            format!("the `{label}` method")
                        }
                        None if lifecycle.contains(&name.as_str()) => {
                            "the lifecycle hook".to_owned()
                        }
                        None => continue,
                    };
                    let f = Rc::new(Func {
                        file,
                        kind: FuncKind::Function(&m.value),
                        this: self.any_instance(cref),
                        lexical_via: None,
                        name: None,
                        home: Some(cref),
                        bound: Vec::new(),
                        env: None,
                        this_bound: false,
                    });
                    // Not through the cache: it holds the method with an
                    // instance of its own class only.
                    if self.counted_calls(f.key()).is_some() || self.scan_func(&f, false) {
                        let at = self.p.loc(file, super::method_start(self.p, file, m));
                        self.uncovered.insert(Uncovered::new(
                            at,
                            format!(
                                "{what} {}.{name} reaches the database, but v1 does not treat it as an entry point: not in the model",
                                cref.name()
                            ),
                        ));
                    }
                }
            }
            // Statements that run when the module loads.
            self.frames.push(Frame {
                file,
                locals: HashMap::new(),
                env: None,
                this: Value::Unknown,
                via: Rc::new(Vec::new()),
                exit: 0,
                returns: Vec::new(),
                func: 0,
                breakables: Vec::new(),
                home: None,
            });
            for stmt in &self.p.files[file].program.body {
                let runs = matches!(
                    stmt,
                    Statement::ExpressionStatement(_)
                        | Statement::VariableDeclaration(_)
                        | Statement::ExportDefaultDeclaration(_)
                        | Statement::IfStatement(_)
                        | Statement::ForOfStatement(_)
                        | Statement::ForStatement(_)
                        | Statement::WhileStatement(_)
                        | Statement::TryStatement(_)
                        | Statement::BlockStatement(_)
                ) || matches!(
                    stmt,
                    // A type runs nothing.
                    Statement::ExportDeclaration(e) if !matches!(
                        e.declaration,
                        oxc_ast::ast::Declaration::TSInterfaceDeclaration(_)
                            | oxc_ast::ast::Declaration::TSTypeAliasDeclaration(_)
                    )
                );
                if !runs || declares_table(stmt) {
                    continue;
                }
                let mut scan = Scan {
                    ex: self,
                    found: false,
                    mark: false,
                    skip_functions: true,
                    include_classes: false,
                };
                scan.visit_statement(stmt);
                if scan.found {
                    let at = self.p.loc(file, stmt.span().start);
                    self.uncovered.insert(Uncovered::new(
                        at,
                        "module-level code reaches the database when the module loads: not in the model",
                    ));
                }
            }
            self.frames.pop();
        }
    }

    pub(crate) fn report_unreached_sites(&mut self) {
        for file in 0..self.p.files.len() {
            let mut finder = SiteFinder {
                p: self.p,
                sites: Vec::new(),
            };
            finder.visit_program(self.p.files[file].program);
            for site in finder.sites {
                if self.visited.contains(&(file, site.span.start)) {
                    continue;
                }
                let why = match site.kind {
                    SiteKind::Model { model, writes } => {
                        let Some(entity) = self.model_entity[model] else {
                            continue;
                        };
                        if !writes {
                            continue;
                        }
                        format!(
                            "writes {} but no recognized entry point reaches it ({}): not in the model",
                            self.ents[entity].name,
                            self.framework.entry_points()
                        )
                    }
                    SiteKind::Raw(text) => {
                        let tables: Vec<String> = self
                            .ents
                            .iter()
                            .map(|e| self.p.schema.models[e.model].table.clone())
                            .collect();
                        let writes = match text {
                            Some(text) => matches!(
                                self.p.database.classify(&text, &tables),
                                RawStatement::Update(_)
                                    | RawStatement::OtherWrite(_)
                                    | RawStatement::Anything
                            ),
                            None => true,
                        };
                        if !writes || self.ents.is_empty() {
                            continue;
                        }
                        "raw SQL that may write tracked tables, but no recognized entry point reaches it: not in the model".to_owned()
                    }
                };
                let at = self.p.loc(file, site.span.start);
                self.uncovered.insert(Uncovered::new(at, why));
            }
        }
    }
}

struct Scan<'x, 'p, 'a> {
    ex: &'x mut Extractor<'p, 'a>,
    found: bool,
    mark: bool,
    /// Do not look into function bodies (code that only runs when called).
    skip_functions: bool,
    /// Also treat `Value::Class` whose static/instance members reach the DB
    /// as reaching (#131).
    include_classes: bool,
}

impl<'a> Scan<'_, '_, 'a> {
    fn hit(&mut self, v: &Value<'a>) {
        let reaches = if self.include_classes {
            self.ex.value_reaches_db_or_class(v)
        } else {
            self.ex.value_reaches_db(v)
        };
        if reaches {
            self.found = true;
            if self.mark {
                self.mark_value(v);
            }
        }
    }

    fn mark_value(&mut self, v: &Value<'a>) {
        self.ex.mark_value_sites(v);
    }

    fn done(&self) -> bool {
        self.found && !self.mark
    }

    /// Walks a direct `@Module({...})` object literal at module-load time:
    /// `useValue` identifiers/literals/safe-`new` only register metadata,
    /// whereas `useFactory` executes at NestJS bootstrap so its top-level body
    /// (or referenced function) is always scanned, and any call, getter,
    /// spread, computed key, or non-trivial `new` is scanned normally (#66
    /// review round 2).
    fn scan_module_meta_expr(&mut self, expr: &Expression<'a>, is_factory: bool) {
        if self.done() {
            return;
        }
        let expr = super::interp::strip_parens(expr);
        if is_factory {
            match expr {
                Expression::ArrowFunctionExpression(a) => match &a.body {
                    oxc_ast::ast::ArrowFunctionBody::FunctionBody(b) => {
                        for st in &b.statements {
                            self.visit_statement(st);
                        }
                    }
                    other => {
                        if let Some(e) = other.as_expression() {
                            self.visit_expression(e);
                        }
                    }
                },
                Expression::FunctionExpression(f) => {
                    if let Some(b) = &f.body {
                        for st in &b.statements {
                            self.visit_statement(st);
                        }
                    }
                }
                other => self.visit_expression(other),
            }
            return;
        }
        match expr {
            Expression::Identifier(_)
            | Expression::StringLiteral(_)
            | Expression::NumericLiteral(_)
            | Expression::BooleanLiteral(_)
            | Expression::NullLiteral(_) => {}
            Expression::ObjectExpression(o) => {
                for prop in &o.properties {
                    match prop {
                        oxc_ast::ast::ObjectPropertyKind::ObjectProperty(p) => {
                            if p.key.static_name().is_none()
                                && let Some(k) = p.key.as_expression()
                            {
                                self.visit_expression(k);
                            }
                            self.scan_module_meta_expr(
                                &p.value,
                                p.key.is_specific_static_name("useFactory"),
                            );
                        }
                        oxc_ast::ast::ObjectPropertyKind::MethodProperty(m) => {
                            if m.key.static_name().is_none()
                                && let Some(k) = m.key.as_expression()
                            {
                                self.visit_expression(k);
                            }
                            let is_factory = m.key.is_specific_static_name("useFactory");
                            if m.kind != oxc_ast::ast::ObjectMethodKind::Method {
                                // A getter/setter inside `@Module({...})` runs
                                // when NestJS reads the metadata at boot.
                                let prev = self.skip_functions;
                                self.skip_functions = false;
                                self.visit_function(&m.value, oxc_semantic::ScopeFlags::empty());
                                self.skip_functions = prev;
                            } else if is_factory && let Some(b) = &m.value.body {
                                for st in &b.statements {
                                    self.visit_statement(st);
                                }
                            }
                        }
                        oxc_ast::ast::ObjectPropertyKind::SpreadProperty(s) => {
                            self.visit_expression(&s.argument);
                        }
                    }
                }
            }
            Expression::ArrayExpression(a) => {
                for el in &a.elements {
                    match el {
                        oxc_ast::ast::ArrayExpressionElement::SpreadElement(s) => {
                            self.visit_expression(&s.argument);
                        }
                        oxc_ast::ast::ArrayExpressionElement::Elision(_) => {}
                        other => {
                            if let Some(e) = other.as_expression() {
                                self.scan_module_meta_expr(e, false);
                            }
                        }
                    }
                }
            }
            Expression::NewExpression(n) if self.ex.is_inert_new(self.ex.file(), n, 0) => {}
            other => self.visit_expression(other),
        }
    }
}

impl<'a> Visit<'a> for Scan<'_, '_, 'a> {
    fn visit_identifier_reference(&mut self, it: &IdentifierReference<'a>) {
        if self.done() {
            return;
        }
        if self.skip_functions
            && self
                .ex
                .unwrapped_export_args
                .contains(&(self.ex.file(), it.span.start))
        {
            return;
        }
        let v = self.ex.lookup(it);
        self.hit(&v);
    }

    fn visit_this_expression(&mut self, _it: &ThisExpression) {
        if self.done() {
            return;
        }
        let this = self.ex.frame().this.clone();
        self.hit(&this);
    }

    fn visit_function(&mut self, it: &oxc_ast::ast::Function<'a>, flags: oxc_semantic::ScopeFlags) {
        if !self.skip_functions {
            walk::walk_function(self, it, flags);
        }
    }

    fn visit_arrow_function_expression(&mut self, it: &oxc_ast::ast::ArrowFunctionExpression<'a>) {
        if !self.skip_functions {
            walk::walk_arrow_function_expression(self, it);
        }
    }

    fn visit_super(&mut self, _it: &oxc_ast::ast::Super) {
        if self.done() {
            return;
        }
        let home = self.ex.frame().home;
        if home.is_none() || matches!(self.ex.frame().this, Value::Reaching(_)) {
            self.found = true;
            return;
        }
        if let Some(parent) = home.and_then(|home| self.ex.super_class(home)) {
            let this = self.ex.frame().this.clone();
            if self
                .ex
                .parent_reaches_db_mode(parent, &this, self.include_classes)
            {
                self.found = true;
                if self.mark {
                    let inst = Value::Instance(Rc::new(Instance {
                        class: parent,
                        fields: None,
                        container: false,
                    }));
                    self.mark_value(&inst);
                }
            }
        }
    }

    fn visit_assignment_expression(&mut self, it: &oxc_ast::ast::AssignmentExpression<'a>) {
        if self.done() {
            return;
        }
        // Writing `this.<prop> = rhs` on a concrete class instance does not
        // read `this.<prop>`; only a matching setter or `rhs` can reach the DB.
        if it.operator == oxc_ast::ast::AssignmentOperator::Assign
            && let Some(oxc_ast::ast::SimpleAssignmentTarget::StaticMemberExpression(s)) =
                it.left.as_simple_assignment_target()
            && matches!(s.object, Expression::ThisExpression(_))
        {
            let this = self.ex.frame().this.clone();
            if matches!(this, Value::Instance(_)) {
                let prop = s.property.name.as_str();
                if self.ex.writes.accessor(prop)
                    && self.ex.class_db_accessor(
                        &this,
                        Some(prop),
                        oxc_ast::ast::MethodDefinitionKind::Set,
                        self.mark,
                    )
                {
                    self.found = true;
                }
                self.visit_expression(&it.right);
                return;
            }
        }
        walk::walk_assignment_expression(self, it);
    }

    fn visit_static_member_expression(&mut self, it: &StaticMemberExpression<'a>) {
        if self.done() {
            return;
        }
        if matches!(it.object, Expression::ThisExpression(_)) {
            let this = self.ex.frame().this.clone();
            let prop = it.property.name.as_str();
            let v = self.ex.member(&this, prop);
            self.hit(&v);
            if self.ex.writes.accessor(prop)
                && self.ex.class_db_accessor(
                    &this,
                    Some(prop),
                    oxc_ast::ast::MethodDefinitionKind::Set,
                    self.mark,
                )
            {
                self.found = true;
            }
            return;
        }
        if it.property.name.as_str() == "name"
            && !self.ex.writes.accessor("name")
            && (!self.ex.prop_db_written("name")
                || (!self.ex.writes.writes_prop_or_field_static("name")
                    && !self.ex.writes.writes_dynamic()
                    && !self.ex.writes.symbol_tampered))
            && let Expression::Identifier(id) = super::interp::strip_parens(&it.object)
            && let Value::Class(class) = self.ex.lookup(id)
            && !self.ex.class_has_static_member(class, "name")
            && !self.ex.class_field_db_written(class, Some("name"), true)
        {
            // Reading `SomeClass.name` (e.g. `new Logger(OrdersService.name)`)
            // yields a string without invoking or handing out the class.
            return;
        }
        walk::walk_static_member_expression(self, it);
    }

    fn visit_property_definition(&mut self, it: &oxc_ast::ast::PropertyDefinition<'a>) {
        if self.done() {
            return;
        }
        if self.skip_functions && !it.r#static {
            // Instance field initializers run when the class is constructed,
            // not when the module loads.
            for dec in &it.decorators {
                self.visit_decorator(dec);
            }
            self.visit_property_key(&it.key);
            return;
        }
        walk::walk_property_definition(self, it);
    }

    fn visit_decorator(&mut self, it: &oxc_ast::ast::Decorator<'a>) {
        if self.done() {
            return;
        }
        if self.skip_functions {
            let decs = self.ex.decorators(self.ex.file(), std::slice::from_ref(it));
            if self.ex.framework.module(&decs).is_some()
                && let Expression::CallExpression(call) =
                    super::interp::strip_parens(&it.expression)
                && let [arg] = call.arguments.as_slice()
                && let Some(arg_expr) = arg.as_expression()
            {
                let stripped = super::interp::strip_parens(arg_expr);
                if matches!(stripped, Expression::ObjectExpression(_)) {
                    self.scan_module_meta_expr(stripped, false);
                    return;
                }
                // `@Module(META)` where `META` is a constant object with getters:
                // scan its initializer with `skip_functions = false` so boot-time
                // getter reads are never missed (#66 review round 2).
                if let Expression::Identifier(id) = stripped
                    && let Some((df, ds)) = self.ex.declaration(self.ex.file(), id)
                    && let oxc_ast::AstKind::VariableDeclarator(d) =
                        self.ex.p.files[df].semantic.symbol_declaration(ds).kind()
                    && let Some(init) = &d.init
                {
                    let prev_file = self.ex.file();
                    if df != prev_file {
                        self.ex.frames.push(Frame {
                            file: df,
                            locals: HashMap::new(),
                            env: None,
                            this: Value::Unknown,
                            via: Rc::new(Vec::new()),
                            exit: 0,
                            returns: Vec::new(),
                            func: 0,
                            breakables: Vec::new(),
                            home: None,
                        });
                    }
                    let prev = self.skip_functions;
                    self.skip_functions = false;
                    self.visit_expression(init);
                    self.skip_functions = prev;
                    if df != prev_file {
                        self.ex.frames.pop();
                    }
                }
            }
        }
        walk::walk_decorator(self, it);
    }

    fn visit_new_expression(&mut self, it: &oxc_ast::ast::NewExpression<'a>) {
        if self.done() {
            return;
        }
        if self.skip_functions && self.ex.is_inert_new(self.ex.file(), it, 0) {
            return;
        }
        if self.skip_functions
            && matches!(
                super::interp::strip_parens(&it.callee),
                Expression::ClassExpression(_)
            )
        {
            // `new (class { a = write(); })()` constructs the class when the
            // expression runs, executing its instance field initializers.
            self.skip_functions = false;
            walk::walk_new_expression(self, it);
            self.skip_functions = true;
            return;
        }
        if !self.skip_functions {
            // Constructing a class with `new` executes its constructor,
            // instance field initializers, and methods — never DI metadata — so
            // scan `it.callee` with `include_classes = true` while restoring it
            // before walking `it.arguments` (`new Logger(OrderCanceller.name)`
            // and `new CustomError(OrdersService)` stay clean, #205).
            let prev = self.include_classes;
            self.include_classes = true;
            self.visit_expression(&it.callee);
            self.include_classes = prev;
            if self.done() {
                return;
            }
            for arg in &it.arguments {
                self.visit_argument(arg);
            }
            return;
        }
        walk::walk_new_expression(self, it);
    }

    fn visit_call_expression(&mut self, it: &CallExpression<'a>) {
        if self.done() {
            return;
        }
        let unwrapped = self.skip_functions
            && self
                .ex
                .unwrapped_exports
                .contains(&(self.ex.file(), it.span.start));
        if unwrapped {
            // Generic mode verified the wrapper itself does not touch the
            // database and extracted its callbacks as entry points; still walk
            // arguments with `skip_functions: true` so side-effecting module-
            // load sub-expressions (e.g. `Object.freeze({ init: write() })`)
            // are never hidden.
            for arg in &it.arguments {
                self.visit_argument(arg);
            }
            return;
        }
        if self.skip_functions {
            // A function handed to a call can run (`setInterval(() => ...)`).
            self.skip_functions = false;
            for arg in &it.arguments {
                if matches!(
                    arg,
                    oxc_ast::ast::Argument::ArrowFunctionExpression(_)
                        | oxc_ast::ast::Argument::FunctionExpression(_)
                ) && let Some(e) = arg.as_expression()
                {
                    self.visit_expression(e);
                }
            }
            self.skip_functions = true;
        }
        if self.ex.p.data.call_shape(&self.ex.p.schema, it).is_some() {
            self.found = true;
            if self.mark {
                let file = self.ex.file();
                self.ex.visited.insert((file, it.span.start));
            }
        }
        walk::walk_call_expression(self, it);
    }

    fn visit_tagged_template_expression(&mut self, it: &TaggedTemplateExpression<'a>) {
        if self.done() {
            return;
        }
        if self.ex.p.data.is_raw_tag(&it.tag) {
            self.found = true;
            if self.mark {
                let file = self.ex.file();
                self.ex.visited.insert((file, it.span.start));
            }
        }
        walk::walk_tagged_template_expression(self, it);
    }
}

enum SiteKind {
    Model {
        model: usize,
        writes: bool,
    },
    /// Raw SQL; the text when it is a literal template.
    Raw(Option<String>),
}

struct Site {
    span: Span,
    kind: SiteKind,
}

struct SiteFinder<'p, 'a> {
    p: &'p Project<'a>,
    sites: Vec<Site>,
}

impl<'a> Visit<'a> for SiteFinder<'_, 'a> {
    fn visit_call_expression(&mut self, it: &CallExpression<'a>) {
        match self.p.data.call_shape(&self.p.schema, it) {
            Some(CallShape::Model { model, writes, .. }) => self.sites.push(Site {
                span: it.span,
                kind: SiteKind::Model { model, writes },
            }),
            Some(CallShape::Raw) => self.sites.push(Site {
                span: it.span,
                kind: SiteKind::Raw(None),
            }),
            Some(CallShape::Transaction) | None => {}
        }
        walk::walk_call_expression(self, it);
    }

    fn visit_tagged_template_expression(&mut self, it: &TaggedTemplateExpression<'a>) {
        if self.p.data.is_raw_tag(&it.tag) {
            let mut text = String::new();
            for (i, quasi) in it.quasi.quasis.iter().enumerate() {
                text.push_str(quasi.value.raw.as_str());
                if i + 1 < it.quasi.quasis.len() {
                    text.push_str(&format!("${}", i + 1));
                }
            }
            self.sites.push(Site {
                span: it.span,
                kind: SiteKind::Raw(Some(text)),
            });
        }
        walk::walk_tagged_template_expression(self, it);
    }
}

/// Whether a call is one of the data-access library's, by its shape.
pub(crate) fn is_db_call(p: &Project<'_>, call: &CallExpression<'_>) -> bool {
    p.data.call_shape(&p.schema, call).is_some()
}

/// Whether `stmts` can leave early (`return`, `break`, `continue`), not
/// counting nested functions.
pub(crate) fn leaves_early(stmts: &[Statement<'_>]) -> bool {
    struct Exits(bool);
    impl<'a> Visit<'a> for Exits {
        fn visit_return_statement(&mut self, _: &oxc_ast::ast::ReturnStatement<'a>) {
            self.0 = true;
        }
        fn visit_break_statement(&mut self, _: &oxc_ast::ast::BreakStatement<'a>) {
            self.0 = true;
        }
        fn visit_continue_statement(&mut self, _: &oxc_ast::ast::ContinueStatement<'a>) {
            self.0 = true;
        }
        fn visit_function(&mut self, _: &oxc_ast::ast::Function<'a>, _: oxc_semantic::ScopeFlags) {}
        fn visit_arrow_function_expression(
            &mut self,
            _: &oxc_ast::ast::ArrowFunctionExpression<'a>,
        ) {
        }
    }
    let mut exits = Exits(false);
    for stmt in stmts {
        exits.visit_statement(stmt);
    }
    exits.0
}

/// An inert expression that runs no code when evaluated (identifiers, literals,
/// function/arrow expressions, and plain objects/arrays made of inert values).
pub(crate) fn is_inert_expr(e: &Expression<'_>) -> bool {
    match e {
        Expression::Identifier(_)
        | Expression::StringLiteral(_)
        | Expression::NumericLiteral(_)
        | Expression::BooleanLiteral(_)
        | Expression::NullLiteral(_)
        | Expression::ArrowFunctionExpression(_)
        | Expression::FunctionExpression(_) => true,
        Expression::ParenthesizedExpression(p) => is_inert_expr(&p.expression),
        Expression::TSAsExpression(t) => is_inert_expr(&t.expression),
        Expression::TSSatisfiesExpression(t) => is_inert_expr(&t.expression),
        Expression::TSNonNullExpression(t) => is_inert_expr(&t.expression),
        Expression::TSTypeAssertion(t) => is_inert_expr(&t.expression),
        Expression::ObjectExpression(o) => o.properties.iter().all(|p| match p {
            oxc_ast::ast::ObjectPropertyKind::ObjectProperty(p) => {
                p.key.static_name().is_some() && is_inert_expr(&p.value)
            }
            oxc_ast::ast::ObjectPropertyKind::MethodProperty(m) => {
                m.kind == oxc_ast::ast::ObjectMethodKind::Method && m.key.static_name().is_some()
            }
            oxc_ast::ast::ObjectPropertyKind::SpreadProperty(_) => false,
        }),
        Expression::ArrayExpression(a) => a.elements.iter().all(|el| match el {
            oxc_ast::ast::ArrayExpressionElement::Elision(_) => true,
            oxc_ast::ast::ArrayExpressionElement::SpreadElement(_) => false,
            other => other.as_expression().is_some_and(is_inert_expr),
        }),
        Expression::ClassExpression(c) => {
            c.decorators.is_empty()
                && c.heritage
                    .as_ref()
                    .is_none_or(|h| is_inert_expr(&h.expression))
                && c.body.body.iter().all(|el| match el {
                    ClassElement::MethodDefinition(m) => {
                        m.decorators.is_empty() && m.key.static_name().is_some()
                    }
                    ClassElement::PropertyDefinition(p) => {
                        p.decorators.is_empty()
                            && p.key.static_name().is_some()
                            && (!p.r#static || p.value.as_ref().is_none_or(|v| is_inert_expr(v)))
                    }
                    ClassElement::TSIndexSignature(_) => true,
                    _ => false,
                })
        }
        _ => false,
    }
}

/// `const T = { A: a, B: b }`, `export const alias = fn`, `export const C =
/// class { ... }`, or `export default fn`: inert bindings that run nothing
/// when the module loads, whatever their values do when called.
fn declares_table(stmt: &Statement<'_>) -> bool {
    if let Statement::ExportDefaultDeclaration(e) = stmt {
        return e.declaration.as_expression().is_some_and(is_inert_expr);
    }
    let decl = match stmt {
        Statement::VariableDeclaration(d) => &**d,
        Statement::ExportDeclaration(e) => match &e.declaration {
            oxc_ast::ast::Declaration::VariableDeclaration(d) => &**d,
            _ => return false,
        },
        _ => return false,
    };
    decl.kind == oxc_ast::ast::VariableDeclarationKind::Const
        && decl.declarations.iter().all(|d| {
            matches!(d.id, oxc_ast::ast::BindingPattern::BindingIdentifier(_))
                && d.init.as_ref().is_some_and(|init| is_inert_expr(init))
        })
}

/// Scans default initializers in `params` without walking type annotations.
fn scan_param_defaults<'a>(
    scan: &mut Scan<'_, '_, 'a>,
    params: &'a oxc_ast::ast::FormalParameters<'a>,
) {
    fn walk_pattern<'a>(scan: &mut Scan<'_, '_, 'a>, pat: &'a oxc_ast::ast::BindingPattern<'a>) {
        match pat {
            oxc_ast::ast::BindingPattern::AssignmentPattern(p) => {
                scan.visit_expression(&p.right);
                walk_pattern(scan, &p.left);
            }
            oxc_ast::ast::BindingPattern::ObjectPattern(p) => {
                for prop in &p.properties {
                    if prop.key.static_name().is_none()
                        && let Some(expr) = prop.key.as_expression()
                    {
                        scan.visit_expression(expr);
                    }
                    walk_pattern(scan, &prop.value);
                }
                if let Some(rest) = &p.rest {
                    walk_pattern(scan, &rest.argument);
                }
            }
            oxc_ast::ast::BindingPattern::ArrayPattern(p) => {
                for el in p.elements.iter().flatten() {
                    walk_pattern(scan, el);
                }
                if let Some(rest) = &p.rest {
                    walk_pattern(scan, &rest.argument);
                }
            }
            oxc_ast::ast::BindingPattern::BindingIdentifier(_) => {}
        }
    }
    for param in &params.items {
        if let Some(init) = &param.initializer {
            scan.visit_expression(init);
        }
        walk_pattern(scan, &param.pattern);
    }
    if let Some(rest) = &params.rest {
        walk_pattern(scan, &rest.rest.argument);
    }
}
