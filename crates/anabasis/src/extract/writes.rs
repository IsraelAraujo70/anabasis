//! Properties the application writes in memory, anywhere.
//!
//! A status the code read can be overwritten in memory before it is tested
//! (`order.status = X`), through any alias (`copy.order.status = X`,
//! `Object.assign(row, patch)`), in any file. Following every alias across the
//! whole project is a lost cause; this module answers a per-target question for
//! every write in the project: can the object this write mutates alias a
//! database read (`Row`), an entry-point input (`Name`), a `Date`, or an
//! unrelated class instance?
//!
//! - Writes into a **fresh plain object** — an object/array/collection/Buffer/
//!   TypedArray literal or allocation (`{}`, `[]`, `new Map()`, `Buffer.alloc()`,
//!   `new Uint8Array()`, `Object.create(null)`, `Array.from()`,
//!   `Object.fromEntries()`, `Object.assign({}, ...)`), a local binding holding
//!   only such allocations (`const where = {}; where.status = status`), or an
//!   owned nested fresh container (`result.bySource[k] = ...`,
//!   `config[method][field] = state` when prototype-pollution-safe) — cannot
//!   alias a read, input, `Date`, or class instance, so they do not poison
//!   `props`, `fields`, or `dynamic` (#65).
//! - Writes into a **fresh class instance** (`new ResponseDto()`, or `this` in
//!   a constructor, field initializer, or static block of a plain class whose
//!   inheritance chain has no class decorators and no constructor returning a
//!   non-`this` value) can only affect instances in that class's hierarchy
//!   (`this_any` / `this_fields`), not reads, inputs, `Date`s, or unrelated
//!   classes.
//! - Writes with a **known static key** (`obj.prop = v`, `header[10] = 0`,
//!   `Object.assign(target, { extra })`, `Reflect.set(target, 'extra', v)`,
//!   `Object.defineProperty(target, 'extra', ...)`) record only that concrete
//!   property name (never `dynamic`) when the target is non-fresh and the key
//!   is not `__proto__`/`prototype`.
//! - Any other target or dynamic write keeps the conservative project-wide rule
//!   (`props` / `dynamic`), and in any ordinary method `this` is still treated
//!   conservatively for dynamic writes (`m.call(row)`), as in #120.

use std::collections::{HashMap, HashSet};

use oxc_ast::AstKind;
use oxc_ast::ast::{
    AccessorProperty, Argument, AssignmentExpression, AssignmentOperator, AssignmentTarget,
    BindingPattern, CallExpression, Class, ClassElement, Expression, ForInStatement,
    ForOfStatement, ForStatementLeft, Function, IdentifierReference, MemberExpression,
    MethodDefinition, MethodDefinitionKind, NewExpression, ObjectExpression, ObjectPropertyKind,
    Program, PropertyDefinition, SimpleAssignmentTarget, StaticBlock, UnaryExpression,
    UnaryOperator, UpdateExpression,
};
use oxc_ast_visit::{Visit, walk};
use oxc_semantic::{NodeId, ScopeFlags, Semantic, SymbolId};
use oxc_span::GetSpan;

use super::value::ClassRef;
use crate::project::{Export, FileId, ImportName, Project};

#[derive(Default)]
pub(crate) struct WriteSet<'a> {
    props: HashSet<String>,
    /// Properties written through `this` (outside a known construction-time
    /// class).
    fields: HashSet<String>,
    /// `this` outside any class handed to code that may write any of its
    /// fields, or written by a property that is data.
    any_field: bool,
    /// Classes whose `this` is handed to code that may write any of its
    /// fields (`set(this, 'step', 1)`, `new Helper(this)`), or whose fresh
    /// instance / construction-time `this` is written by a property that is
    /// data (`Object.assign(this, init)`, `Object.assign(new Dto(), init)`):
    /// any field of an instance of a class in their line may be written.
    pub this_any: Vec<ClassRef<'a>>,
    /// Specific fields written on a fresh instance or construction-time `this`
    /// of a specific class: only instances of classes in that class's line may
    /// have that field written.
    pub this_fields: Vec<(ClassRef<'a>, String)>,
    /// Some write whose property the extractor cannot name, into an object
    /// it cannot tell apart from a read or an input.
    dynamic: bool,
    /// A `Date` may be changed in place somewhere (`setTime`, `setHours`, a
    /// method named so taken as a value, a computed member).
    pub date_setters: bool,
    /// Properties some getter, setter or `accessor` defines: reading one
    /// runs code.
    accessors: HashSet<String>,
    /// An accessor whose name the extractor cannot read.
    dynamic_accessor: bool,
    /// Method names declared on classes or object literals (including function-valued
    /// properties): calling one of these on an unknown/argument receiver may run
    /// project code rather than a built-in prototype method (#131).
    methods: HashSet<String>,
    /// A class/object method whose name is computed.
    dynamic_method: bool,
}

impl<'a> WriteSet<'a> {
    pub fn of(p: &Project<'a>) -> WriteSet<'a> {
        let mut set = WriteSet::default();
        let mut class_by_ptr: HashMap<usize, ClassRef<'a>> = HashMap::new();
        let mut file_eval: Vec<bool> = Vec::with_capacity(p.files.len());
        let mut pre_define_keys: HashSet<String> = HashSet::new();
        let mut pre_define_any = false;
        for (file, source) in p.files.iter().enumerate() {
            file_eval.push(has_direct_eval(source.program));
            collect_define_prop_keys(source.program, &mut pre_define_keys, &mut pre_define_any);
            for node in source.semantic.nodes().iter() {
                if let AstKind::Class(class) = node.kind() {
                    class_by_ptr
                        .insert(std::ptr::from_ref(class) as usize, ClassRef { file, class });
                }
            }
        }
        let mut this_any_ptrs: HashSet<usize> = HashSet::new();
        let mut this_field_ptrs: HashSet<(usize, String)> = HashSet::new();
        for (file, source) in p.files.iter().enumerate() {
            let mut finder = Finder {
                p,
                file,
                set: &mut set,
                sem: &source.semantic,
                file_eval: &file_eval,
                pre_define_keys: &pre_define_keys,
                pre_define_any,
                class: None,
                this_at: None,
                this_in_class_method: false,
                constructor: 0,
                class_method: 0,
                classes: &mut this_any_ptrs,
                class_fields: &mut this_field_ptrs,
            };
            finder.visit_program(source.program);
        }
        for (file, source) in p.files.iter().enumerate() {
            for node in source.semantic.nodes().iter() {
                if let AstKind::Class(class) = node.kind() {
                    let ptr = std::ptr::from_ref(class) as usize;
                    if this_any_ptrs.contains(&ptr) {
                        set.this_any.push(ClassRef { file, class });
                    }
                }
            }
        }
        let mut field_entries: Vec<(usize, String)> = this_field_ptrs.into_iter().collect();
        field_entries.sort();
        for (ptr, field) in field_entries {
            if let Some(&cref) = class_by_ptr.get(&ptr) {
                set.this_fields.push((cref, field));
            }
        }
        set
    }

    /// Whether a property with this name may be written somewhere.
    pub fn writes(&self, prop: &str) -> bool {
        self.dynamic || self.props.contains(prop)
    }

    /// Some write whose property the extractor cannot name: a `Date`
    /// method among them.
    pub fn writes_dynamic(&self) -> bool {
        self.dynamic
    }

    /// Whether reading a property with this name may run a getter.
    pub fn accessor(&self, prop: &str) -> bool {
        self.dynamic_accessor || self.accessors.contains(prop)
    }

    /// Whether any getter, setter, or `accessor` exists in the project.
    pub fn any_accessor(&self) -> bool {
        self.dynamic_accessor || !self.accessors.is_empty()
    }

    /// Whether a class field with this name may be written somewhere,
    /// through `this` or not, leaving aside `this_any` and `this_fields`,
    /// which depend on the class.
    pub fn writes_field(&self, field: &str) -> bool {
        self.writes(field) || self.any_field || self.fields.contains(field)
    }

    /// Whether any project class or object literal declares a method (or
    /// function-valued property) with this name (#131).
    pub fn defines_method(&self, name: &str) -> bool {
        self.dynamic_method || self.methods.contains(name)
    }
}

/// What was done to `this`.
#[derive(Clone, Copy)]
enum Doubt {
    /// Written through a property that is data.
    Write,
    /// Handed to a call.
    Handed,
}

/// Provenance of an object being written to.
#[derive(Clone, Copy, PartialEq, Eq)]
enum TargetKind {
    /// Brand-new plain object/array/Buffer/TypedArray/collection that cannot
    /// alias any DB `Row`, entry-point `Name`, `Date`, or class instance.
    FreshPlain,
    /// Brand-new instance of a specific safe project class (or construction-time
    /// `this` of a plain class): can only alias instances in that class's line.
    FreshClass(usize),
    /// Anything else: may alias a `Row`, `Name`, `Date`, or class instance.
    Any,
}

struct Finder<'p, 's, 'w, 'a> {
    p: &'p Project<'a>,
    file: FileId,
    set: &'w mut WriteSet<'a>,
    sem: &'s Semantic<'a>,
    file_eval: &'s [bool],
    /// Property names targeted anywhere in the project by `defineProperty`
    /// (which can install a getter/setter on an aliased `Object.prototype`).
    pre_define_keys: &'s HashSet<String>,
    /// Whether any file has a dynamic `defineProperty`, `defineProperties`,
    /// `__defineGetter__`, `__defineSetter__`, or `setPrototypeOf`.
    pre_define_any: bool,
    /// The class being walked, when it extends nothing.
    class: Option<usize>,
    /// The class `this` is the instance being built of (or the class
    /// itself, in a static block) where the walk is; `None` anywhere else.
    this_at: Option<usize>,
    /// Whether `this` is bound to a class method, constructor, field
    /// initializer, or static block (rather than a standalone function).
    this_in_class_method: bool,
    /// The function of the constructor being walked.
    constructor: usize,
    /// The function of any `MethodDefinition` currently being entered.
    class_method: usize,
    /// The classes `this_any` is made of, by address.
    classes: &'w mut HashSet<usize>,
    /// Per-class static field writes `(class_ptr, field)`.
    class_fields: &'w mut HashSet<(usize, String)>,
}

impl Finder<'_, '_, '_, '_> {
    /// An object a property that is data was written into: `this` in a
    /// class, a new object, a fresh class instance, or anything.
    fn any_property_of(&mut self, target: &Expression<'_>) {
        match target.get_inner_expression() {
            Expression::ThisExpression(_) => self.this_in_doubt(Doubt::Write),
            e => match self.classify_target(e, 0) {
                TargetKind::FreshPlain => {}
                TargetKind::FreshClass(class) => {
                    self.classes.insert(class);
                }
                TargetKind::Any => self.set.dynamic = true,
            },
        }
    }

    /// Record a write to a known static property name `prop` on `target`.
    fn static_property_of(&mut self, target: &Expression<'_>, prop: String) {
        if matches!(target.get_inner_expression(), Expression::ThisExpression(_)) {
            if is_proto_write_key(&prop) {
                self.this_in_doubt(Doubt::Write);
            } else if let Some(class) = self.this_at {
                self.class_fields.insert((class, prop));
            } else if self.this_in_class_method {
                self.set.fields.insert(prop);
            } else {
                // Standalone function (`function f(this: any) { this.x = 1; }`):
                // `this` may be any row, input, or instance.
                self.set.fields.insert(prop.clone());
                self.set.props.insert(prop);
            }
            return;
        }
        if is_proto_write_key(&prop) || is_prototype_object_target(target) {
            match self.classify_target(target, 0) {
                TargetKind::FreshPlain => {}
                TargetKind::FreshClass(class) => {
                    self.classes.insert(class);
                }
                TargetKind::Any => {
                    self.set.dynamic = true;
                    self.set.any_field = true;
                }
            }
            return;
        }
        match self.classify_target(target, 0) {
            TargetKind::FreshPlain => {}
            TargetKind::FreshClass(class) => {
                self.class_fields.insert((class, prop));
            }
            TargetKind::Any => {
                self.set.props.insert(prop);
            }
        }
    }

    /// `this` may get any field written; outside a class, any property of
    /// anything when written so.
    fn this_in_doubt(&mut self, doubt: Doubt) {
        match (self.this_at, doubt) {
            (Some(class), _) => {
                self.classes.insert(class);
            }
            (None, Doubt::Write) => self.set.dynamic = true,
            (None, Doubt::Handed) => self.set.any_field = true,
        }
    }

    fn accessor(&mut self, key: &oxc_ast::ast::PropertyKey<'_>) {
        match super::interp::key_name(key) {
            Some(name) => {
                self.set.accessors.insert(name);
            }
            None => self.set.dynamic_accessor = true,
        }
    }

    fn method_name(&mut self, key: &oxc_ast::ast::PropertyKey<'_>) {
        match super::interp::key_name(key) {
            Some(name) => {
                self.set.methods.insert(name);
            }
            None => self.set.dynamic_method = true,
        }
    }

    fn member(&mut self, m: &MemberExpression<'_>) {
        match m {
            MemberExpression::StaticMemberExpression(s) => {
                self.static_property_of(&s.object, s.property.name.as_str().to_owned());
            }
            MemberExpression::ComputedMemberExpression(c) => {
                if matches!(
                    c.object.get_inner_expression(),
                    Expression::ThisExpression(_)
                ) && self.this_at.is_none()
                {
                    self.this_in_doubt(Doubt::Write);
                } else if let Some(prop) = static_key_name(&c.expression) {
                    self.static_property_of(&c.object, prop);
                } else {
                    self.any_property_of(&c.object);
                }
            }
            MemberExpression::PrivateFieldExpression(p) => {
                if matches!(
                    p.object.get_inner_expression(),
                    Expression::ThisExpression(_)
                ) {
                    let field = format!("#{}", p.field.name);
                    if let Some(class) = self.this_at {
                        self.class_fields.insert((class, field));
                    } else {
                        self.set.fields.insert(field);
                    }
                }
            }
        }
    }

    fn simple_target(&mut self, t: &SimpleAssignmentTarget<'_>) {
        match t {
            SimpleAssignmentTarget::TSAsExpression(e) => {
                if let Some(m) = e.expression.get_inner_expression().as_member_expression() {
                    self.member(m);
                }
            }
            SimpleAssignmentTarget::TSSatisfiesExpression(e) => {
                if let Some(m) = e.expression.get_inner_expression().as_member_expression() {
                    self.member(m);
                }
            }
            SimpleAssignmentTarget::TSNonNullExpression(e) => {
                if let Some(m) = e.expression.get_inner_expression().as_member_expression() {
                    self.member(m);
                }
            }
            SimpleAssignmentTarget::TSTypeAssertion(e) => {
                if let Some(m) = e.expression.get_inner_expression().as_member_expression() {
                    self.member(m);
                }
            }
            other => {
                if let Some(m) = other.as_member_expression() {
                    self.member(m);
                }
            }
        }
    }

    fn target(&mut self, t: &AssignmentTarget<'_>) {
        match t {
            AssignmentTarget::ArrayAssignmentTarget(_)
            | AssignmentTarget::ObjectAssignmentTarget(_) => {
                // Destructuring into members: name them if they are plain, else give up.
                let mut inner = TargetMembers(self);
                inner.visit_assignment_target(t);
            }
            other => {
                if let Some(simple) = other.as_simple_assignment_target() {
                    self.simple_target(simple);
                }
            }
        }
    }

    /// Classify the object that `e` evaluates to, to decide whether writing
    /// properties on it can alias a DB read, entry input, `Date`, or class
    /// instance.
    fn classify_target(&self, e: &Expression<'_>, depth: u32) -> TargetKind {
        if depth > 8 {
            return TargetKind::Any;
        }
        match e.get_inner_expression() {
            Expression::ThisExpression(_) => {
                self.this_at.map_or(TargetKind::Any, TargetKind::FreshClass)
            }
            Expression::ObjectExpression(o) => {
                if obj_has_proto_key(o) {
                    TargetKind::Any
                } else {
                    TargetKind::FreshPlain
                }
            }
            Expression::ArrayExpression(_) => TargetKind::FreshPlain,
            Expression::NewExpression(n) => {
                if is_fresh_builtin_new(self.sem, n) {
                    TargetKind::FreshPlain
                } else if let Some(class_ptr) = self.resolve_safe_class_expr(&n.callee) {
                    TargetKind::FreshClass(class_ptr)
                } else {
                    TargetKind::Any
                }
            }
            Expression::CallExpression(c) => self.classify_call(c, depth),
            Expression::ConditionalExpression(c) => {
                match (
                    self.classify_target(&c.consequent, depth + 1),
                    self.classify_target(&c.alternate, depth + 1),
                ) {
                    (TargetKind::FreshPlain, TargetKind::FreshPlain) => TargetKind::FreshPlain,
                    (TargetKind::FreshClass(a), TargetKind::FreshClass(b)) if a == b => {
                        TargetKind::FreshClass(a)
                    }
                    _ => TargetKind::Any,
                }
            }
            Expression::LogicalExpression(l)
                if matches!(
                    l.operator,
                    oxc_ast::ast::LogicalOperator::Coalesce | oxc_ast::ast::LogicalOperator::Or
                ) =>
            {
                match (
                    self.classify_target(&l.left, depth + 1),
                    self.classify_target(&l.right, depth + 1),
                ) {
                    (TargetKind::FreshPlain, TargetKind::FreshPlain) => TargetKind::FreshPlain,
                    (TargetKind::FreshClass(a), TargetKind::FreshClass(b)) if a == b => {
                        TargetKind::FreshClass(a)
                    }
                    _ => TargetKind::Any,
                }
            }
            Expression::AssignmentExpression(a)
                if a.operator == AssignmentOperator::LogicalNullish =>
            {
                if self.classify_target(&a.right, depth + 1) != TargetKind::FreshPlain {
                    return TargetKind::Any;
                }
                match &a.left {
                    AssignmentTarget::StaticMemberExpression(s) => {
                        if self.is_owned_static_member(
                            &s.object,
                            s.property.name.as_str(),
                            depth + 1,
                        ) {
                            TargetKind::FreshPlain
                        } else {
                            TargetKind::Any
                        }
                    }
                    AssignmentTarget::ComputedMemberExpression(c) => {
                        if self.is_owned_computed_member(&c.object, &c.expression, depth + 1) {
                            TargetKind::FreshPlain
                        } else {
                            TargetKind::Any
                        }
                    }
                    _ => TargetKind::Any,
                }
            }
            Expression::Identifier(id) => self.classify_identifier(id, depth),
            Expression::StaticMemberExpression(s) => {
                if self.is_owned_static_member(&s.object, s.property.name.as_str(), depth + 1) {
                    TargetKind::FreshPlain
                } else {
                    TargetKind::Any
                }
            }
            Expression::ComputedMemberExpression(c) => {
                if self.is_owned_computed_member(&c.object, &c.expression, depth + 1) {
                    TargetKind::FreshPlain
                } else {
                    TargetKind::Any
                }
            }
            _ => TargetKind::Any,
        }
    }

    fn classify_call(&self, c: &CallExpression<'_>, depth: u32) -> TargetKind {
        let callee = c.callee.get_inner_expression();
        // `Array(...)` without `new`
        if is_unshadowed_global(self.sem, callee, "Array") {
            return TargetKind::FreshPlain;
        }
        if let Expression::StaticMemberExpression(m) = callee {
            let prop = m.property.name.as_str();
            if is_unshadowed_global(self.sem, &m.object, "Array") && matches!(prop, "from" | "of") {
                return TargetKind::FreshPlain;
            }
            if is_unshadowed_global(self.sem, &m.object, "Object") {
                if prop == "fromEntries" {
                    return TargetKind::FreshPlain;
                }
                if prop == "create"
                    && c.arguments.len() == 1
                    && c.arguments[0].as_expression().is_some_and(|e| {
                        matches!(e.get_inner_expression(), Expression::NullLiteral(_))
                    })
                {
                    return TargetKind::FreshPlain;
                }
                if prop == "assign"
                    && !c
                        .arguments
                        .iter()
                        .any(|a| matches!(a, Argument::SpreadElement(_)))
                    && let Some(first) = c.arguments.first().and_then(Argument::as_expression)
                {
                    return self.classify_target(first, depth + 1);
                }
            }
            if self.is_buffer_global(&m.object)
                && matches!(
                    prop,
                    "alloc" | "allocUnsafe" | "allocUnsafeSlow" | "from" | "concat"
                )
            {
                return TargetKind::FreshPlain;
            }
        }
        TargetKind::Any
    }

    fn is_buffer_global(&self, e: &Expression<'_>) -> bool {
        let Expression::Identifier(id) = e.get_inner_expression() else {
            return false;
        };
        let Some(r) = id.reference_id.get() else {
            return false;
        };
        match self.sem.scoping().get_reference(r).symbol_id() {
            None => id.name == "Buffer",
            Some(sym) => self.p.files[self.file]
                .imports
                .get(&sym)
                .is_some_and(|imp| {
                    matches!(imp.specifier.as_str(), "buffer" | "node:buffer")
                        && matches!(&imp.name, ImportName::Named(n) if n == "Buffer")
                }),
        }
    }

    fn classify_identifier(&self, id: &IdentifierReference<'_>, depth: u32) -> TargetKind {
        if self.file_eval[self.file] {
            return TargetKind::Any;
        }
        let scoping = self.sem.scoping();
        let Some(symbol) = id
            .reference_id
            .get()
            .and_then(|r| scoping.get_reference(r).symbol_id())
        else {
            return TargetKind::Any;
        };
        if scoping.symbol_redeclarations(symbol).len() > 1 {
            return TargetKind::Any;
        }
        let AstKind::VariableDeclarator(d) = self.sem.symbol_declaration(symbol).kind() else {
            return TargetKind::Any;
        };
        if !matches!(d.id, BindingPattern::BindingIdentifier(_)) {
            return TargetKind::Any;
        }
        if !scoping.symbol_is_mutated(symbol) {
            return d
                .init
                .as_ref()
                .map_or(TargetKind::Any, |i| self.classify_target(i, depth + 1));
        }
        // A reassigned `let` binding is still `FreshPlain` if its initializer
        // (when present) and every write to it are plain `=` assignments of
        // `FreshPlain` values.
        if let Some(init) = &d.init
            && self.classify_target(init, depth + 1) != TargetKind::FreshPlain
        {
            return TargetKind::Any;
        }
        let nodes = self.sem.nodes();
        for r in scoping.get_resolved_references(symbol) {
            if !r.is_write() {
                continue;
            }
            let node = r.node_id();
            let span = nodes.kind(node).span();
            let parent = nodes.parent_id(node);
            let AstKind::AssignmentExpression(a) = nodes.kind(parent) else {
                return TargetKind::Any;
            };
            if a.operator != AssignmentOperator::Assign
                || a.left.span() != span
                || self.classify_target(&a.right, depth + 1) != TargetKind::FreshPlain
            {
                return TargetKind::Any;
            }
        }
        TargetKind::FreshPlain
    }

    /// Resolve `callee` (an identifier) to a safe project class whose `new C(...)`
    /// always returns a brand-new instance of `C` (no class decorators, no
    /// non-safe heritage, and no constructor returning a non-`this` value).
    fn resolve_safe_class_expr(&self, callee: &Expression<'_>) -> Option<usize> {
        let Expression::Identifier(id) = callee.get_inner_expression() else {
            return None;
        };
        let sym = id
            .reference_id
            .get()
            .and_then(|r| self.sem.scoping().get_reference(r).symbol_id())?;
        resolve_safe_class(self.p, self.file_eval, self.file, sym, 0)
    }

    /// Static nested property chain `base.p1.p2...pn` (e.g., `result.bySource`
    /// in `result.bySource[k] = ...`, or `filter.where` in `filter.where.status = ...`).
    /// Returns `true` iff `base` is an unescaped owned local `ObjectExpression`
    /// whose nested slot at `[p1, ..., pn]` can only ever hold a `FreshPlain` object.
    fn is_owned_static_member(&self, object: &Expression<'_>, prop: &str, depth: u32) -> bool {
        if self.file_eval[self.file] || depth > 8 || is_object_proto_key(prop) {
            return false;
        }
        // Collect chain `base.p1.p2...pn`
        let mut path = vec![prop.to_owned()];
        let mut cur = object.get_inner_expression();
        let root_id = loop {
            match cur {
                Expression::Identifier(id) => break id,
                Expression::StaticMemberExpression(s) => {
                    let name = s.property.name.as_str();
                    if is_object_proto_key(name) || path.len() >= 4 {
                        return false;
                    }
                    path.push(name.to_owned());
                    cur = s.object.get_inner_expression();
                }
                _ => return false,
            }
        };
        path.reverse();

        let scoping = self.sem.scoping();
        let Some(symbol) = root_id
            .reference_id
            .get()
            .and_then(|r| scoping.get_reference(r).symbol_id())
        else {
            return false;
        };
        if scoping.symbol_is_mutated(symbol)
            || scoping.symbol_redeclarations(symbol).len() > 1
            || scoping.symbol_scope_id(symbol) == scoping.root_scope_id()
        {
            return false;
        }
        let decl_node = self.sem.symbol_declaration(symbol);
        let AstKind::VariableDeclarator(d) = decl_node.kind() else {
            return false;
        };
        if !matches!(d.id, BindingPattern::BindingIdentifier(_)) {
            return false;
        }
        let Some(init) = d.init.as_ref() else {
            return false;
        };
        let Expression::ObjectExpression(root_obj) = init.get_inner_expression() else {
            return false;
        };
        // Walk the literal along `path`: every intermediate object must be a
        // plain ObjectExpression with no spreads, no `__proto__`, and no
        // getters/setters/methods; the final slot must be `FreshPlain`.
        let mut cur_obj = root_obj;
        for (i, segment) in path.iter().enumerate() {
            if !is_pure_plain_object_lit(cur_obj) {
                return false;
            }
            let Some(val) = object_lit_static_prop(cur_obj, segment) else {
                return false;
            };
            if i + 1 == path.len() {
                if self.classify_target(val, depth + 1) != TargetKind::FreshPlain {
                    return false;
                }
            } else if let Expression::ObjectExpression(next_obj) = val.get_inner_expression() {
                cur_obj = next_obj;
            } else {
                return false;
            }
        }

        // Verify no reference to `symbol` can replace any slot along `path`
        // with a non-FreshPlain object or let external code mutate `symbol`
        // before the write.
        let decl_id = decl_node.id();
        let (decl_callable, decl_is_generator) = enclosing_callable(self.sem, decl_id);
        let uncaptured = scoping
            .get_resolved_references(symbol)
            .all(|r| enclosing_callable(self.sem, r.node_id()).0 == decl_callable);

        for r in scoping.get_resolved_references(symbol) {
            if r.is_write() {
                return false;
            }
            if !self.check_owned_static_ref(
                r.node_id(),
                &path,
                uncaptured && !decl_is_generator,
                depth + 1,
            ) {
                return false;
            }
        }
        true
    }

    fn check_owned_static_ref(
        &self,
        ref_node: NodeId,
        path: &[String],
        allow_return: bool,
        depth: u32,
    ) -> bool {
        let nodes = self.sem.nodes();
        let (cur, parent) = skip_transparent_up(self.sem, ref_node);
        if parent == cur {
            return false;
        }
        if is_read_only_use(self.sem, cur, parent, path.len() == 1) {
            return true;
        }
        if allow_return && is_direct_return_use(self.sem, cur, parent) {
            return true;
        }

        // Walk static member chain starting at `ref_node`
        let mut idx = 0usize;
        let mut node = cur;
        let mut par = parent;
        loop {
            let node_span = nodes.kind(node).span();
            let prop_name = match nodes.kind(par) {
                AstKind::StaticMemberExpression(m) if m.object.span() == node_span => {
                    Some(m.property.name.as_str().to_owned())
                }
                AstKind::ComputedMemberExpression(m) if m.object.span() == node_span => {
                    static_key_name(&m.expression)
                }
                _ => None,
            };
            let Some(prop) = prop_name else {
                return false;
            };
            if is_object_proto_key(&prop) {
                return false;
            }
            let (next_node, next_par) = skip_transparent_up(self.sem, par);
            if idx < path.len() && prop == path[idx] {
                idx += 1;
                if idx == path.len() {
                    // Reached the owned FreshPlain leaf slot `base.p1...pn`.
                    // Ensure this slot is never overwritten with a non-FreshPlain value.
                    return self.check_slot_use(next_node, next_par, depth);
                }
                // Still a strict prefix of `path`: cannot be written, called, or escaped;
                // must either be a read-only test or continue walking `path`.
                if is_read_only_use(self.sem, next_node, next_par, idx + 1 == path.len()) {
                    return true;
                }
                node = next_node;
                par = next_par;
            } else {
                // Diverged to a sibling property on `base` (or on a strict prefix).
                // Disallow method calls (`base.foo(...)`), tagged templates
                // (`` base.foo`...` ``), and any property name that may have an
                // accessor installed on an aliased `Object.prototype` (all of
                // which run code with `this === base`).
                if is_call_or_tag_callee(self.sem, next_node, next_par) {
                    return false;
                }
                if self.pre_define_any || self.pre_define_keys.contains(&prop) {
                    return false;
                }
                return true;
            }
        }
    }

    /// Dynamic nested element `base[k1]` (e.g., `config[method]` in
    /// `config[method][field] = state` or `matrix[i]` in `matrix[i][j] = 0`).
    /// Returns `true` iff `base` is an owned local container holding only
    /// `FreshPlain` values AND `base[k1]` cannot hit `Object.prototype`
    /// (either `base` is `Object.create(null)` or `k1` is provably safe).
    fn is_owned_computed_member(
        &self,
        object: &Expression<'_>,
        key_expr: &Expression<'_>,
        depth: u32,
    ) -> bool {
        if self.file_eval[self.file] || depth > 8 {
            return false;
        }
        // Static string key on a plain object literal: delegate to static member check.
        if let Some(prop) = static_key_name(key_expr)
            && self.is_owned_static_member(object, &prop, depth + 1)
        {
            return true;
        }
        let Expression::Identifier(root_id) = object.get_inner_expression() else {
            return false;
        };
        let scoping = self.sem.scoping();
        let Some(symbol) = root_id
            .reference_id
            .get()
            .and_then(|r| scoping.get_reference(r).symbol_id())
        else {
            return false;
        };
        if scoping.symbol_is_mutated(symbol)
            || scoping.symbol_redeclarations(symbol).len() > 1
            || scoping.symbol_scope_id(symbol) == scoping.root_scope_id()
        {
            return false;
        }
        let decl_node = self.sem.symbol_declaration(symbol);
        let AstKind::VariableDeclarator(d) = decl_node.kind() else {
            return false;
        };
        if !matches!(d.id, BindingPattern::BindingIdentifier(_)) {
            return false;
        }
        let Some(init) = d.init.as_ref() else {
            return false;
        };
        let (null_proto, is_array) = match init.get_inner_expression() {
            Expression::CallExpression(c) if is_object_create_null(self.sem, c) => (true, false),
            Expression::ObjectExpression(o) => {
                if !is_pure_plain_object_lit(o) {
                    return false;
                }
                for prop in &o.properties {
                    let ObjectPropertyKind::ObjectProperty(p) = prop else {
                        return false;
                    };
                    if self.classify_target(&p.value, depth + 1) != TargetKind::FreshPlain {
                        return false;
                    }
                }
                (false, false)
            }
            Expression::ArrayExpression(a) => {
                for el in &a.elements {
                    match el {
                        oxc_ast::ast::ArrayExpressionElement::SpreadElement(_) => return false,
                        oxc_ast::ast::ArrayExpressionElement::Elision(_) => {}
                        other => {
                            let Some(e) = other.as_expression() else {
                                return false;
                            };
                            if self.classify_target(e, depth + 1) != TargetKind::FreshPlain {
                                return false;
                            }
                        }
                    }
                }
                (false, true)
            }
            Expression::NewExpression(n)
                if is_unshadowed_global(self.sem, &n.callee, "Array")
                    && (n.arguments.is_empty()
                        || (n.arguments.len() == 1
                            && n.arguments[0].as_expression().is_some_and(|e| {
                                matches!(
                                    e.get_inner_expression(),
                                    Expression::NumericLiteral(lit) if lit.value.is_finite()
                                )
                            }))) =>
            {
                (false, true)
            }
            _ => return false,
        };

        // Guard against prototype pollution (`config["__proto__"][field] = ...`
        // and `arr["map"].status = ...`):
        // - arrays require a numeric index key (never `Array.prototype` strings);
        // - plain objects require null prototype or a provably safe key.
        if is_array {
            if !is_numeric_index_key(self.p, self.file, self.sem, key_expr) {
                return false;
            }
        } else if !null_proto && !is_safe_index_key(self.p, self.file, self.sem, key_expr) {
            return false;
        }

        let decl_id = decl_node.id();
        let (decl_callable, decl_is_generator) = enclosing_callable(self.sem, decl_id);
        let uncaptured = scoping
            .get_resolved_references(symbol)
            .all(|r| enclosing_callable(self.sem, r.node_id()).0 == decl_callable);

        for r in scoping.get_resolved_references(symbol) {
            if r.is_write() {
                return false;
            }
            if !self.check_owned_container_ref(
                r.node_id(),
                null_proto,
                is_array,
                uncaptured && !decl_is_generator,
                depth + 1,
            ) {
                return false;
            }
        }
        true
    }

    fn check_owned_container_ref(
        &self,
        ref_node: NodeId,
        null_proto: bool,
        is_array: bool,
        allow_return: bool,
        depth: u32,
    ) -> bool {
        let nodes = self.sem.nodes();
        let (cur, parent) = skip_transparent_up(self.sem, ref_node);
        if parent == cur {
            return false;
        }
        if is_read_only_use(self.sem, cur, parent, true) {
            return true;
        }
        if allow_return && is_direct_return_use(self.sem, cur, parent) {
            return true;
        }
        let cur_span = nodes.kind(cur).span();
        match nodes.kind(parent) {
            AstKind::StaticMemberExpression(m) if m.object.span() == cur_span => {
                let prop = m.property.name.as_str();
                let (next_node, next_par) = skip_transparent_up(self.sem, parent);
                if is_array && prop == "length" {
                    return !is_member_write_site(self.sem, next_node, next_par);
                }
                if is_array
                    && prop == "push"
                    && let AstKind::CallExpression(c) = nodes.kind(next_par)
                    && c.callee.span() == nodes.kind(next_node).span()
                {
                    return c.arguments.iter().all(|a| {
                        a.as_expression().is_some_and(|e| {
                            self.classify_target(e, depth + 1) == TargetKind::FreshPlain
                        })
                    });
                }
                if is_array {
                    return false;
                }
                if is_object_proto_key(prop) {
                    return false;
                }
                if !null_proto && (self.pre_define_any || self.pre_define_keys.contains(prop)) {
                    return false;
                }
                if is_call_or_tag_callee(self.sem, next_node, next_par) {
                    return false;
                }
                self.check_slot_use(next_node, next_par, depth)
            }
            AstKind::ComputedMemberExpression(m) if m.object.span() == cur_span => {
                if is_array {
                    if !is_numeric_index_key(self.p, self.file, self.sem, &m.expression) {
                        return false;
                    }
                } else if !null_proto {
                    if !is_safe_index_key(self.p, self.file, self.sem, &m.expression) {
                        return false;
                    }
                    if self.pre_define_any || !self.pre_define_keys.is_empty() {
                        return false;
                    }
                }
                let (next_node, next_par) = skip_transparent_up(self.sem, parent);
                if is_call_or_tag_callee(self.sem, next_node, next_par) {
                    return false;
                }
                self.check_slot_use(next_node, next_par, depth)
            }
            _ => false,
        }
    }

    /// Check how an owned container's slot (`result.bySource` or `config[k]`)
    /// is used: reads and nested mutations are fine, while overwriting the slot
    /// itself is allowed ONLY for `=` / `??=` with a `FreshPlain` RHS.
    fn check_slot_use(&self, slot_node: NodeId, parent: NodeId, depth: u32) -> bool {
        let nodes = self.sem.nodes();
        let slot_span = nodes.kind(slot_node).span();
        match nodes.kind(parent) {
            AstKind::AssignmentExpression(a) if a.left.span() == slot_span => {
                matches!(
                    a.operator,
                    AssignmentOperator::Assign | AssignmentOperator::LogicalNullish
                ) && self.classify_target(&a.right, depth + 1) == TargetKind::FreshPlain
            }
            AstKind::UpdateExpression(_)
            | AstKind::ArrayAssignmentTarget(_)
            | AstKind::ObjectAssignmentTarget(_)
            | AstKind::AssignmentTargetWithDefault(_)
            | AstKind::AssignmentTargetPropertyProperty(_)
            | AstKind::AssignmentTargetRest(_) => false,
            AstKind::UnaryExpression(u) if u.operator == UnaryOperator::Delete => false,
            AstKind::ForOfStatement(f) if f.left.span() == slot_span => false,
            AstKind::ForInStatement(f) if f.left.span() == slot_span => false,
            _ => true,
        }
    }
}

struct TargetMembers<'f, 'p, 's, 'w, 'a>(&'f mut Finder<'p, 's, 'w, 'a>);

impl<'a> Visit<'a> for TargetMembers<'_, '_, '_, '_, '_> {
    fn visit_simple_assignment_target(&mut self, it: &SimpleAssignmentTarget<'a>) {
        self.0.simple_target(it);
    }
}

impl<'a> Visit<'a> for Finder<'_, '_, '_, '_> {
    fn visit_assignment_expression(&mut self, it: &AssignmentExpression<'a>) {
        self.target(&it.left);
        walk::walk_assignment_expression(self, it);
    }

    fn visit_update_expression(&mut self, it: &UpdateExpression<'a>) {
        self.simple_target(&it.argument);
        walk::walk_update_expression(self, it);
    }

    fn visit_unary_expression(&mut self, it: &UnaryExpression<'a>) {
        if it.operator == UnaryOperator::Delete
            && let Some(m) = unwrap_delete_member(&it.argument)
        {
            self.member(m);
        }
        walk::walk_unary_expression(self, it);
    }

    fn visit_for_of_statement(&mut self, it: &ForOfStatement<'a>) {
        if !matches!(it.left, ForStatementLeft::VariableDeclaration(_))
            && let Some(t) = it.left.as_assignment_target()
        {
            self.target(t);
        }
        walk::walk_for_of_statement(self, it);
    }

    fn visit_for_in_statement(&mut self, it: &ForInStatement<'a>) {
        if !matches!(it.left, ForStatementLeft::VariableDeclaration(_))
            && let Some(t) = it.left.as_assignment_target()
        {
            self.target(t);
        }
        walk::walk_for_in_statement(self, it);
    }

    fn visit_class(&mut self, it: &Class<'a>) {
        let plain = it.heritage.is_none()
            && !it.declare
            && it
                .decorators
                .iter()
                .all(|d| is_nestjs_metadata_decorator(self.p, self.file, d));
        let outer = std::mem::replace(
            &mut self.class,
            plain.then_some(std::ptr::from_ref(it) as usize),
        );
        walk::walk_class(self, it);
        self.class = outer;
    }

    // A computed key and a decorator run with the `this` around the class;
    // a field's value, a static block and a constructor's body with the
    // class's.

    fn visit_decorator(&mut self, it: &oxc_ast::ast::Decorator<'a>) {
        let outer = self.this_at.take();
        let outer_in_cls = std::mem::replace(&mut self.this_in_class_method, false);
        walk::walk_decorator(self, it);
        self.this_at = outer;
        self.this_in_class_method = outer_in_cls;
    }

    fn visit_property_definition(&mut self, it: &PropertyDefinition<'a>) {
        if it.value.as_ref().is_none_or(|v| !is_plain_primitive_lit(v)) {
            self.method_name(&it.key);
        }
        for decorator in &it.decorators {
            self.visit_decorator(decorator);
        }
        self.visit_property_key(&it.key);
        if let Some(value) = &it.value {
            let outer = std::mem::replace(&mut self.this_at, self.class);
            let outer_in_cls = std::mem::replace(&mut self.this_in_class_method, true);
            self.visit_expression(value);
            self.this_at = outer;
            self.this_in_class_method = outer_in_cls;
        }
    }

    fn visit_object_property(&mut self, it: &oxc_ast::ast::ObjectProperty<'a>) {
        if !is_plain_primitive_lit(&it.value) {
            self.method_name(&it.key);
        }
        walk::walk_object_property(self, it);
    }

    fn visit_accessor_property(&mut self, it: &AccessorProperty<'a>) {
        self.accessor(&it.key);
        for decorator in &it.decorators {
            self.visit_decorator(decorator);
        }
        self.visit_property_key(&it.key);
        if let Some(value) = &it.value {
            let outer = std::mem::replace(&mut self.this_at, self.class);
            let outer_in_cls = std::mem::replace(&mut self.this_in_class_method, true);
            self.visit_expression(value);
            self.this_at = outer;
            self.this_in_class_method = outer_in_cls;
        }
    }

    fn visit_static_block(&mut self, it: &StaticBlock<'a>) {
        let outer = std::mem::replace(&mut self.this_at, self.class);
        let outer_in_cls = std::mem::replace(&mut self.this_in_class_method, true);
        walk::walk_static_block(self, it);
        self.this_at = outer;
        self.this_in_class_method = outer_in_cls;
    }

    fn visit_object_method_property(&mut self, it: &oxc_ast::ast::ObjectMethodProperty<'a>) {
        if it.kind != oxc_ast::ast::ObjectMethodKind::Method {
            self.accessor(&it.key);
        } else {
            self.method_name(&it.key);
        }
        walk::walk_object_method_property(self, it);
    }

    fn visit_method_definition(&mut self, it: &MethodDefinition<'a>) {
        if matches!(
            it.kind,
            MethodDefinitionKind::Get | MethodDefinitionKind::Set
        ) {
            self.accessor(&it.key);
        } else if it.kind == MethodDefinitionKind::Method {
            self.method_name(&it.key);
        }
        let outer_ctor = self.constructor;
        let outer_method = self.class_method;
        let fn_ptr = std::ptr::from_ref(&*it.value) as usize;
        self.class_method = fn_ptr;
        if it.kind == MethodDefinitionKind::Constructor {
            self.constructor = fn_ptr;
            for param in &it.value.params.items {
                if (param.accessibility.is_some() || param.readonly)
                    && param
                        .initializer
                        .as_ref()
                        .is_none_or(|v| !is_plain_primitive_lit(v))
                    && let Some(id) = param.pattern.get_binding_identifier()
                {
                    self.set.methods.insert(id.name.as_str().to_owned());
                }
            }
        }
        walk::walk_method_definition(self, it);
        self.constructor = outer_ctor;
        self.class_method = outer_method;
    }

    fn visit_function(&mut self, it: &Function<'a>, flags: ScopeFlags) {
        let fn_ptr = std::ptr::from_ref(it) as usize;
        let at = if fn_ptr == self.constructor {
            self.class
        } else {
            None
        };
        let in_cls = fn_ptr == self.class_method;
        let outer = std::mem::replace(&mut self.this_at, at);
        let outer_in_cls = std::mem::replace(&mut self.this_in_class_method, in_cls);
        walk::walk_function(self, it, flags);
        self.this_at = outer;
        self.this_in_class_method = outer_in_cls;
    }

    fn visit_call_expression(&mut self, it: &CallExpression<'a>) {
        // `this` handed to any call (a library's `set`, an aliased
        // `Object.assign`) may get any field written.
        if hands_this(&it.arguments) {
            self.this_in_doubt(Doubt::Handed);
        }
        // A writer called directly writes into its first argument only (and
        // `Reflect.set` into its receiver, the fourth); taken as a value
        // (`const assign = Object.assign`), it may write into anything
        // (`visit_member_expression`).
        if let Some(m) = it.callee.get_inner_expression().as_member_expression()
            && writer(m)
        {
            let name = m.static_property_name().and_then(|n| n.as_str());
            if let Some(name) = name {
                match name {
                    "defineProperty" => match it.arguments.get(1).and_then(Argument::as_expression)
                    {
                        Some(e) => match e.get_inner_expression() {
                            Expression::StringLiteral(s) => {
                                if let Some(k) = s.value.as_str() {
                                    self.set.accessors.insert(k.to_owned());
                                } else {
                                    self.set.dynamic_accessor = true;
                                }
                            }
                            _ => self.set.dynamic_accessor = true,
                        },
                        None => self.set.dynamic_accessor = true,
                    },
                    "defineProperties" => self.set.dynamic_accessor = true,
                    _ => {}
                }
            }
            let has_spread = it
                .arguments
                .iter()
                .any(|a| matches!(a, Argument::SpreadElement(_)));
            if has_spread {
                self.set.dynamic = true;
            } else {
                match name {
                    Some("assign") => {
                        match it.arguments.first().and_then(Argument::as_expression) {
                            None => self.set.dynamic = true,
                            Some(target)
                                if matches!(
                                    target.get_inner_expression(),
                                    Expression::ThisExpression(_)
                                ) =>
                            {
                                self.this_in_doubt(Doubt::Write);
                            }
                            Some(target) => {
                                if let Some(keys) = static_assign_keys(self.sem, &it.arguments[1..])
                                {
                                    for k in keys {
                                        self.static_property_of(target, k);
                                    }
                                } else {
                                    self.any_property_of(target);
                                }
                            }
                        }
                    }
                    Some("defineProperty" | "deleteProperty" | "set") => {
                        let static_key = it
                            .arguments
                            .get(1)
                            .and_then(Argument::as_expression)
                            .and_then(static_key_name);
                        let mut targets = vec![it.arguments.first()];
                        if is_reflect(m, "set") && it.arguments.len() > 3 {
                            targets.push(it.arguments.get(3));
                        }
                        for target in targets {
                            match (target.and_then(Argument::as_expression), &static_key) {
                                (Some(target), _)
                                    if matches!(
                                        target.get_inner_expression(),
                                        Expression::ThisExpression(_)
                                    ) =>
                                {
                                    self.this_in_doubt(Doubt::Write);
                                }
                                (Some(target), Some(k)) => {
                                    self.static_property_of(target, k.clone());
                                }
                                (Some(target), None) => self.any_property_of(target),
                                (None, _) => self.set.dynamic = true,
                            }
                        }
                    }
                    _ => match it.arguments.first().and_then(Argument::as_expression) {
                        Some(target) => self.any_property_of(target),
                        None => self.set.dynamic = true,
                    },
                }
            }
            walk::walk_expression(self, m.object());
            for arg in &it.arguments {
                self.visit_argument(arg);
            }
            return;
        }
        if let Some(m) = it.callee.get_inner_expression().as_member_expression()
            && let Some(name) = m.static_property_name().and_then(|n| n.as_str())
            && matches!(name, "__defineGetter__" | "__defineSetter__")
        {
            let target = m.object();
            let has_spread = it
                .arguments
                .iter()
                .any(|a| matches!(a, Argument::SpreadElement(_)));
            let static_key = (!has_spread)
                .then(|| {
                    it.arguments
                        .first()
                        .and_then(Argument::as_expression)
                        .and_then(static_key_name)
                })
                .flatten();
            if let Some(k) = static_key {
                self.set.accessors.insert(k.clone());
                if matches!(target.get_inner_expression(), Expression::ThisExpression(_)) {
                    self.this_in_doubt(Doubt::Write);
                } else {
                    self.static_property_of(target, k);
                }
            } else {
                self.set.dynamic_accessor = true;
                if matches!(target.get_inner_expression(), Expression::ThisExpression(_)) {
                    self.this_in_doubt(Doubt::Write);
                } else {
                    self.any_property_of(target);
                }
            }
            walk::walk_expression(self, m.object());
            for arg in &it.arguments {
                self.visit_argument(arg);
            }
            return;
        }
        walk::walk_call_expression(self, it);
    }

    fn visit_new_expression(&mut self, it: &NewExpression<'a>) {
        if hands_this(&it.arguments) {
            self.this_in_doubt(Doubt::Handed);
        }
        walk::walk_new_expression(self, it);
    }

    fn visit_tagged_template_expression(
        &mut self,
        it: &oxc_ast::ast::TaggedTemplateExpression<'a>,
    ) {
        if it.quasi.expressions.iter().any(expr_hands_this) {
            self.this_in_doubt(Doubt::Handed);
        }
        walk::walk_tagged_template_expression(self, it);
    }

    fn visit_member_expression(&mut self, it: &MemberExpression<'a>) {
        // Writes whose property is data (`Object.assign`, `defineProperty`,
        // `Reflect.set`) taken as a value, also through `globalThis.Object`.
        if writer(it) {
            self.set.dynamic = true;
        }
        if let Some(name) = it.static_property_name().and_then(|n| n.as_str()) {
            if matches!(name, "__defineGetter__" | "__defineSetter__") {
                self.set.dynamic = true;
                self.set.any_field = true;
                self.set.dynamic_accessor = true;
            }
            let date_setter = matches!(
                name.strip_prefix("setUTC")
                    .or_else(|| name.strip_prefix("set")),
                Some(
                    "Time"
                        | "FullYear"
                        | "Year"
                        | "Month"
                        | "Date"
                        | "Hours"
                        | "Minutes"
                        | "Seconds"
                        | "Milliseconds"
                )
            );
            if date_setter {
                self.set.date_setters = true;
            }
        }
        walk::walk_member_expression(self, it);
    }
}

/// Collect property names targeted by `defineProperty` / `defineProperties` /
/// `__defineGetter__` / `__defineSetter__` / `setPrototypeOf` across the file,
/// which can install accessors on an aliased `Object.prototype`.
fn collect_define_prop_keys(program: &Program<'_>, keys: &mut HashSet<String>, any: &mut bool) {
    struct DefineFinder<'k> {
        keys: &'k mut HashSet<String>,
        any: &'k mut bool,
    }
    impl<'a> Visit<'a> for DefineFinder<'_> {
        fn visit_call_expression(&mut self, it: &CallExpression<'a>) {
            if let Some(m) = it.callee.get_inner_expression().as_member_expression()
                && let Some(name) = m.static_property_name().and_then(|n| n.as_str())
            {
                match name {
                    "defineProperty" => {
                        if let Some(k) = it
                            .arguments
                            .get(1)
                            .and_then(Argument::as_expression)
                            .and_then(static_key_name)
                        {
                            self.keys.insert(k);
                        } else {
                            *self.any = true;
                        }
                    }
                    "__defineGetter__" | "__defineSetter__" => {
                        if let Some(k) = it
                            .arguments
                            .first()
                            .and_then(Argument::as_expression)
                            .and_then(static_key_name)
                        {
                            self.keys.insert(k);
                        } else {
                            *self.any = true;
                        }
                        walk::walk_expression(self, m.object());
                        for arg in &it.arguments {
                            self.visit_argument(arg);
                        }
                        return;
                    }
                    "defineProperties" | "setPrototypeOf" => {
                        *self.any = true;
                    }
                    _ => {}
                }
            }
            walk::walk_call_expression(self, it);
        }
        fn visit_member_expression(&mut self, it: &MemberExpression<'a>) {
            if let Some(name) = it.static_property_name().and_then(|n| n.as_str())
                && matches!(name, "__defineGetter__" | "__defineSetter__")
            {
                *self.any = true;
            }
            walk::walk_member_expression(self, it);
        }
    }
    let mut f = DefineFinder { keys, any };
    f.visit_program(program);
}

/// Whether `program` contains a direct `eval(...)` call, which can inspect or
/// reassign local bindings without naming them.
fn has_direct_eval(program: &Program<'_>) -> bool {
    struct EvalFinder(bool);
    impl<'a> Visit<'a> for EvalFinder {
        fn visit_call_expression(&mut self, it: &CallExpression<'a>) {
            if it.callee.get_inner_expression().is_specific_id("eval") {
                self.0 = true;
                return;
            }
            walk::walk_call_expression(self, it);
        }
    }
    let mut f = EvalFinder(false);
    f.visit_program(program);
    f.0
}

/// Static property name from a computed key expression (string literal,
/// finite numeric literal, or expression-free template literal).
fn static_key_name(e: &Expression<'_>) -> Option<String> {
    match e.get_inner_expression() {
        Expression::StringLiteral(s) => s.value.as_str().map(str::to_owned),
        Expression::NumericLiteral(n) if n.value.is_finite() => Some(js_num_key(n.value)),
        Expression::TemplateLiteral(t) if t.expressions.is_empty() && t.quasis.len() == 1 => t
            .quasis[0]
            .value
            .cooked
            .as_ref()
            .and_then(|s| s.as_str())
            .map(str::to_owned),
        _ => None,
    }
}

fn js_num_key(n: f64) -> String {
    if n == 0.0 {
        "0".to_owned()
    } else if n.fract() == 0.0 && n.abs() < 1e15 {
        format!("{}", n as i64)
    } else {
        n.to_string()
    }
}

fn is_proto_write_key(name: &str) -> bool {
    matches!(name, "__proto__" | "prototype")
}

/// Whether `target` is itself a `.prototype` or `.__proto__` member access
/// (e.g. `Object.prototype`, `Array.prototype`, `x.__proto__`): writing any
/// property onto a prototype object can inject inherited properties on fresh
/// objects, rows, inputs, or instances anywhere in the project.
fn is_prototype_object_target(target: &Expression<'_>) -> bool {
    let inner = target.get_inner_expression();
    let Some(m) = inner.as_member_expression() else {
        return false;
    };
    match m {
        MemberExpression::StaticMemberExpression(s) => is_proto_write_key(s.property.name.as_str()),
        MemberExpression::ComputedMemberExpression(c) => {
            static_key_name(&c.expression).is_some_and(|k| is_proto_write_key(&k))
        }
        MemberExpression::PrivateFieldExpression(_) => false,
    }
}

fn unwrap_delete_member<'a>(mut e: &'a Expression<'a>) -> Option<&'a MemberExpression<'a>> {
    loop {
        e = e.get_inner_expression();
        match e {
            Expression::ChainExpression(c) => match &c.expression {
                oxc_ast::ast::ChainElement::TSNonNullExpression(nn) => e = &nn.expression,
                other => return other.as_member_expression(),
            },
            other => return other.as_member_expression(),
        }
    }
}

fn is_call_or_tag_callee(sem: &Semantic<'_>, node: NodeId, parent: NodeId) -> bool {
    let nodes = sem.nodes();
    let span = nodes.kind(node).span();
    match nodes.kind(parent) {
        AstKind::CallExpression(c) => c.callee.span() == span,
        AstKind::TaggedTemplateExpression(t) => t.tag.span() == span,
        _ => false,
    }
}

fn is_exported_symbol(p: &Project<'_>, file: FileId, sym: SymbolId) -> bool {
    p.files[file]
        .exports
        .values()
        .any(|e| matches!(e, Export::Local(s) if *s == sym))
}

fn is_object_proto_key(name: &str) -> bool {
    matches!(
        name,
        "__proto__"
            | "prototype"
            | "constructor"
            | "hasOwnProperty"
            | "isPrototypeOf"
            | "propertyIsEnumerable"
            | "toLocaleString"
            | "toString"
            | "valueOf"
            | "__defineGetter__"
            | "__defineSetter__"
            | "__lookupGetter__"
            | "__lookupSetter__"
    )
}

/// Extract statically-known non-proto property names copied by `Object.assign`
/// source arguments. Returns `None` if there are no source arguments or any
/// source may copy unknown keys (identifier, call, spread, computed key, or
/// `__proto__`/`prototype`).
fn static_assign_keys(sem: &Semantic<'_>, sources: &[Argument<'_>]) -> Option<Vec<String>> {
    if sources.is_empty() {
        return None;
    }
    let mut keys = Vec::new();
    for arg in sources {
        let e = arg.as_expression()?;
        collect_assign_source_keys(sem, e, &mut keys, 0)?;
    }
    Some(keys)
}

fn collect_assign_source_keys(
    sem: &Semantic<'_>,
    e: &Expression<'_>,
    out: &mut Vec<String>,
    depth: u32,
) -> Option<()> {
    if depth > 8 {
        return None;
    }
    match e.get_inner_expression() {
        Expression::NullLiteral(_) => Some(()),
        Expression::Identifier(id)
            if is_unshadowed_global(sem, e, "undefined") && id.name == "undefined" =>
        {
            Some(())
        }
        Expression::ConditionalExpression(c) => {
            collect_assign_source_keys(sem, &c.consequent, out, depth + 1)?;
            collect_assign_source_keys(sem, &c.alternate, out, depth + 1)
        }
        Expression::ObjectExpression(o) => {
            for prop in &o.properties {
                match prop {
                    ObjectPropertyKind::SpreadProperty(_) => return None,
                    ObjectPropertyKind::ObjectProperty(p) => {
                        let k = super::interp::key_name(&p.key)?;
                        if is_proto_write_key(&k) {
                            return None;
                        }
                        out.push(k);
                    }
                    ObjectPropertyKind::MethodProperty(m) => {
                        let k = super::interp::key_name(&m.key)?;
                        if is_proto_write_key(&k) {
                            return None;
                        }
                        out.push(k);
                    }
                }
            }
            Some(())
        }
        _ => None,
    }
}

/// Whether `o` has a `__proto__` property (which sets its `[[Prototype]]` in JS).
fn obj_has_proto_key(o: &ObjectExpression<'_>) -> bool {
    o.properties.iter().any(|p| match p {
        ObjectPropertyKind::ObjectProperty(prop) => {
            super::interp::key_name(&prop.key).as_deref() == Some("__proto__")
        }
        _ => false,
    })
}

/// Whether `o` is a plain object literal with no spreads, no `__proto__`,
/// no getters/setters/methods, and no computed keys.
fn is_pure_plain_object_lit(o: &ObjectExpression<'_>) -> bool {
    o.properties.iter().all(|p| match p {
        ObjectPropertyKind::ObjectProperty(prop) => {
            super::interp::key_name(&prop.key).is_some_and(|k| !is_object_proto_key(&k))
        }
        ObjectPropertyKind::SpreadProperty(_) | ObjectPropertyKind::MethodProperty(_) => false,
    })
}

/// Return the last initializer expression for static property `name` on a pure
/// plain `ObjectExpression`.
fn object_lit_static_prop<'a>(
    o: &'a ObjectExpression<'a>,
    name: &str,
) -> Option<&'a Expression<'a>> {
    let mut found = None;
    for prop in &o.properties {
        if let ObjectPropertyKind::ObjectProperty(p) = prop
            && super::interp::key_name(&p.key).as_deref() == Some(name)
        {
            found = Some(&p.value);
        }
    }
    found
}

/// Resolve `(file, sym)` across project imports to a concrete project `Class`
/// whose `new C(...)` always allocates and returns a fresh instance of `C`.
fn resolve_safe_class(
    p: &Project<'_>,
    file_eval: &[bool],
    file: FileId,
    sym: SymbolId,
    depth: u32,
) -> Option<usize> {
    if depth > 12 || file_eval[file] {
        return None;
    }
    let source = &p.files[file];
    let scoping = source.semantic.scoping();
    if scoping.symbol_is_mutated(sym) || scoping.symbol_redeclarations(sym).len() > 1 {
        return None;
    }
    if let Some(imp) = source.imports.get(&sym) {
        let target = p.resolve(file, &imp.specifier)?;
        let export_name = match &imp.name {
            ImportName::Named(n) => n.as_str(),
            ImportName::Default => "default",
            ImportName::Namespace => return None,
        };
        return resolve_exported_safe_class(p, file_eval, target, export_name, depth + 1);
    }
    let class = match source.semantic.symbol_declaration(sym).kind() {
        AstKind::Class(c) => c,
        AstKind::VariableDeclarator(d) if matches!(d.id, BindingPattern::BindingIdentifier(_)) => {
            match d.init.as_ref()?.get_inner_expression() {
                Expression::ClassExpression(c) => c,
                _ => return None,
            }
        }
        _ => return None,
    };
    if !class_always_returns_fresh_this(p, file_eval, file, class, depth) {
        return None;
    }
    Some(std::ptr::from_ref(class) as usize)
}

fn resolve_exported_safe_class(
    p: &Project<'_>,
    file_eval: &[bool],
    file: FileId,
    name: &str,
    depth: u32,
) -> Option<usize> {
    if depth > 12 {
        return None;
    }
    match p.files[file].exports.get(name)? {
        Export::Local(sym) => resolve_safe_class(p, file_eval, file, *sym, depth + 1),
        Export::From { specifier, name } => {
            let target = p.resolve(file, specifier)?;
            let next_name = match name {
                ImportName::Named(n) => n.as_str(),
                ImportName::Default => "default",
                ImportName::Namespace => return None,
            };
            resolve_exported_safe_class(p, file_eval, target, next_name, depth + 1)
        }
    }
}

/// Whether `dec` is a known NestJS metadata-only class decorator
/// (`@Injectable`, `@Controller`, `@Module`, `@Global`, `@Catch`, `@Processor`)
/// imported directly from `@nestjs/common` or `@nestjs/bullmq`, which attaches
/// reflection metadata without replacing or wrapping the class constructor.
pub(super) fn is_nestjs_metadata_decorator(
    p: &Project<'_>,
    file: FileId,
    dec: &oxc_ast::ast::Decorator<'_>,
) -> bool {
    let expr = dec.expression.get_inner_expression();
    let callee = match expr {
        Expression::CallExpression(c) => c.callee.get_inner_expression(),
        other => other,
    };
    let Expression::Identifier(id) = callee else {
        return false;
    };
    let source = &p.files[file];
    let scoping = source.semantic.scoping();
    let Some(sym) = id
        .reference_id
        .get()
        .and_then(|r| scoping.get_reference(r).symbol_id())
    else {
        return false;
    };
    if scoping.symbol_is_mutated(sym) {
        return false;
    }
    let Some(imp) = source.imports.get(&sym) else {
        return false;
    };
    match (imp.specifier.as_str(), &imp.name) {
        ("@nestjs/common", ImportName::Named(name)) => matches!(
            name.as_str(),
            "Injectable" | "Controller" | "Module" | "Global" | "Catch"
        ),
        ("@nestjs/bullmq", ImportName::Named(name)) => name == "Processor",
        _ => false,
    }
}

fn class_always_returns_fresh_this(
    p: &Project<'_>,
    file_eval: &[bool],
    file: FileId,
    class: &Class<'_>,
    depth: u32,
) -> bool {
    // Ambient classes have unknown runtime constructors; custom class
    // decorators can replace the constructor with an arbitrary function.
    if class.declare
        || !class
            .decorators
            .iter()
            .all(|d| is_nestjs_metadata_decorator(p, file, d))
    {
        return false;
    }
    if let Some(heritage) = &class.heritage {
        let Expression::Identifier(parent_id) = heritage.expression.get_inner_expression() else {
            return false;
        };
        let Some(parent_sym) = parent_id.reference_id.get().and_then(|r| {
            p.files[file]
                .semantic
                .scoping()
                .get_reference(r)
                .symbol_id()
        }) else {
            return false;
        };
        if resolve_safe_class(p, file_eval, file, parent_sym, depth + 1).is_none() {
            return false;
        }
    }
    for el in &class.body.body {
        if let ClassElement::MethodDefinition(m) = el
            && m.kind == MethodDefinitionKind::Constructor
            && let Some(body) = &m.value.body
            && ctor_has_non_this_return(body)
        {
            return false;
        }
    }
    true
}

/// Whether a constructor body contains a `return <expr>` where `<expr>` is not
/// literally `this` (ignoring nested functions, arrows, and classes).
fn ctor_has_non_this_return(body: &oxc_ast::ast::FunctionBody<'_>) -> bool {
    struct ReturnCheck(bool);
    impl<'a> Visit<'a> for ReturnCheck {
        fn visit_return_statement(&mut self, it: &oxc_ast::ast::ReturnStatement<'a>) {
            if let Some(arg) = &it.argument
                && !matches!(arg.get_inner_expression(), Expression::ThisExpression(_))
            {
                self.0 = true;
            }
        }
        fn visit_function(&mut self, _: &Function<'a>, _: ScopeFlags) {}
        fn visit_arrow_function_expression(
            &mut self,
            _: &oxc_ast::ast::ArrowFunctionExpression<'a>,
        ) {
        }
        fn visit_class(&mut self, _: &Class<'a>) {}
    }
    let mut check = ReturnCheck(false);
    check.visit_function_body(body);
    check.0
}

fn is_unshadowed_global(sem: &Semantic<'_>, e: &Expression<'_>, name: &str) -> bool {
    match e.get_inner_expression() {
        Expression::Identifier(id) => {
            id.name == name
                && id
                    .reference_id
                    .get()
                    .is_some_and(|r| sem.scoping().get_reference(r).symbol_id().is_none())
        }
        _ => false,
    }
}

fn is_fresh_builtin_new(sem: &Semantic<'_>, n: &NewExpression<'_>) -> bool {
    const BUILTINS: &[&str] = &[
        "Map",
        "Set",
        "WeakMap",
        "WeakSet",
        "Array",
        "ArrayBuffer",
        "SharedArrayBuffer",
        "DataView",
        "Int8Array",
        "Uint8Array",
        "Uint8ClampedArray",
        "Int16Array",
        "Uint16Array",
        "Int32Array",
        "Uint32Array",
        "Float32Array",
        "Float64Array",
        "BigInt64Array",
        "BigUint64Array",
        "Float16Array",
    ];
    BUILTINS
        .iter()
        .any(|g| is_unshadowed_global(sem, &n.callee, g))
}

fn is_object_create_null(sem: &Semantic<'_>, c: &CallExpression<'_>) -> bool {
    let Expression::StaticMemberExpression(m) = c.callee.get_inner_expression() else {
        return false;
    };
    m.property.name == "create"
        && is_unshadowed_global(sem, &m.object, "Object")
        && c.arguments.len() == 1
        && c.arguments[0]
            .as_expression()
            .is_some_and(|e| matches!(e.get_inner_expression(), Expression::NullLiteral(_)))
}

/// Whether `key_expr` is guaranteed to evaluate to a finite number (safe for
/// owned arrays without hitting `Array.prototype` string methods like `"map"`).
fn is_numeric_index_key(
    p: &Project<'_>,
    file: FileId,
    sem: &Semantic<'_>,
    key_expr: &Expression<'_>,
) -> bool {
    match key_expr.get_inner_expression() {
        Expression::NumericLiteral(n) => n.value.is_finite(),
        Expression::Identifier(id) => is_numeric_key_identifier(p, file, sem, id),
        _ => false,
    }
}

fn is_numeric_key_identifier(
    p: &Project<'_>,
    file: FileId,
    sem: &Semantic<'_>,
    id: &IdentifierReference<'_>,
) -> bool {
    let scoping = sem.scoping();
    let Some(symbol) = id
        .reference_id
        .get()
        .and_then(|r| scoping.get_reference(r).symbol_id())
    else {
        return false;
    };
    if scoping.symbol_redeclarations(symbol).len() > 1 {
        return false;
    }
    let decl = sem.symbol_declaration(symbol);
    let AstKind::VariableDeclarator(d) = decl.kind() else {
        return false;
    };
    if !matches!(d.id, BindingPattern::BindingIdentifier(_)) {
        return false;
    }
    if !scoping.symbol_is_mutated(symbol) {
        if let Some(init) = &d.init {
            return matches!(
                init.get_inner_expression(),
                Expression::NumericLiteral(n) if n.value.is_finite()
            );
        }
        let nodes = sem.nodes();
        let var_decl = nodes.parent_id(decl.id());
        let parent = nodes.parent_id(var_decl);
        if let AstKind::ForOfStatement(for_of) = nodes.kind(parent) {
            return is_safe_literal_array_kind(p, file, sem, &for_of.right, true);
        }
        return false;
    }
    is_numeric_loop_counter(sem, symbol, d)
}

/// Whether `key_expr` can never evaluate to `"__proto__"`, `"constructor"`,
/// `"prototype"`, or any `Object.prototype` property name.
fn is_safe_index_key(
    p: &Project<'_>,
    file: FileId,
    sem: &Semantic<'_>,
    key_expr: &Expression<'_>,
) -> bool {
    match key_expr.get_inner_expression() {
        Expression::NumericLiteral(n) => n.value.is_finite(),
        Expression::StringLiteral(s) => s.value.as_str().is_some_and(|k| !is_object_proto_key(k)),
        Expression::TemplateLiteral(t) if t.expressions.is_empty() && t.quasis.len() == 1 => t
            .quasis[0]
            .value
            .cooked
            .as_ref()
            .and_then(|s| s.as_str())
            .is_some_and(|k| !is_object_proto_key(k)),
        Expression::Identifier(id) => is_safe_key_identifier(p, file, sem, id),
        _ => false,
    }
}

fn is_safe_key_identifier(
    p: &Project<'_>,
    file: FileId,
    sem: &Semantic<'_>,
    id: &IdentifierReference<'_>,
) -> bool {
    let scoping = sem.scoping();
    let Some(symbol) = id
        .reference_id
        .get()
        .and_then(|r| scoping.get_reference(r).symbol_id())
    else {
        return false;
    };
    if scoping.symbol_redeclarations(symbol).len() > 1 {
        return false;
    }
    let decl = sem.symbol_declaration(symbol);
    let AstKind::VariableDeclarator(d) = decl.kind() else {
        return false;
    };
    if !matches!(d.id, BindingPattern::BindingIdentifier(_)) {
        return false;
    }
    if !scoping.symbol_is_mutated(symbol) {
        if let Some(init) = &d.init {
            return matches!(
                init.get_inner_expression(),
                Expression::NumericLiteral(n) if n.value.is_finite()
            ) || matches!(
                init.get_inner_expression(),
                Expression::StringLiteral(s) if s.value.as_str().is_some_and(|k| !is_object_proto_key(k))
            );
        }
        // `for (const k of ['GET', 'POST'])` (or `const methods = ['GET', 'POST']`)
        let nodes = sem.nodes();
        let var_decl = nodes.parent_id(decl.id());
        let parent = nodes.parent_id(var_decl);
        if let AstKind::ForOfStatement(for_of) = nodes.kind(parent) {
            return is_safe_literal_array_kind(p, file, sem, &for_of.right, false);
        }
        return false;
    }
    is_numeric_loop_counter(sem, symbol, d)
}

fn is_numeric_loop_counter(
    sem: &Semantic<'_>,
    symbol: SymbolId,
    d: &oxc_ast::ast::VariableDeclarator<'_>,
) -> bool {
    let Some(init) = &d.init else {
        return false;
    };
    if !matches!(init.get_inner_expression(), Expression::NumericLiteral(n) if n.value.is_finite())
    {
        return false;
    }
    let scoping = sem.scoping();
    let nodes = sem.nodes();
    scoping.get_resolved_references(symbol).all(|r| {
        if !r.is_write() {
            return true;
        }
        let node = r.node_id();
        let span = nodes.kind(node).span();
        let parent = nodes.parent_id(node);
        match nodes.kind(parent) {
            AstKind::UpdateExpression(_) => true,
            AstKind::AssignmentExpression(a) if a.left.span() == span => {
                matches!(
                    a.operator,
                    AssignmentOperator::Addition | AssignmentOperator::Subtraction
                ) && matches!(a.right.get_inner_expression(), Expression::NumericLiteral(n) if n.value.is_finite())
            }
            _ => false,
        }
    })
}

fn is_safe_literal_array_kind(
    p: &Project<'_>,
    file: FileId,
    sem: &Semantic<'_>,
    expr: &Expression<'_>,
    numeric_only: bool,
) -> bool {
    let check_arr = |a: &oxc_ast::ast::ArrayExpression<'_>| {
        a.elements.iter().all(|el| match el {
            oxc_ast::ast::ArrayExpressionElement::SpreadElement(_)
            | oxc_ast::ast::ArrayExpressionElement::Elision(_) => false,
            other => other
                .as_expression()
                .is_some_and(|e| match e.get_inner_expression() {
                    Expression::NumericLiteral(n) => n.value.is_finite(),
                    Expression::StringLiteral(s) if !numeric_only => {
                        s.value.as_str().is_some_and(|k| !is_object_proto_key(k))
                    }
                    _ => false,
                }),
        })
    };
    match expr.get_inner_expression() {
        Expression::ArrayExpression(a) => check_arr(a),
        Expression::Identifier(id) => {
            let scoping = sem.scoping();
            let Some(sym) = id
                .reference_id
                .get()
                .and_then(|r| scoping.get_reference(r).symbol_id())
            else {
                return false;
            };
            if scoping.symbol_is_mutated(sym)
                || scoping.symbol_redeclarations(sym).len() > 1
                || is_exported_symbol(p, file, sym)
            {
                return false;
            }
            let AstKind::VariableDeclarator(d) = sem.symbol_declaration(sym).kind() else {
                return false;
            };
            let Some(Expression::ArrayExpression(a)) =
                d.init.as_ref().map(Expression::get_inner_expression)
            else {
                return false;
            };
            if !check_arr(a) {
                return false;
            }
            // Ensure the array is never mutated or aliased.
            let nodes = sem.nodes();
            scoping.get_resolved_references(sym).all(|r| {
                if r.is_write() {
                    return false;
                }
                let (cur, par) = skip_transparent_up(sem, r.node_id());
                let cur_span = nodes.kind(cur).span();
                match nodes.kind(par) {
                    AstKind::ForOfStatement(f) => f.right.span() == cur_span,
                    AstKind::StaticMemberExpression(m) if m.object.span() == cur_span => {
                        matches!(m.property.name.as_str(), "length" | "includes")
                    }
                    _ => false,
                }
            })
        }
        _ => false,
    }
}

fn enclosing_callable(sem: &Semantic<'_>, node: NodeId) -> (NodeId, bool) {
    let nodes = sem.nodes();
    for anc in nodes.ancestors(node) {
        match anc.kind() {
            AstKind::Function(f) => return (anc.id(), f.generator),
            AstKind::ArrowFunctionExpression(_) | AstKind::Class(_) | AstKind::Program(_) => {
                return (anc.id(), false);
            }
            _ => {}
        }
    }
    (node, false)
}

fn skip_transparent_up(sem: &Semantic<'_>, mut cur: NodeId) -> (NodeId, NodeId) {
    let nodes = sem.nodes();
    loop {
        let parent = nodes.parent_id(cur);
        if parent == cur {
            return (cur, parent);
        }
        match nodes.kind(parent) {
            AstKind::ParenthesizedExpression(_)
            | AstKind::TSAsExpression(_)
            | AstKind::TSSatisfiesExpression(_)
            | AstKind::TSNonNullExpression(_)
            | AstKind::TSTypeAssertion(_)
            | AstKind::TSInstantiationExpression(_)
            | AstKind::ChainExpression(_) => cur = parent,
            _ => return (cur, parent),
        }
    }
}

fn is_read_only_use(sem: &Semantic<'_>, cur: NodeId, parent: NodeId, allow_spread: bool) -> bool {
    let nodes = sem.nodes();
    let cur_span = nodes.kind(cur).span();
    match nodes.kind(parent) {
        AstKind::UnaryExpression(u) => matches!(
            u.operator,
            UnaryOperator::LogicalNot | UnaryOperator::Typeof | UnaryOperator::Void
        ),
        AstKind::BinaryExpression(b) => matches!(
            b.operator,
            oxc_ast::ast::BinaryOperator::Equality
                | oxc_ast::ast::BinaryOperator::Inequality
                | oxc_ast::ast::BinaryOperator::StrictEquality
                | oxc_ast::ast::BinaryOperator::StrictInequality
                | oxc_ast::ast::BinaryOperator::In
        ),
        AstKind::IfStatement(s) => s.test.span() == cur_span,
        AstKind::ConditionalExpression(c) => c.test.span() == cur_span,
        AstKind::ExpressionStatement(_) => true,
        // Shallow spread `{ ...obj }` or `[...arr]` only copies top-level
        // slots into a new literal; safe only at remaining path depth 1
        // (never for depth >= 2 where a shared nested object could be mutated).
        AstKind::SpreadElement(_) if allow_spread => matches!(
            nodes.kind(nodes.parent_id(parent)),
            AstKind::ObjectExpression(_) | AstKind::ArrayExpression(_)
        ),
        _ => false,
    }
}

fn is_direct_return_use(sem: &Semantic<'_>, cur: NodeId, parent: NodeId) -> bool {
    let nodes = sem.nodes();
    let mut node = cur;
    let mut par = parent;
    for _ in 0..8 {
        let span = nodes.kind(node).span();
        match nodes.kind(par) {
            AstKind::ReturnStatement(r) => {
                return r.argument.as_ref().is_some_and(|a| a.span() == span);
            }
            AstKind::ObjectProperty(p) if p.value.span() == span => {
                let obj = nodes.parent_id(par);
                let (next_n, next_p) = skip_transparent_up(sem, obj);
                node = next_n;
                par = next_p;
            }
            AstKind::ArrayExpression(_) => {
                let (next_n, next_p) = skip_transparent_up(sem, par);
                node = next_n;
                par = next_p;
            }
            _ => return false,
        }
    }
    false
}

fn is_member_write_site(sem: &Semantic<'_>, cur: NodeId, parent: NodeId) -> bool {
    let nodes = sem.nodes();
    let span = nodes.kind(cur).span();
    match nodes.kind(parent) {
        AstKind::AssignmentExpression(a) => a.left.span() == span,
        AstKind::UpdateExpression(_)
        | AstKind::ArrayAssignmentTarget(_)
        | AstKind::ObjectAssignmentTarget(_)
        | AstKind::AssignmentTargetWithDefault(_)
        | AstKind::AssignmentTargetPropertyProperty(_)
        | AstKind::AssignmentTargetRest(_) => true,
        AstKind::UnaryExpression(u) => u.operator == UnaryOperator::Delete,
        AstKind::ForOfStatement(f) => f.left.span() == span,
        AstKind::ForInStatement(f) => f.left.span() == span,
        _ => false,
    }
}

/// Whether `e` is a plain primitive literal (never a function or callable).
fn is_plain_primitive_lit(e: &Expression<'_>) -> bool {
    matches!(
        e.get_inner_expression(),
        Expression::StringLiteral(_)
            | Expression::NumericLiteral(_)
            | Expression::BooleanLiteral(_)
            | Expression::NullLiteral(_)
            | Expression::BigIntLiteral(_)
            | Expression::RegExpLiteral(_)
            | Expression::TemplateLiteral(_)
    )
}

/// Whether `e` hands `this` (directly, through TS wrappers, or inside an
/// object/array/conditional/logical/sequence/spread expression, stopping at
/// member reads like `this.id`).
fn expr_hands_this(e: &Expression<'_>) -> bool {
    match e.get_inner_expression() {
        Expression::ThisExpression(_) => true,
        Expression::ObjectExpression(o) => o.properties.iter().any(|p| match p {
            ObjectPropertyKind::ObjectProperty(prop) => expr_hands_this(&prop.value),
            ObjectPropertyKind::SpreadProperty(s) => expr_hands_this(&s.argument),
            ObjectPropertyKind::MethodProperty(_) => false,
        }),
        Expression::ArrayExpression(a) => a.elements.iter().any(|el| match el {
            oxc_ast::ast::ArrayExpressionElement::SpreadElement(s) => expr_hands_this(&s.argument),
            oxc_ast::ast::ArrayExpressionElement::Elision(_) => false,
            other => other.as_expression().is_some_and(expr_hands_this),
        }),
        Expression::ConditionalExpression(c) => {
            expr_hands_this(&c.consequent) || expr_hands_this(&c.alternate)
        }
        Expression::LogicalExpression(l) => expr_hands_this(&l.left) || expr_hands_this(&l.right),
        Expression::SequenceExpression(s) => s.expressions.last().is_some_and(expr_hands_this),
        Expression::AssignmentExpression(a) => expr_hands_this(&a.right),
        Expression::AwaitExpression(a) => expr_hands_this(&a.argument),
        _ => false,
    }
}

/// Whether `this` is handed through any argument.
fn hands_this(args: &[Argument<'_>]) -> bool {
    args.iter().any(|a| match a {
        Argument::SpreadElement(s) => expr_hands_this(&s.argument),
        other => other.as_expression().is_some_and(expr_hands_this),
    })
}

/// `Reflect.<name>`, also through `globalThis.Reflect`.
fn is_reflect(m: &MemberExpression<'_>, name: &str) -> bool {
    let object = m.object().get_inner_expression();
    m.static_property_name().and_then(|n| n.as_str()) == Some(name)
        && (object.is_specific_id("Reflect")
            || object
                .as_member_expression()
                .and_then(|m| m.static_property_name())
                .and_then(|n| n.as_str())
                == Some("Reflect"))
}

/// `Object.assign`, `Object.defineProperty`, `Reflect.set` and the like:
/// writes whose property is data, into their first argument.
fn writer(m: &MemberExpression<'_>) -> bool {
    let Some(name) = m.static_property_name().and_then(|n| n.as_str()) else {
        return false;
    };
    let object = m.object().get_inner_expression();
    let is = |global: &str| {
        object.is_specific_id(global)
            || object
                .as_member_expression()
                .and_then(|m| m.static_property_name())
                .and_then(|n| n.as_str())
                == Some(global)
    };
    (is("Object")
        && matches!(
            name,
            "assign" | "defineProperty" | "defineProperties" | "setPrototypeOf"
        ))
        || (is("Reflect")
            && matches!(
                name,
                "set" | "defineProperty" | "deleteProperty" | "setPrototypeOf"
            ))
}
