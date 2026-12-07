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
//! - Writes into or hand-outs of `this` inside an **ordinary instance method**
//!   (`onModuleInit() { bus.subscribe(this.handle.bind(this)); }`,
//!   `register(this)`, `Object.assign(this, init)`, `this[k] = v`) are also
//!   scoped to that class's hierarchy (`this_any` / `this_fields`) when the
//!   whole-project audit proves the method cannot execute with a foreign `this`:
//!   the class and every possible subclass satisfy `class_always_returns_fresh_this`
//!   (no external/mixin heritage, no custom class/method/parameter decorators,
//!   no returning constructor), the method is never read as a value or
//!   destructured (outside safe self-binding `this.m.bind(this)`), and the
//!   project has no `eval`/`with`/`Function`, prototype manipulation, unguarded
//!   `Proxy`, dynamic computed reads/calls on non-plain targets, `thisArg`
//!   channels (`forEach(cb, thisArg)`), or foreign-`this` `.call`/`.apply`/
//!   `.bind`/`Reflect.apply` (#130).
//! - Writes with a **known static key** (`obj.prop = v`, `header[10] = 0`,
//!   `Object.assign(target, { extra })`, `Reflect.set(target, 'extra', v)`,
//!   `Object.defineProperty(target, 'extra', ...)`) record only that concrete
//!   property name (never `dynamic`) when the target is non-fresh and the key
//!   is not `__proto__`/`prototype`.
//! - Any other target, dynamic write, or ordinary-method `this` that fails the
//!   audit keeps the conservative project-wide rule (`props` / `dynamic` /
//!   `any_field`).

use std::collections::{HashMap, HashSet};

use oxc_ast::AstKind;
use oxc_ast::ast::{
    AccessorProperty, Argument, AssignmentExpression, AssignmentOperator, AssignmentTarget,
    AssignmentTargetProperty, BinaryExpression, BinaryOperator, BindingPattern, CallExpression,
    Class, ClassElement, ConditionalExpression, Expression, ForInStatement, ForOfStatement,
    ForStatementLeft, Function, IdentifierReference, IfStatement, MemberExpression,
    MethodDefinition, MethodDefinitionKind, NewExpression, ObjectAssignmentTarget,
    ObjectExpression, ObjectPattern, ObjectPropertyKind, Program, PropertyDefinition, PropertyKey,
    SimpleAssignmentTarget, Statement, StaticBlock, UnaryExpression, UnaryOperator,
    UpdateExpression, VariableDeclarationKind, WithStatement,
};
use oxc_ast_visit::{Visit, walk};
use oxc_semantic::{NodeId, ScopeFlags, Semantic, SymbolId};
use oxc_span::{GetSpan, Span};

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
    /// Whether any built-in prototype (`Object.prototype`, `Array.prototype`,
    /// `Promise.prototype`, `Number.prototype`, `Decimal.prototype`, etc.) or
    /// `__proto__` / `setPrototypeOf` was written anywhere in the project.
    pub builtin_proto_written: bool,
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
    /// Whether the whole-project global/reflection tamper audit tripped
    /// (`eval`/`Function`/`with`, `globalThis`/`Object`/`Reflect`/`Symbol`
    /// aliasing, `.constructor` escape, etc.).
    pub symbol_tampered: bool,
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
            for node in source.semantic.nodes().iter() {
                if let AstKind::Class(class) = node.kind() {
                    class_by_ptr
                        .insert(std::ptr::from_ref(class) as usize, ClassRef { file, class });
                }
            }
        }
        let symbol_tampered = symbol_global_may_be_tampered(p, &file_eval);
        set.symbol_tampered = symbol_tampered;
        for (file, source) in p.files.iter().enumerate() {
            collect_define_prop_keys(
                p,
                file,
                &source.semantic,
                source.program,
                symbol_tampered,
                &mut pre_define_keys,
                &mut pre_define_any,
            );
        }
        let mut this_any_ptrs: HashSet<usize> = HashSet::new();
        let mut this_field_ptrs: HashSet<(usize, String)> = HashSet::new();
        let mut relied_heritage_globals: HashSet<&'static str> = HashSet::new();
        let (classes_with_unsafe_subclass, unsafe_dynamic_heritage) =
            collect_unsafe_subclasses(p, &file_eval, &mut relied_heritage_globals);
        let project_unsafe_eval = file_eval.iter().any(|&e| e);
        let mut audit = OrdinaryThisAudit {
            global_unsafe: project_unsafe_eval || unsafe_dynamic_heritage,
            relied_global_props: relied_heritage_globals,
            ..Default::default()
        };
        let mut method_doubts: Vec<MethodThisDoubt> = Vec::new();
        let mut method_field_writes: Vec<MethodThisFieldWrite> = Vec::new();
        for (file, source) in p.files.iter().enumerate() {
            let mut finder = Finder {
                p,
                file,
                set: &mut set,
                sem: &source.semantic,
                file_eval: &file_eval,
                symbol_tampered,
                pre_define_keys: &pre_define_keys,
                pre_define_any,
                class_by_ptr: &class_by_ptr,
                classes_with_unsafe_subclass: &classes_with_unsafe_subclass,
                class: None,
                ordinary_class: None,
                ambient_client_class: None,
                in_ambient_ctor: None,
                this_at: None,
                this_in_class_method: false,
                in_static_init: false,
                constructor: 0,
                class_method: 0,
                ordinary_method_entry: None,
                method_this: None,
                classes: &mut this_any_ptrs,
                class_fields: &mut this_field_ptrs,
                audit: &mut audit,
                method_doubts: &mut method_doubts,
                method_field_writes: &mut method_field_writes,
                direct_callee_spans: HashSet::new(),
                safe_member_spans: HashSet::new(),
                safe_ident_spans: HashSet::new(),
                write_lhs_spans: HashSet::new(),
                read_only_member_spans: HashSet::new(),
                non_callable_rhs: false,
            };
            finder.visit_program(source.program);
        }
        let h1_invalidated = audit.h1_methods.iter().any(|(cls_ptr, m_name)| {
            set.props.contains(m_name)
                || set.fields.contains(m_name)
                || set.accessors.contains(m_name)
                || set.dynamic_accessor
                || this_field_ptrs.iter().any(|(_, f)| f == m_name)
                || method_field_writes.iter().any(|fw| &fw.prop == m_name)
                || class_hierarchy_has_non_method_member(
                    p,
                    &file_eval,
                    &class_by_ptr,
                    *cls_ptr,
                    m_name,
                )
        });
        let h2_invalidated = audit.used_safe_proxy
            && (audit.has_object_values_entries
                || audit.has_object_spread
                || audit.has_for_in
                || audit.has_non_this_object_assign
                || set.props.contains("constructor")
                || set.fields.contains("constructor"));
        let called_written_method = audit
            .called_methods
            .iter()
            .any(|m| audit.callable_written_props.contains(m));
        let global_unsafe = audit.global_unsafe
            || h1_invalidated
            || h2_invalidated
            || called_written_method
            || (audit.used_safe_bind && set.props.contains("bind"))
            || (audit.used_safe_call_apply
                && (set.props.contains("call") || set.props.contains("apply")))
            || (audit.used_constructor_name
                && (set.accessors.contains("name")
                    || set.accessors.contains("constructor")
                    || set.dynamic_accessor))
            || audit
                .relied_global_props
                .iter()
                .any(|k| set.props.contains(*k));
        for d in method_doubts {
            let safe = !global_unsafe && !audit.extracted_methods.contains(&d.method_name);
            if safe {
                this_any_ptrs.insert(d.class_ptr);
            } else {
                match d.doubt {
                    Doubt::Write => set.dynamic = true,
                    Doubt::Handed => set.any_field = true,
                }
            }
        }
        for fw in method_field_writes {
            let safe = !global_unsafe && !audit.extracted_methods.contains(&fw.method_name);
            if safe {
                this_field_ptrs.insert((fw.class_ptr, fw.prop));
            } else {
                set.fields.insert(fw.prop.clone());
                set.props.insert(fw.prop);
            }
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

    /// Whether a built-in prototype/global property `prop` may have been
    /// monkey-patched (explicit static write to `prop`, any built-in prototype
    /// write, or an accessor on `prop`), ignoring unrelated `writes.dynamic`
    /// and custom-class `.prototype = Object.create(...)` patterns (H2).
    pub fn writes_builtin(&self, prop: &str) -> bool {
        self.builtin_proto_written
            || self.props.contains(prop)
            || self.accessors.contains(prop)
            || self.dynamic_accessor
    }

    /// Whether a concrete static write, field write, or accessor targets `prop`
    /// (or any dynamic accessor exists), ignoring unrelated `writes.dynamic`.
    pub fn writes_prop_or_accessor_static(&self, prop: &str) -> bool {
        self.props.contains(prop)
            || self.fields.contains(prop)
            || self.accessors.contains(prop)
            || self.dynamic_accessor
    }

    /// Whether a concrete static write or field write targets `prop` (or any
    /// dynamic accessor exists), without rejecting an own static getter
    /// declaration with that name.
    pub fn writes_prop_or_field_static(&self, prop: &str) -> bool {
        self.props.contains(prop) || self.fields.contains(prop) || self.dynamic_accessor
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

/// Pending dynamic write or hand-out of `this` inside an eligible ordinary method (#130).
struct MethodThisDoubt {
    class_ptr: usize,
    method_name: String,
    doubt: Doubt,
}

/// Pending static field write on `this` inside an eligible ordinary method (#130).
struct MethodThisFieldWrite {
    class_ptr: usize,
    method_name: String,
    prop: String,
}

/// Whole-project soundness audit for ordinary-method `this` scoping (#130).
#[derive(Default)]
struct OrdinaryThisAudit {
    /// Set when any project-wide channel can invoke an ordinary method with a
    /// foreign `this` (or extract arbitrary methods dynamically).
    global_unsafe: bool,
    /// Specific method names read as values or destructured anywhere in the
    /// project (outside safe self-binding `this.m.bind(this)` and read-only
    /// tests on non-class targets).
    extracted_methods: HashSet<String>,
    /// Whether any `.bind` call was approved as safe (H1/H2); invalidated if
    /// any code writes a `bind` property on a non-fresh object.
    used_safe_bind: bool,
    /// Whether any `.call`/`.apply` call was approved as safe (H1/H3);
    /// invalidated if any code writes `call`/`apply` on a non-fresh object.
    used_safe_call_apply: bool,
    /// Whether `this.constructor.name` was exempted; invalidated if any
    /// accessor named `name` (or dynamic accessor) exists.
    used_constructor_name: bool,
    /// Writable global / built-in factory property names relied on by
    /// `is_non_class_read_target` or `resolve_heritage_class`; invalidated if
    /// `set.props` contains any of them (#130 R1 F7, F10).
    relied_global_props: HashSet<&'static str>,
    /// `(class_ptr, method_name)` pairs (including `#private` methods) approved
    /// under H1; invalidated if written anywhere, an accessor, or shadowed by a
    /// non-method/param-property/getter in the class hierarchy (#130 R1 F8, R2 F4).
    h1_methods: Vec<(usize, String)>,
    /// Whether an H2 `is_safe_self_bind_proxy` was approved; collapsed to
    /// `global_unsafe` if own-key enumeration/spread/non-`this` `Object.assign`
    /// or `constructor` writes exist in the project (#130 R2 F2).
    used_safe_proxy: bool,
    has_object_values_entries: bool,
    has_object_spread: bool,
    has_for_in: bool,
    has_non_this_object_assign: bool,
    /// Static method names called as direct callees (`obj.m(...)`); if any of
    /// these names is also written anywhere with a potentially callable value,
    /// an arbitrary callback could be installed and invoked with `this === obj`
    /// (#130 R2 F9).
    called_methods: HashSet<String>,
    /// Property names written on non-fresh objects or `this` whose RHS is not
    /// provably non-callable (excludes primitive/plain-object/array literals
    /// like `this.object = 'transaction'`).
    callable_written_props: HashSet<String>,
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
    /// Whether `Symbol`, `Symbol.for`, `Object.defineProperty`, or
    /// `Reflect.defineProperty` may be mutated or shadowed via `eval`/`with`.
    symbol_tampered: bool,
    /// Property names targeted anywhere in the project by `defineProperty`
    /// (which can install a getter/setter on an aliased `Object.prototype`).
    pre_define_keys: &'s HashSet<String>,
    /// Whether any file has a dynamic `defineProperty`, `defineProperties`,
    /// `__defineGetter__`, `__defineSetter__`, or `setPrototypeOf`.
    pre_define_any: bool,
    /// Map from `Class` AST pointer to `ClassRef` across all project files.
    class_by_ptr: &'s HashMap<usize, ClassRef<'a>>,
    /// Project classes that have a direct or transitive unsafe subclass
    /// (returning constructor, custom decorator, etc.).
    classes_with_unsafe_subclass: &'s HashSet<usize>,
    /// The class being walked, when it extends nothing (or a safe plain class).
    class: Option<usize>,
    /// The class being walked, when eligible for ordinary-method `this` scoping.
    ordinary_class: Option<usize>,
    /// The class being walked, when it is a configured `[transactions] ambient`
    /// client subclass whose constructor may return a read-only `new Proxy(this, { get })`.
    ambient_client_class: Option<usize>,
    /// Non-`None` while walking the constructor body of `ambient_client_class`.
    in_ambient_ctor: Option<usize>,
    /// The class `this` is the instance being built of (or the class
    /// itself, in a static block) where the walk is; `None` anywhere else.
    this_at: Option<usize>,
    /// Whether `this` is bound to a class method, constructor, field
    /// initializer, or static block (rather than a standalone function).
    this_in_class_method: bool,
    /// Whether we are walking a `static` field/accessor initializer or `static {}`
    /// block (where `this` is the constructor function, not an instance; #130 R2 F4).
    in_static_init: bool,
    /// The function of the constructor being walked.
    constructor: usize,
    /// The function of any `MethodDefinition` currently being entered.
    class_method: usize,
    /// `(class_ptr, method_name)` for an eligible ordinary method currently
    /// being entered by `visit_method_definition`.
    ordinary_method_entry: Option<(usize, String)>,
    /// `(class_ptr, method_name)` when walking an eligible ordinary method
    /// (or an arrow function lexically inside it).
    method_this: Option<(usize, String)>,
    /// The classes `this_any` is made of, by address.
    classes: &'w mut HashSet<usize>,
    /// Per-class static field writes `(class_ptr, field)`.
    class_fields: &'w mut HashSet<(usize, String)>,
    /// Project-wide audit state for ordinary-method `this` scoping.
    audit: &'w mut OrdinaryThisAudit,
    /// Pending ordinary-method dynamic writes / hand-outs of `this`.
    method_doubts: &'w mut Vec<MethodThisDoubt>,
    /// Pending ordinary-method static field writes on `this`.
    method_field_writes: &'w mut Vec<MethodThisFieldWrite>,
    /// Member expressions in the current file that are direct callees of a `CallExpression`.
    direct_callee_spans: HashSet<Span>,
    /// Member expressions in the current file approved under H1/H2/H3.
    safe_member_spans: HashSet<Span>,
    /// Unshadowed global identifier references (`Reflect`, `Proxy`, `Object`,
    /// `JSON`, `Array`) appearing directly in an audited safe position (#130 R1 F3).
    safe_ident_spans: HashSet<Span>,
    /// Member expressions in the current file that are pure write LHS / delete / numeric compound targets.
    write_lhs_spans: HashSet<Span>,
    /// Member expressions in the current file used only in read-only tests (`!x`, `typeof x`, `if (x)`, `===`).
    read_only_member_spans: HashSet<Span>,
    /// True while visiting the LHS of a simple `=` assignment whose RHS is
    /// provably non-callable (primitive, plain object, or array literal).
    non_callable_rhs: bool,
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
                TargetKind::Any => {
                    self.set.dynamic = true;
                }
            },
        }
    }

    /// Record a write to a known static property name `prop` on `target`.
    fn static_property_of(&mut self, target: &Expression<'_>, prop: String) {
        if matches!(target.get_inner_expression(), Expression::ThisExpression(_)) {
            if is_proto_write_key(&prop) {
                // Never scope `__proto__` / `prototype` writes on `this` in
                // ordinary methods: prototype mutation can affect unrelated objects.
                self.set.builtin_proto_written = true;
                if let Some(class) = self.this_at {
                    self.classes.insert(class);
                } else {
                    self.set.dynamic = true;
                    self.set.any_field = true;
                    self.audit.global_unsafe = true;
                }
            } else if let Some(class) = self.this_at {
                if !self.non_callable_rhs {
                    self.audit.callable_written_props.insert(prop.clone());
                }
                self.class_fields.insert((class, prop));
            } else if let Some((class, ref method_name)) = self.method_this {
                if !self.non_callable_rhs {
                    self.audit.callable_written_props.insert(prop.clone());
                }
                self.method_field_writes.push(MethodThisFieldWrite {
                    class_ptr: class,
                    method_name: method_name.clone(),
                    prop,
                });
            } else if self.this_in_class_method {
                if !self.non_callable_rhs {
                    self.audit.callable_written_props.insert(prop.clone());
                }
                self.set.fields.insert(prop);
            } else {
                // Standalone function (`function f(this: any) { this.x = 1; }`):
                // `this` may be any row, input, or instance.
                if !self.non_callable_rhs {
                    self.audit.callable_written_props.insert(prop.clone());
                }
                self.set.fields.insert(prop.clone());
                self.set.props.insert(prop);
            }
            return;
        }
        if is_proto_write_key(&prop) || is_prototype_object_target(target) {
            if is_builtin_proto_mutation(target, &prop) {
                self.set.builtin_proto_written = true;
            }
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
                if !self.non_callable_rhs {
                    self.audit.callable_written_props.insert(prop.clone());
                }
                self.class_fields.insert((class, prop));
            }
            TargetKind::Any => {
                if !self.non_callable_rhs {
                    self.audit.callable_written_props.insert(prop.clone());
                }
                self.set.props.insert(prop);
            }
        }
    }

    /// `this` may get any field written; outside a class, any property of
    /// anything when written so.
    fn this_in_doubt(&mut self, doubt: Doubt) {
        if let Some(class) = self.this_at {
            self.classes.insert(class);
        } else if let Some((class, ref method_name)) = self.method_this {
            self.method_doubts.push(MethodThisDoubt {
                class_ptr: class,
                method_name: method_name.clone(),
                doubt,
            });
        } else {
            match doubt {
                Doubt::Write => self.set.dynamic = true,
                Doubt::Handed => self.set.any_field = true,
            }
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
                    if static_key_name(&c.expression).is_some() {
                        // Static literal computed write on `this` in an ordinary method
                        // (e.g. `(this as Record<string, unknown>)['status'] = 'PAID'`):
                        // keep conservative (#65 R1 F11).
                        self.set.dynamic = true;
                    } else {
                        self.this_in_doubt(Doubt::Write);
                    }
                } else if let Some(prop) =
                    static_key_name_with_sem(self.sem, self.file_eval[self.file], &c.expression)
                {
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
                    } else if let Some((class, ref method_name)) = self.method_this {
                        self.method_field_writes.push(MethodThisFieldWrite {
                            class_ptr: class,
                            method_name: method_name.clone(),
                            prop: field,
                        });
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
            Expression::ArrayExpression(_)
            | Expression::ArrowFunctionExpression(_)
            | Expression::FunctionExpression(_) => TargetKind::FreshPlain,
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
        // `structuredClone(...)` allocates a fresh deep clone with no shared
        // references to existing DB rows, inputs, or class instances.
        if !self.symbol_tampered
            && c.arguments.len() == 1
            && !matches!(c.arguments[0], Argument::SpreadElement(_))
            && is_unshadowed_global(self.sem, callee, "structuredClone")
        {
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
        let decl_node = self.sem.symbol_declaration(symbol);
        match decl_node.kind() {
            // Parameter of a non-exported same-file function whose every call
            // site passes a `FreshPlain` argument at this position, or an
            // object-rest destructuring parameter (`function f({ a, ...rest })`).
            AstKind::FormalParameter(fp) if !scoping.symbol_is_mutated(symbol) => {
                if is_object_pattern_rest_binding(&fp.pattern, symbol)
                    || self.is_fresh_plain_local_fn_param(decl_node.id(), depth)
                {
                    return TargetKind::FreshPlain;
                }
                return TargetKind::Any;
            }
            _ => {}
        }
        let AstKind::VariableDeclarator(d) = decl_node.kind() else {
            return TargetKind::Any;
        };
        // `const { a, ...rest } = obj`: object-rest destructuring always
        // allocates a brand-new ordinary object (`CopyDataProperties`).
        if !scoping.symbol_is_mutated(symbol) && is_object_pattern_rest_binding(&d.id, symbol) {
            return TargetKind::FreshPlain;
        }
        if !matches!(d.id, BindingPattern::BindingIdentifier(_)) {
            return TargetKind::Any;
        }
        if !scoping.symbol_is_mutated(symbol) {
            return d
                .init
                .as_ref()
                .map_or(TargetKind::Any, |i| self.classify_target(i, depth + 1));
        }
        // A non-exported reassigned `let` binding is still `FreshPlain` if its
        // initializer (when present) and every write to it are `=` / `??=`
        // assignments of `FreshPlain` or `null`/`undefined` (writing onto
        // `null`/`undefined` throws `TypeError` and mutates nothing).
        if is_exported_symbol(self.p, self.file, symbol) {
            return TargetKind::Any;
        }
        let is_fresh_or_nullish = |e: &Expression<'_>| {
            self.classify_target(e, depth + 1) == TargetKind::FreshPlain
                || is_null_or_undefined_expr(self.sem, e)
        };
        if let Some(init) = &d.init
            && !is_fresh_or_nullish(init)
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
            if !matches!(
                a.operator,
                AssignmentOperator::Assign | AssignmentOperator::LogicalNullish
            ) || a.left.span() != span
                || !is_fresh_or_nullish(&a.right)
            {
                return TargetKind::Any;
            }
        }
        TargetKind::FreshPlain
    }

    /// Whether `param_node` is a formal parameter of a non-exported, unmutated
    /// same-file `Function` declaration whose every reference is a direct call
    /// passing a `FreshPlain` argument at this parameter's position (e.g.
    /// `fillBuffer(buf: Buffer, ...)` called only with fresh `Buffer`s).
    fn is_fresh_plain_local_fn_param(&self, param_node: NodeId, depth: u32) -> bool {
        if self.file_eval[self.file] || depth > 4 {
            return false;
        }
        let nodes = self.sem.nodes();
        let params_id = nodes.parent_id(param_node);
        let AstKind::FormalParameters(params) = nodes.kind(params_id) else {
            return false;
        };
        let param_span = nodes.kind(param_node).span();
        let Some(param_idx) = params.items.iter().position(|p| p.span == param_span) else {
            return false;
        };
        if params.items[param_idx].initializer.is_some() {
            return false;
        }
        let fn_id = nodes.parent_id(params_id);
        let AstKind::Function(f) = nodes.kind(fn_id) else {
            return false;
        };
        let Some(fn_sym) = f.id.as_ref().and_then(|id| id.symbol_id.get()) else {
            return false;
        };
        let scoping = self.sem.scoping();
        if scoping.symbol_is_mutated(fn_sym)
            || scoping.symbol_redeclarations(fn_sym).len() > 1
            || is_exported_symbol(self.p, self.file, fn_sym)
        {
            return false;
        }
        let mut saw_call = false;
        for r in scoping.get_resolved_references(fn_sym) {
            if !r.is_value() {
                continue;
            }
            let (cur, parent) = skip_transparent_up(self.sem, r.node_id());
            let cur_span = nodes.kind(cur).span();
            let AstKind::CallExpression(call) = nodes.kind(parent) else {
                return false;
            };
            if call.callee.span() != cur_span
                || call
                    .arguments
                    .iter()
                    .any(|a| matches!(a, Argument::SpreadElement(_)))
            {
                return false;
            }
            let Some(arg) = call
                .arguments
                .get(param_idx)
                .and_then(Argument::as_expression)
            else {
                return false;
            };
            if self.classify_target(arg, depth + 1) != TargetKind::FreshPlain {
                return false;
            }
            saw_call = true;
        }
        saw_call
    }

    /// Whether `param_node` is a formal parameter of a `private` class method
    /// whose every `this.<method>(...)` call in the enclosing class passes an
    /// owned object with `path` holding a `FreshPlain` slot, and no reference to
    /// `param_sym` inside the method overwrites or escapes `path`.
    fn is_owned_private_method_param_member(
        &self,
        param_node: NodeId,
        param_sym: SymbolId,
        path: &[String],
        depth: u32,
    ) -> bool {
        if depth > 6 {
            return false;
        }
        let nodes = self.sem.nodes();
        let params_id = nodes.parent_id(param_node);
        let AstKind::FormalParameters(params) = nodes.kind(params_id) else {
            return false;
        };
        let param_span = nodes.kind(param_node).span();
        let Some(param_idx) = params.items.iter().position(|p| p.span == param_span) else {
            return false;
        };
        if params.items[param_idx].initializer.is_some() {
            return false;
        }
        let fn_id = nodes.parent_id(params_id);
        let method_id = nodes.parent_id(fn_id);
        let AstKind::MethodDefinition(m) = nodes.kind(method_id) else {
            return false;
        };
        if m.r#static
            || m.kind != MethodDefinitionKind::Method
            || m.accessibility != Some(oxc_ast::ast::TSAccessibility::Private)
        {
            return false;
        }
        let Some(method_name) = m.key.static_name() else {
            return false;
        };
        let Some(method_name) = method_name.as_str() else {
            return false;
        };
        let body_id = nodes.parent_id(method_id);
        let class_id = nodes.parent_id(body_id);
        let AstKind::Class(cls) = nodes.kind(class_id) else {
            return false;
        };
        // First ensure `param_sym` itself is never mutated/escaped inside the method.
        let scoping = self.sem.scoping();
        if !scoping.get_resolved_references(param_sym).all(|r| {
            !r.is_write() && self.check_owned_static_ref(r.node_id(), path, false, depth + 1)
        }) {
            return false;
        }
        let Some((last, prefix)) = path.split_last() else {
            return false;
        };
        if !prefix.is_empty() {
            return false;
        }
        // Check that `method_name` is never referenced outside direct `this.<method>(...)`
        // calls inside `cls` (and never read on any non-`this` object anywhere in the file),
        // and that every call passes an argument whose `last` slot is owned `FreshPlain`.
        struct PrivateCallFinder<'f, 'p, 'a, 's, 'w> {
            finder: &'f Finder<'p, 'a, 's, 'w>,
            method_name: &'f str,
            last_prop: &'f str,
            class_span: Span,
            arg_idx: usize,
            depth: u32,
            call_count: usize,
            member_count: usize,
            unsafe_ref: bool,
        }
        impl<'a> Visit<'a> for PrivateCallFinder<'_, '_, 'a, '_, '_> {
            fn visit_static_member_expression(
                &mut self,
                it: &oxc_ast::ast::StaticMemberExpression<'a>,
            ) {
                if it.property.name == self.method_name {
                    if !self.class_span.contains_inclusive(it.span)
                        || !matches!(
                            it.object.get_inner_expression(),
                            Expression::ThisExpression(_)
                        )
                    {
                        self.unsafe_ref = true;
                        return;
                    }
                    self.member_count += 1;
                }
                walk::walk_static_member_expression(self, it);
            }
            fn visit_call_expression(&mut self, it: &CallExpression<'a>) {
                if let Expression::StaticMemberExpression(m) = it.callee.get_inner_expression()
                    && m.property.name == self.method_name
                    && self.class_span.contains_inclusive(m.span)
                    && matches!(
                        m.object.get_inner_expression(),
                        Expression::ThisExpression(_)
                    )
                {
                    if it
                        .arguments
                        .iter()
                        .any(|a| matches!(a, Argument::SpreadElement(_)))
                    {
                        self.unsafe_ref = true;
                        return;
                    }
                    let ok = it
                        .arguments
                        .get(self.arg_idx)
                        .and_then(Argument::as_expression)
                        .is_some_and(|arg_expr| {
                            self.finder.is_owned_static_member(
                                arg_expr,
                                self.last_prop,
                                self.depth + 1,
                            )
                        });
                    if !ok {
                        self.unsafe_ref = true;
                        return;
                    }
                    self.call_count += 1;
                }
                walk::walk_call_expression(self, it);
            }
        }
        let mut cf = PrivateCallFinder {
            finder: self,
            method_name,
            last_prop: last,
            class_span: cls.span,
            arg_idx: param_idx,
            depth,
            call_count: 0,
            member_count: 0,
            unsafe_ref: false,
        };
        cf.visit_program(self.p.files[self.file].program);
        !cf.unsafe_ref && cf.call_count > 0 && cf.member_count == cf.call_count
    }

    fn private_method_keeps_param_path_owned(
        &self,
        call_arg_node: NodeId,
        method_name: &str,
        arg_idx: usize,
        path: &[String],
        depth: u32,
    ) -> bool {
        let nodes = self.sem.nodes();
        let Some(cls) = nodes.ancestors(call_arg_node).find_map(|a| match a.kind() {
            AstKind::Class(c) => Some(c),
            _ => None,
        }) else {
            return false;
        };
        let Some(m) = cls.body.body.iter().find_map(|el| match el {
            ClassElement::MethodDefinition(m)
                if !m.r#static
                    && m.kind == MethodDefinitionKind::Method
                    && m.accessibility == Some(oxc_ast::ast::TSAccessibility::Private)
                    && m.key
                        .static_name()
                        .is_some_and(|n| n.as_str() == Some(method_name)) =>
            {
                Some(m)
            }
            _ => None,
        }) else {
            return false;
        };
        let Some(param) = m.value.params.items.get(arg_idx) else {
            return false;
        };
        if param.initializer.is_some() {
            return false;
        }
        let Some(p_sym) = param
            .pattern
            .get_binding_identifier()
            .and_then(|id| id.symbol_id.get())
        else {
            return false;
        };
        let scoping = self.sem.scoping();
        if scoping.symbol_is_mutated(p_sym) || scoping.symbol_redeclarations(p_sym).len() > 1 {
            return false;
        }
        scoping.get_resolved_references(p_sym).all(|r| {
            !r.is_write() && self.check_owned_static_ref(r.node_id(), path, false, depth + 1)
        })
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
        if matches!(decl_node.kind(), AstKind::FormalParameter(_)) {
            return self.is_owned_private_method_param_member(decl_node.id(), symbol, &path, depth);
        }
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
        // Passing an owned object into a `private` method on `this` (`this.applyUpdate(state, ...)`)
        // keeps `path` owned if that private method's parameter never overwrites/escapes `path`.
        if depth < 6
            && let AstKind::CallExpression(call) = nodes.kind(parent)
            && !call
                .arguments
                .iter()
                .any(|a| matches!(a, Argument::SpreadElement(_)))
            && let Expression::StaticMemberExpression(callee_m) = call.callee.get_inner_expression()
            && matches!(
                callee_m.object.get_inner_expression(),
                Expression::ThisExpression(_)
            )
            && let Some(arg_idx) = call.arguments.iter().position(|a| {
                a.as_expression()
                    .is_some_and(|e| e.span() == nodes.kind(cur).span())
            })
            && self.private_method_keeps_param_path_owned(
                ref_node,
                callee_m.property.name.as_str(),
                arg_idx,
                path,
                depth + 1,
            )
        {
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
            Expression::CallExpression(c)
                if !self.symbol_tampered
                    && c.arguments.len() == 1
                    && !matches!(c.arguments[0], Argument::SpreadElement(_))
                    && is_unshadowed_global(self.sem, &c.callee, "structuredClone") =>
            {
                (false, false)
            }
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
            if !is_numeric_index_key(self.p, self.file, self.sem, self.symbol_tampered, key_expr) {
                return false;
            }
        } else if !null_proto
            && !is_safe_index_key(self.p, self.file, self.sem, self.symbol_tampered, key_expr)
        {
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
                    if !is_numeric_index_key(
                        self.p,
                        self.file,
                        self.sem,
                        self.symbol_tampered,
                        &m.expression,
                    ) {
                        return false;
                    }
                } else if !null_proto {
                    if !is_safe_index_key(
                        self.p,
                        self.file,
                        self.sem,
                        self.symbol_tampered,
                        &m.expression,
                    ) {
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

    /// Whether `e` is provably a proto-safe plain literal/const table or
    /// `process.env` that cannot be a class instance or prototype (#130 R2 F1/F3/F5/F6).
    /// Only used for static non-dangerous member reads and immediate non-escaping
    /// `.includes(...)` / `(m[k] ??= []).push(...)` lookups.
    fn is_non_class_static_read_target(&mut self, e: &Expression<'_>) -> bool {
        match e.get_inner_expression() {
            Expression::ObjectExpression(o) => !obj_has_proto_key(o),
            Expression::ArrayExpression(_) => true,
            Expression::StaticMemberExpression(s) => {
                if s.property.name == "env" && is_unshadowed_global(self.sem, &s.object, "process")
                {
                    self.audit.relied_global_props.insert("process");
                    self.audit.relied_global_props.insert("env");
                    return true;
                }
                false
            }
            Expression::Identifier(id) => {
                if self.file_eval[self.file] {
                    return false;
                }
                let Some(sym) = id
                    .reference_id
                    .get()
                    .and_then(|r| self.sem.scoping().get_reference(r).symbol_id())
                else {
                    return false;
                };
                resolve_const_plain_object(
                    self.p,
                    self.file_eval,
                    self.file,
                    sym,
                    &mut self.audit.relied_global_props,
                    0,
                )
            }
            _ => false,
        }
    }

    /// Whether `e` is an unescaped, proto-safe local `const` initialized to
    /// `Object.create(null)` (which has a `null` prototype — no `constructor`,
    /// `__lookupGetter__`, or `forEach`).
    fn is_proto_safe_null_proto_ident(&mut self, e: &Expression<'_>) -> bool {
        if self.file_eval[self.file] {
            return false;
        }
        let Expression::Identifier(id) = e.get_inner_expression() else {
            return false;
        };
        let scoping = self.sem.scoping();
        let Some(sym) = id
            .reference_id
            .get()
            .and_then(|r| scoping.get_reference(r).symbol_id())
        else {
            return false;
        };
        if scoping.symbol_is_mutated(sym) || scoping.symbol_redeclarations(sym).len() > 1 {
            return false;
        }
        let AstKind::VariableDeclarator(d) = self.sem.symbol_declaration(sym).kind() else {
            return false;
        };
        let Some(Expression::CallExpression(c)) =
            d.init.as_ref().map(Expression::get_inner_expression)
        else {
            return false;
        };
        if !is_object_create_null(self.sem, c) {
            return false;
        }
        if !sym_is_proto_safe(
            self.p,
            self.file,
            self.sem,
            sym,
            true,
            &mut self.audit.relied_global_props,
        ) {
            return false;
        }
        self.audit.relied_global_props.insert("Object");
        self.audit.relied_global_props.insert("create");
        true
    }

    /// Whether a dynamic computed read `c` (`table[k]`) is immediately consumed
    /// by a non-escaping `.includes(...)` or `(groups[k] ??= []).push(...)` call
    /// on a provably proto-safe plain lookup table (#130 R2 F3).
    fn is_safe_immediate_computed_read(
        &mut self,
        c: &oxc_ast::ast::ComputedMemberExpression<'_>,
    ) -> bool {
        if !self.is_non_class_static_read_target(&c.object) {
            return false;
        }
        let nodes = self.sem.nodes();
        let Some(c_node) = nodes.iter().find(
            |n| matches!(n.kind(), AstKind::ComputedMemberExpression(cm) if cm.span == c.span),
        ) else {
            return false;
        };
        let (cur, par) = skip_transparent_up(self.sem, c_node.id());
        let cur_span = nodes.kind(cur).span();
        match nodes.kind(par) {
            AstKind::StaticMemberExpression(m)
                if m.object.span() == cur_span && m.property.name == "includes" =>
            {
                let (m_cur, m_par) = skip_transparent_up(self.sem, par);
                if matches!(
                    nodes.kind(m_par),
                    AstKind::CallExpression(call) if call.callee.span() == nodes.kind(m_cur).span()
                ) {
                    self.audit.relied_global_props.insert("includes");
                    return true;
                }
                false
            }
            AstKind::AssignmentExpression(a)
                if a.operator == AssignmentOperator::LogicalNullish
                    && a.left.span() == cur_span
                    && matches!(
                        a.right.get_inner_expression(),
                        Expression::ArrayExpression(_)
                    ) =>
            {
                let (a_cur, a_par) = skip_transparent_up(self.sem, par);
                if let AstKind::StaticMemberExpression(m) = nodes.kind(a_par)
                    && m.object.span() == nodes.kind(a_cur).span()
                    && m.property.name == "push"
                {
                    let (m_cur, m_par) = skip_transparent_up(self.sem, a_par);
                    if matches!(
                        nodes.kind(m_par),
                        AstKind::CallExpression(call) if call.callee.span() == nodes.kind(m_cur).span()
                    ) {
                        self.audit.relied_global_props.insert("push");
                        return true;
                    }
                }
                false
            }
            _ => false,
        }
    }

    fn mark_read_only_expr(&mut self, e: &Expression<'_>) {
        if let Some(m) = e.get_inner_expression().as_member_expression() {
            self.read_only_member_spans.insert(m.span());
        }
    }

    fn mark_simple_write_lhs(&mut self, t: &SimpleAssignmentTarget<'_>) {
        let member = match t {
            SimpleAssignmentTarget::TSAsExpression(e) => {
                e.expression.get_inner_expression().as_member_expression()
            }
            SimpleAssignmentTarget::TSSatisfiesExpression(e) => {
                e.expression.get_inner_expression().as_member_expression()
            }
            SimpleAssignmentTarget::TSNonNullExpression(e) => {
                e.expression.get_inner_expression().as_member_expression()
            }
            SimpleAssignmentTarget::TSTypeAssertion(e) => {
                e.expression.get_inner_expression().as_member_expression()
            }
            other => other.as_member_expression(),
        };
        if let Some(m) = member {
            self.write_lhs_spans.insert(m.span());
        }
    }

    fn mark_safe_global_ident(&mut self, e: &Expression<'_>) {
        if let Expression::Identifier(id) = e.get_inner_expression() {
            self.safe_ident_spans.insert(id.span);
        }
    }

    /// Audit a `CallExpression` for channels that can invoke an ordinary class
    /// method with a foreign `this` or extract methods reflectively (#130).
    fn audit_call_for_ordinary_this(&mut self, it: &CallExpression<'_>) {
        let callee = it.callee.get_inner_expression();
        if is_unshadowed_global(self.sem, callee, "Function") || callee.is_specific_id("eval") {
            self.audit.global_unsafe = true;
            return;
        }
        if is_unshadowed_global(self.sem, callee, "Array") {
            self.mark_safe_global_ident(callee);
            return;
        }
        let Some(m) = callee.as_member_expression() else {
            return;
        };
        let has_spread = it
            .arguments
            .iter()
            .any(|a| matches!(a, Argument::SpreadElement(_)));
        let prop = member_static_name(m);
        let is_super_recv = matches!(m.object().get_inner_expression(), Expression::Super(_));
        if is_super_recv {
            // `super.<method>(...)` resolves via `[[HomeObject]].[[Prototype]]`
            // regardless of `this` and forwards the caller's `this` (#130 R1 F1):
            // only keep it as a direct callee when overriding the exact same
            // eligible method name (`override onModuleInit() { super.onModuleInit(); }`).
            if let Some(ref name) = prop
                && let Some((_, ref enclosing_name)) = self.method_this
                && enclosing_name == name
            {
                self.direct_callee_spans.insert(m.span());
            }
        } else if prop.is_some() || matches!(m, MemberExpression::PrivateFieldExpression(_)) {
            self.direct_callee_spans.insert(m.span());
        }
        let Some(name) = prop else {
            return;
        };
        // Approve direct identifier uses of audited globals (`Object.<m>(...)`,
        // `Reflect.<m>(...)`, `JSON.<m>(...)`, `Array.<m>(...)`) so that only
        // aliasing/destructuring (`const R = Reflect`, `const [{ get }] = [Reflect]`)
        // trips `visit_identifier_reference` (#130 R1 F3).
        if is_unshadowed_global(self.sem, m.object(), "Object")
            || is_unshadowed_global(self.sem, m.object(), "Reflect")
            || is_unshadowed_global(self.sem, m.object(), "JSON")
            || is_unshadowed_global(self.sem, m.object(), "Array")
            || is_unshadowed_typed_array_global(self.sem, m.object())
        {
            self.mark_safe_global_ident(m.object());
        }
        if !is_super_recv {
            self.audit.called_methods.insert(name.clone());
        }
        match name.as_str() {
            "constructor" | "eval" | "Function" | "Proxy" | "defineProperty"
            | "defineProperties" | "__defineGetter__" | "__defineSetter__" => {
                self.audit.global_unsafe = true;
            }
            "values" | "entries" => {
                self.audit.has_object_values_entries = true;
            }
            "call" | "apply" | "bind" => {
                // H2 `value.bind(client)` approved inside an `is_safe_self_bind_proxy`
                // already has its span in `safe_member_spans` (#130 R1 F4).
                if self.safe_member_spans.contains(&m.span()) {
                    return;
                }
                // H1: `this.<declaredMethod>.bind(this, ...)` / `.call(this, ...)` /
                // `.apply(this, ...)` inside a non-static safe class construction
                // context or eligible ordinary method (#130 R2 F4).
                let current_cls = if self.in_static_init {
                    None
                } else {
                    self.this_at
                        .or_else(|| self.method_this.as_ref().map(|(c, _)| *c))
                };
                if let Some(cls_ptr) = current_cls
                    && !has_spread
                    && it
                        .arguments
                        .first()
                        .and_then(Argument::as_expression)
                        .is_some_and(|e| {
                            matches!(e.get_inner_expression(), Expression::ThisExpression(_))
                        })
                    && let Some(inner_m) = m.object().get_inner_expression().as_member_expression()
                    && matches!(
                        inner_m.object().get_inner_expression(),
                        Expression::ThisExpression(_)
                    )
                    && let Some(inner_name) = member_static_or_private_name(inner_m)
                    && class_declares_method(
                        self.p,
                        self.file_eval,
                        self.class_by_ptr,
                        cls_ptr,
                        &inner_name,
                    )
                {
                    self.safe_member_spans.insert(m.span());
                    self.safe_member_spans.insert(inner_m.span());
                    self.audit.h1_methods.push((cls_ptr, inner_name));
                    if name == "bind" {
                        self.audit.used_safe_bind = true;
                    } else {
                        self.audit.used_safe_call_apply = true;
                    }
                    return;
                }
                // H3: `<Builtin>.prototype.<safeBuiltinMethod>.call/apply(...)`
                // (e.g. `Object.prototype.hasOwnProperty.call(obj, key)`).
                if matches!(name.as_str(), "call" | "apply")
                    && let Some((proto_m_span, proto_span, builtin_span, builtin_name)) =
                        is_safe_builtin_proto_call(self.sem, m.object())
                {
                    self.safe_member_spans.insert(m.span());
                    self.safe_member_spans.insert(proto_m_span);
                    self.safe_member_spans.insert(proto_span);
                    self.safe_ident_spans.insert(builtin_span);
                    self.audit.relied_global_props.insert(builtin_name);
                    self.audit.used_safe_call_apply = true;
                    return;
                }
                self.audit.global_unsafe = true;
            }
            "forEach" | "map" | "filter" | "some" | "every" | "find" | "findIndex" | "findLast"
            | "findLastIndex" | "flatMap" => {
                if has_spread || it.arguments.len() >= 2 {
                    self.audit.global_unsafe = true;
                }
            }
            "stringify" | "parse" => {
                // `JSON.stringify(row, replacer)` invokes `replacer` with `this === row` (#130 R1 F9).
                if has_spread || it.arguments.len() >= 2 {
                    self.audit.global_unsafe = true;
                }
            }
            "from" | "fromAsync" => {
                if has_spread || it.arguments.len() >= 3 {
                    self.audit.global_unsafe = true;
                }
            }
            "construct" if is_reflect(m, "construct") => {
                if has_spread || it.arguments.len() >= 3 {
                    self.audit.global_unsafe = true;
                }
            }
            "get" if is_reflect(m, "get") => {
                if self.safe_member_spans.contains(&m.span()) {
                    // Approved H2 `Reflect.get(client, key)` inside `is_safe_self_bind_proxy`.
                } else if !has_spread
                    && let Some(k) = it
                        .arguments
                        .get(1)
                        .and_then(Argument::as_expression)
                        .and_then(static_key_name)
                {
                    if is_audit_dangerous_prop(&k) {
                        self.audit.global_unsafe = true;
                    }
                    self.audit.extracted_methods.insert(k);
                } else {
                    self.audit.global_unsafe = true;
                }
            }
            "getOwnPropertyDescriptor" => {
                if !has_spread
                    && let Some(k) = it
                        .arguments
                        .get(1)
                        .and_then(Argument::as_expression)
                        .and_then(static_key_name)
                {
                    if is_audit_dangerous_prop(&k) {
                        self.audit.global_unsafe = true;
                    }
                    self.audit.extracted_methods.insert(k);
                } else {
                    self.audit.global_unsafe = true;
                }
            }
            "create" if is_object_global(self.sem, m.object()) => {
                if has_spread || !is_object_create_null(self.sem, it) {
                    self.audit.global_unsafe = true;
                }
            }
            "getOwnPropertyDescriptors"
            | "getPrototypeOf"
            | "setPrototypeOf"
            | "__lookupGetter__"
            | "__lookupSetter__" => {
                if name == "setPrototypeOf" {
                    let is_null_proto = !has_spread
                        && it.arguments.len() == 2
                        && it.arguments[1].as_expression().is_some_and(|e| {
                            matches!(e.get_inner_expression(), Expression::NullLiteral(_))
                        });
                    if !is_null_proto {
                        self.audit.global_unsafe = true;
                    }
                } else {
                    self.audit.global_unsafe = true;
                }
            }
            _ => {}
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
        let non_callable = it.operator == AssignmentOperator::Assign
            && it.left.as_simple_assignment_target().is_some()
            && (is_plain_primitive_lit(&it.right)
                || matches!(
                    it.right.get_inner_expression(),
                    Expression::ObjectExpression(_) | Expression::ArrayExpression(_)
                )
                || is_unshadowed_global(self.sem, &it.right, "undefined"));
        let prev_non_callable = std::mem::replace(&mut self.non_callable_rhs, non_callable);
        self.target(&it.left);
        self.non_callable_rhs = prev_non_callable;
        if matches!(
            it.operator,
            AssignmentOperator::Assign
                | AssignmentOperator::Addition
                | AssignmentOperator::Subtraction
                | AssignmentOperator::Multiplication
                | AssignmentOperator::Division
                | AssignmentOperator::Remainder
                | AssignmentOperator::Exponential
                | AssignmentOperator::ShiftLeft
                | AssignmentOperator::ShiftRight
                | AssignmentOperator::ShiftRightZeroFill
                | AssignmentOperator::BitwiseOR
                | AssignmentOperator::BitwiseXOR
                | AssignmentOperator::BitwiseAnd
        ) && let Some(simple) = it.left.as_simple_assignment_target()
        {
            self.mark_simple_write_lhs(simple);
        }
        walk::walk_assignment_expression(self, it);
    }

    fn visit_object_pattern(&mut self, it: &ObjectPattern<'a>) {
        for prop in &it.properties {
            if let Some(name) = super::interp::key_name(&prop.key) {
                if is_audit_dangerous_destructure_prop(&name) {
                    self.audit.global_unsafe = true;
                }
                self.audit.extracted_methods.insert(name);
            } else if !prop.key.as_expression().is_some_and(|e| {
                is_numeric_index_key(self.p, self.file, self.sem, self.symbol_tampered, e)
            }) {
                self.audit.global_unsafe = true;
            }
        }
        walk::walk_object_pattern(self, it);
    }

    fn visit_object_assignment_target(&mut self, it: &ObjectAssignmentTarget<'a>) {
        for prop in &it.properties {
            match prop {
                AssignmentTargetProperty::AssignmentTargetPropertyIdentifier(p) => {
                    let name = p.binding.name.as_str();
                    if is_audit_dangerous_destructure_prop(name) {
                        self.audit.global_unsafe = true;
                    }
                    self.audit.extracted_methods.insert(name.to_owned());
                }
                AssignmentTargetProperty::AssignmentTargetPropertyProperty(p) => {
                    if let Some(name) = super::interp::key_name(&p.name) {
                        if is_audit_dangerous_destructure_prop(&name) {
                            self.audit.global_unsafe = true;
                        }
                        self.audit.extracted_methods.insert(name);
                    } else if !p.name.as_expression().is_some_and(|e| {
                        is_numeric_index_key(self.p, self.file, self.sem, self.symbol_tampered, e)
                    }) {
                        self.audit.global_unsafe = true;
                    }
                }
            }
        }
        walk::walk_object_assignment_target(self, it);
    }

    fn visit_update_expression(&mut self, it: &UpdateExpression<'a>) {
        self.simple_target(&it.argument);
        self.mark_simple_write_lhs(&it.argument);
        walk::walk_update_expression(self, it);
    }

    fn visit_unary_expression(&mut self, it: &UnaryExpression<'a>) {
        if it.operator == UnaryOperator::Delete
            && let Some(m) = unwrap_delete_member(&it.argument)
        {
            self.write_lhs_spans.insert(m.span());
            self.member(m);
        } else if matches!(
            it.operator,
            UnaryOperator::LogicalNot | UnaryOperator::Typeof | UnaryOperator::Void
        ) {
            self.mark_read_only_expr(&it.argument);
            if it.operator == UnaryOperator::Typeof
                && (is_unshadowed_global(self.sem, &it.argument, "Object")
                    || is_unshadowed_global(self.sem, &it.argument, "Array")
                    || is_unshadowed_global(self.sem, &it.argument, "JSON")
                    || is_unshadowed_global(self.sem, &it.argument, "Reflect")
                    || is_unshadowed_global(self.sem, &it.argument, "Proxy")
                    || is_unshadowed_typed_array_global(self.sem, &it.argument))
            {
                self.mark_safe_global_ident(&it.argument);
            }
        }
        walk::walk_unary_expression(self, it);
    }

    fn visit_binary_expression(&mut self, it: &BinaryExpression<'a>) {
        if matches!(
            it.operator,
            BinaryOperator::Equality
                | BinaryOperator::Inequality
                | BinaryOperator::StrictEquality
                | BinaryOperator::StrictInequality
                | BinaryOperator::In
        ) {
            self.mark_read_only_expr(&it.left);
            self.mark_read_only_expr(&it.right);
        } else if it.operator == BinaryOperator::Instanceof
            && (is_unshadowed_global(self.sem, &it.right, "Array")
                || is_unshadowed_global(self.sem, &it.right, "Object")
                || is_unshadowed_typed_array_global(self.sem, &it.right))
        {
            self.mark_safe_global_ident(&it.right);
        }
        walk::walk_binary_expression(self, it);
    }

    fn visit_if_statement(&mut self, it: &IfStatement<'a>) {
        self.mark_read_only_expr(&it.test);
        walk::walk_if_statement(self, it);
    }

    fn visit_conditional_expression(&mut self, it: &ConditionalExpression<'a>) {
        self.mark_read_only_expr(&it.test);
        walk::walk_conditional_expression(self, it);
    }

    fn visit_with_statement(&mut self, it: &WithStatement<'a>) {
        self.audit.global_unsafe = true;
        walk::walk_with_statement(self, it);
    }

    fn visit_identifier_reference(&mut self, it: &IdentifierReference<'a>) {
        let is_unshadowed = it
            .reference_id
            .get()
            .is_some_and(|r| self.sem.scoping().get_reference(r).symbol_id().is_none());
        if !is_unshadowed {
            return;
        }
        match it.name.as_str() {
            "eval" | "Function" => {
                self.audit.global_unsafe = true;
            }
            "Reflect" | "Proxy" | "Object" | "JSON" | "Array" | "Int8Array" | "Uint8Array"
            | "Uint8ClampedArray" | "Int16Array" | "Uint16Array" | "Int32Array" | "Uint32Array"
            | "Float32Array" | "Float64Array" | "BigInt64Array" | "BigUint64Array"
            | "Float16Array"
                if !self.safe_ident_spans.contains(&it.span) =>
            {
                // Aliasing or destructuring audited globals (`const R = Reflect`,
                // `const [{ get }] = [Reflect]`, `const O = Object`, `const P = Proxy`,
                // `const U = Uint8Array`) bypasses call-site checks (#130 R1 F3, R2 F7).
                self.audit.global_unsafe = true;
            }
            _ => {}
        }
    }

    fn visit_for_of_statement(&mut self, it: &ForOfStatement<'a>) {
        if !matches!(it.left, ForStatementLeft::VariableDeclaration(_))
            && let Some(t) = it.left.as_assignment_target()
        {
            self.target(t);
            if let Some(simple) = t.as_simple_assignment_target() {
                self.mark_simple_write_lhs(simple);
            }
        }
        walk::walk_for_of_statement(self, it);
    }

    fn visit_for_in_statement(&mut self, it: &ForInStatement<'a>) {
        self.audit.has_for_in = true;
        if !matches!(it.left, ForStatementLeft::VariableDeclaration(_))
            && let Some(t) = it.left.as_assignment_target()
        {
            self.target(t);
            if let Some(simple) = t.as_simple_assignment_target() {
                self.mark_simple_write_lhs(simple);
            }
        }
        walk::walk_for_in_statement(self, it);
    }

    fn visit_object_expression(&mut self, it: &ObjectExpression<'a>) {
        if it
            .properties
            .iter()
            .any(|p| matches!(p, ObjectPropertyKind::SpreadProperty(_)))
        {
            self.audit.has_object_spread = true;
        }
        walk::walk_object_expression(self, it);
    }

    fn visit_class(&mut self, it: &Class<'a>) {
        let ptr = std::ptr::from_ref(it) as usize;
        if let Some(h) = &it.heritage
            && (is_unshadowed_global(self.sem, &h.expression, "Array")
                || is_unshadowed_global(self.sem, &h.expression, "Object")
                || is_unshadowed_typed_array_global(self.sem, &h.expression))
        {
            self.mark_safe_global_ident(&h.expression);
        }
        let plain = class_always_returns_fresh_this(self.p, self.file_eval, self.file, it, 0);
        let safe_ord = !self.classes_with_unsafe_subclass.contains(&ptr)
            && class_safe_for_ordinary_methods(self.p, self.file_eval, self.file, it, 0);
        let is_ambient_cls = !it.declare
            && it.id.as_ref().is_some_and(|id| {
                self.p
                    .config
                    .transactions
                    .ambient
                    .iter()
                    .any(|a| a == id.name.as_str())
            })
            && it
                .decorators
                .iter()
                .all(|d| is_nestjs_metadata_decorator(self.p, self.file, d))
            && it.heritage.as_ref().is_some_and(|h| {
                matches!(
                    h.expression.get_inner_expression(),
                    Expression::Identifier(id)
                        if id.reference_id.get()
                            .and_then(|r| self.sem.scoping().get_reference(r).symbol_id())
                            .and_then(|sym| self.p.files[self.file].imports.get(&sym))
                            .is_some_and(|imp| matches!(&imp.name, ImportName::Named(n) if n == "PrismaClient"))
                )
            });
        let outer = std::mem::replace(&mut self.class, plain.then_some(ptr));
        let outer_ord = std::mem::replace(&mut self.ordinary_class, safe_ord.then_some(ptr));
        let outer_amb = std::mem::replace(
            &mut self.ambient_client_class,
            is_ambient_cls.then_some(ptr),
        );
        walk::walk_class(self, it);
        self.class = outer;
        self.ordinary_class = outer_ord;
        self.ambient_client_class = outer_amb;
    }

    // A computed key and a decorator run with the `this` around the class;
    // a field's value, a static block and a constructor's body with the
    // class's.

    fn visit_decorator(&mut self, it: &oxc_ast::ast::Decorator<'a>) {
        let outer = self.this_at.take();
        let outer_method_this = self.method_this.take();
        let outer_in_cls = std::mem::replace(&mut self.this_in_class_method, false);
        walk::walk_decorator(self, it);
        self.this_at = outer;
        self.method_this = outer_method_this;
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
            let outer_method_this = self.method_this.take();
            let outer_in_cls = std::mem::replace(&mut self.this_in_class_method, true);
            let outer_static = std::mem::replace(&mut self.in_static_init, it.r#static);
            self.visit_expression(value);
            self.this_at = outer;
            self.method_this = outer_method_this;
            self.this_in_class_method = outer_in_cls;
            self.in_static_init = outer_static;
        }
    }

    fn visit_object_property(&mut self, it: &oxc_ast::ast::ObjectProperty<'a>) {
        if !is_plain_primitive_lit(&it.value) {
            self.method_name(&it.key);
        }
        if super::interp::key_name(&it.key).as_deref() == Some("__proto__") {
            // `{ __proto__: new Patcher(), outer() { super.fill(); } }` (#130 R1 F1).
            self.audit.global_unsafe = true;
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
            let outer_method_this = self.method_this.take();
            let outer_in_cls = std::mem::replace(&mut self.this_in_class_method, true);
            let outer_static = std::mem::replace(&mut self.in_static_init, it.r#static);
            self.visit_expression(value);
            self.this_at = outer;
            self.method_this = outer_method_this;
            self.this_in_class_method = outer_in_cls;
            self.in_static_init = outer_static;
        }
    }

    fn visit_static_block(&mut self, it: &StaticBlock<'a>) {
        let outer = std::mem::replace(&mut self.this_at, self.class);
        let outer_method_this = self.method_this.take();
        let outer_in_cls = std::mem::replace(&mut self.this_in_class_method, true);
        let outer_static = std::mem::replace(&mut self.in_static_init, true);
        walk::walk_static_block(self, it);
        self.this_at = outer;
        self.method_this = outer_method_this;
        self.this_in_class_method = outer_in_cls;
        self.in_static_init = outer_static;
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
        let outer_ord_entry = self.ordinary_method_entry.take();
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
        } else if let Some(ord_cls) = self.ordinary_class
            && !it.r#static
            && it.kind == MethodDefinitionKind::Method
            && it.value.body.is_some()
            && it
                .decorators
                .iter()
                .all(|d| is_nestjs_method_metadata_decorator(self.p, self.file, d))
            && it.value.params.items.iter().all(|param| {
                param
                    .decorators
                    .iter()
                    .all(|d| is_nestjs_param_metadata_decorator(self.p, self.file, d))
            })
            && it.value.params.rest.as_ref().is_none_or(|rest| {
                rest.decorators
                    .iter()
                    .all(|d| is_nestjs_param_metadata_decorator(self.p, self.file, d))
            })
            && let Some(m_name) = property_key_static_or_private_name(&it.key)
            && !is_numeric_or_special_method_name(&m_name)
        {
            self.ordinary_method_entry = Some((ord_cls, m_name));
        }
        walk::walk_method_definition(self, it);
        self.constructor = outer_ctor;
        self.class_method = outer_method;
        self.ordinary_method_entry = outer_ord_entry;
    }

    fn visit_function(&mut self, it: &Function<'a>, flags: ScopeFlags) {
        let fn_ptr = std::ptr::from_ref(it) as usize;
        let (at, m_this) = if fn_ptr == self.constructor {
            (self.class, None)
        } else if fn_ptr == self.class_method && self.ordinary_method_entry.is_some() {
            (None, self.ordinary_method_entry.clone())
        } else {
            (None, None)
        };
        let in_cls = fn_ptr == self.class_method;
        let in_amb_ctor = if fn_ptr == self.constructor {
            self.ambient_client_class
        } else {
            None
        };
        let outer = std::mem::replace(&mut self.this_at, at);
        let outer_method_this = std::mem::replace(&mut self.method_this, m_this);
        let outer_in_cls = std::mem::replace(&mut self.this_in_class_method, in_cls);
        let outer_amb_ctor = std::mem::replace(&mut self.in_ambient_ctor, in_amb_ctor);
        walk::walk_function(self, it, flags);
        self.this_at = outer;
        self.method_this = outer_method_this;
        self.this_in_class_method = outer_in_cls;
        self.in_ambient_ctor = outer_amb_ctor;
    }

    fn visit_call_expression(&mut self, it: &CallExpression<'a>) {
        // `this` handed to any call (a library's `set`, an aliased
        // `Object.assign`, `this.handle.bind(this)`) may get any field written,
        // unless the callee is a resolved function whose corresponding
        // parameter is strictly read-only.
        if hands_this_with_sem(self.sem, self.file_eval[self.file], &it.arguments)
            && !is_read_only_this_call(self.p, self.file_eval, self.file, it)
        {
            self.this_in_doubt(Doubt::Handed);
        }
        self.audit_call_for_ordinary_this(it);
        // A writer called directly writes into its first argument only (and
        // `Reflect.set` into its receiver, the fourth); taken as a value
        // (`const assign = Object.assign`), it may write into anything
        // (`visit_member_expression`).
        if let Some(m) = it.callee.get_inner_expression().as_member_expression()
            && writer(m)
        {
            let name = m.static_property_name().and_then(|n| n.as_str());
            let safe_symbol_data_def = name == Some("defineProperty")
                && is_safe_symbol_data_define_property(
                    self.p,
                    self.file,
                    self.sem,
                    it,
                    self.symbol_tampered,
                );
            if let Some(name) = name {
                match name {
                    "defineProperty" if safe_symbol_data_def => {}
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
            if name == Some("setPrototypeOf") {
                let is_null_proto = !has_spread
                    && it.arguments.len() == 2
                    && it.arguments[1].as_expression().is_some_and(|e| {
                        matches!(e.get_inner_expression(), Expression::NullLiteral(_))
                    });
                if !is_null_proto {
                    // Always invalidate ordinary-method `this` scoping on
                    // `setPrototypeOf(o, proto)` even for `FreshPlain` `o` (#130 R1 F2).
                    self.audit.global_unsafe = true;
                }
                let fresh_plain = !has_spread
                    && it
                        .arguments
                        .first()
                        .and_then(Argument::as_expression)
                        .is_some_and(|t| self.classify_target(t, 0) == TargetKind::FreshPlain);
                if !fresh_plain {
                    self.set.dynamic = true;
                }
            }
            if name == Some("assign") {
                match it.arguments.first().and_then(Argument::as_expression) {
                    None => {
                        self.audit.has_non_this_object_assign = true;
                        self.set.dynamic = true;
                    }
                    Some(target)
                        if matches!(
                            target.get_inner_expression(),
                            Expression::ThisExpression(_)
                        ) =>
                    {
                        self.this_in_doubt(Doubt::Write);
                    }
                    Some(target) => {
                        self.audit.has_non_this_object_assign = true;
                        if !has_spread
                            && let Some(keys) = static_assign_keys(self.sem, &it.arguments[1..])
                        {
                            for k in keys {
                                self.static_property_of(target, k);
                            }
                        } else {
                            self.any_property_of(target);
                        }
                    }
                }
            } else if has_spread {
                self.set.dynamic = true;
            } else {
                match name {
                    Some("defineProperty") if safe_symbol_data_def => {}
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
                                    // Keep `Object.defineProperty` / `Reflect.set` /
                                    // `Reflect.deleteProperty` on `this` conservative
                                    // outside construction-time `this` (#65 R1 F11).
                                    if let Some(class) = self.this_at {
                                        self.classes.insert(class);
                                    } else {
                                        self.set.dynamic = true;
                                    }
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
                    if let Some(class) = self.this_at {
                        self.classes.insert(class);
                    } else {
                        self.set.dynamic = true;
                    }
                } else {
                    self.static_property_of(target, k);
                }
            } else {
                self.set.dynamic_accessor = true;
                if matches!(target.get_inner_expression(), Expression::ThisExpression(_)) {
                    if let Some(class) = self.this_at {
                        self.classes.insert(class);
                    } else {
                        self.set.dynamic = true;
                    }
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
        let ambient_readonly_proxy = self
            .in_ambient_ctor
            .filter(|_| is_ambient_readonly_proxy_new(self.sem, it));
        if let Some(cls_ptr) = ambient_readonly_proxy {
            // Scope `new Proxy(this, { get })` in a configured `[transactions] ambient`
            // `PrismaClient` subclass constructor to `this_any` on that class
            // instead of poisoning global `writes.any_field` (keeping `field_written`
            // true on the subclass so `SafeProxyGetAudit` always verifies the Proxy).
            self.classes.insert(cls_ptr);
        } else if hands_this_with_sem(self.sem, self.file_eval[self.file], &it.arguments) {
            self.this_in_doubt(Doubt::Handed);
        }
        let callee = it.callee.get_inner_expression();
        if is_unshadowed_global(self.sem, callee, "Function") {
            self.audit.global_unsafe = true;
        }
        if is_unshadowed_global(self.sem, callee, "Array")
            || is_unshadowed_typed_array_global(self.sem, callee)
        {
            self.mark_safe_global_ident(callee);
        }
        if callee
            .as_member_expression()
            .and_then(member_static_name)
            .as_deref()
            .is_some_and(|n| matches!(n, "constructor" | "Function" | "Proxy"))
        {
            self.audit.global_unsafe = true;
        }
        if is_unshadowed_global(self.sem, callee, "Proxy") {
            if let Some(h2) = is_safe_self_bind_proxy(self.sem, self.file_eval[self.file], it) {
                self.mark_safe_global_ident(callee);
                self.safe_ident_spans.insert(h2.reflect_ident_span);
                self.safe_member_spans.insert(h2.reflect_get_member_span);
                self.safe_member_spans.insert(h2.value_bind_member_span);
                self.audit.used_safe_bind = true;
                self.audit.used_safe_proxy = true;
            } else {
                self.audit.global_unsafe = true;
            }
        }
        walk::walk_new_expression(self, it);
    }

    fn visit_tagged_template_expression(
        &mut self,
        it: &oxc_ast::ast::TaggedTemplateExpression<'a>,
    ) {
        if it
            .quasi
            .expressions
            .iter()
            .any(|e| expr_hands_this_with_sem(self.sem, self.file_eval[self.file], e, 0))
        {
            self.this_in_doubt(Doubt::Handed);
        }
        walk::walk_tagged_template_expression(self, it);
    }

    fn visit_member_expression(&mut self, it: &MemberExpression<'a>) {
        // Writes whose property is data (`Object.assign`, `defineProperty`,
        // `Reflect.set`) taken as a value, also through `globalThis.Object`.
        if writer(it) {
            self.set.dynamic = true;
            if it.static_property_name().and_then(|n| n.as_str()) == Some("setPrototypeOf") {
                self.audit.global_unsafe = true;
                self.set.builtin_proto_written = true;
            }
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
        if !self.safe_member_spans.contains(&it.span()) {
            // Allow `this.constructor.name` (e.g. `new Logger(this.constructor.name)`)
            // while flagging every other `.constructor` read (#130 R1 F3).
            if let MemberExpression::StaticMemberExpression(s) = it
                && s.property.name == "name"
                && let Expression::StaticMemberExpression(inner) = s.object.get_inner_expression()
                && inner.property.name == "constructor"
                && matches!(
                    inner.object.get_inner_expression(),
                    Expression::ThisExpression(_)
                )
            {
                self.safe_member_spans.insert(inner.span);
                self.audit.used_constructor_name = true;
            }
            let is_direct_callee = self.direct_callee_spans.contains(&it.span());
            let is_write_lhs = self.write_lhs_spans.contains(&it.span());
            let is_read_only = self.read_only_member_spans.contains(&it.span());
            if let Some(name) = member_static_name(it) {
                if matches!(name.as_str(), "prototype" | "__proto__" | "constructor") {
                    self.audit.global_unsafe = true;
                }
                if !is_direct_callee {
                    if is_audit_dangerous_member_prop(&name) {
                        self.audit.global_unsafe = true;
                    }
                    if is_reflect_obj(it.object())
                        && matches!(
                            name.as_str(),
                            "get"
                                | "apply"
                                | "construct"
                                | "getOwnPropertyDescriptor"
                                | "getPrototypeOf"
                                | "setPrototypeOf"
                        )
                    {
                        self.audit.global_unsafe = true;
                    }
                    if !is_write_lhs && !is_read_only {
                        if is_thisarg_or_json_method(&name) {
                            self.audit.global_unsafe = true;
                        }
                        if !self.is_non_class_static_read_target(it.object()) {
                            self.audit.extracted_methods.insert(name);
                        }
                    }
                }
            } else if let MemberExpression::PrivateFieldExpression(p) = it {
                if !is_direct_callee && !is_write_lhs && !is_read_only {
                    self.audit
                        .extracted_methods
                        .insert(format!("#{}", p.field.name));
                }
            } else if let MemberExpression::ComputedMemberExpression(c) = it {
                // Dynamic computed read or call (`obj[k]` or `obj[k](...)`):
                // can extract any method or `Object`/`Array.prototype` properties
                // (`['cons'+'tructor']`, `['for'+'Each']`) unless it is a write
                // target, a guaranteed numeric key, an unescaped `Object.create(null)`,
                // or a non-escaping immediate `.includes`/`.push` lookup (#130 R2 F3).
                if !is_write_lhs
                    && !is_guaranteed_numeric_key(
                        self.p,
                        self.file,
                        self.sem,
                        &c.expression,
                        &mut self.audit.relied_global_props,
                        0,
                    )
                    && !self.is_proto_safe_null_proto_ident(&c.object)
                    && !self.is_safe_immediate_computed_read(c)
                {
                    self.audit.global_unsafe = true;
                }
            }
        }
        walk::walk_member_expression(self, it);
    }
}

/// Collect property names targeted by `defineProperty` / `defineProperties` /
/// `__defineGetter__` / `__defineSetter__` / `setPrototypeOf` across the file,
/// which can install accessors on an aliased `Object.prototype`.
#[allow(clippy::too_many_arguments)]
fn collect_define_prop_keys<'a>(
    p: &Project<'a>,
    file: FileId,
    sem: &Semantic<'a>,
    program: &Program<'a>,
    symbol_tampered: bool,
    keys: &mut HashSet<String>,
    any: &mut bool,
) {
    struct DefineFinder<'p, 's, 'k, 'a> {
        p: &'p Project<'a>,
        file: FileId,
        sem: &'s Semantic<'a>,
        symbol_tampered: bool,
        keys: &'k mut HashSet<String>,
        any: &'k mut bool,
    }
    impl<'a> Visit<'a> for DefineFinder<'_, '_, '_, 'a> {
        fn visit_call_expression(&mut self, it: &CallExpression<'a>) {
            if let Some(m) = it.callee.get_inner_expression().as_member_expression()
                && let Some(name) = m.static_property_name().and_then(|n| n.as_str())
            {
                match name {
                    "defineProperty" => {
                        if is_safe_symbol_data_define_property(
                            self.p,
                            self.file,
                            self.sem,
                            it,
                            self.symbol_tampered,
                        ) {
                            // A proven Symbol key with a plain data descriptor
                            // (including own `value`) cannot define a string
                            // property or any getter/setter.
                        } else if let Some(k) = it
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
    let mut f = DefineFinder {
        p,
        file,
        sem,
        symbol_tampered,
        keys,
        any,
    };
    f.visit_program(program);
}

/// Whether any file in the project may mutate or shadow `Symbol`, `Symbol.for`,
/// `Object.defineProperty`, or `Reflect.defineProperty` (or uses `eval`/`Function`/`with`).
fn symbol_global_may_be_tampered(p: &Project<'_>, file_eval: &[bool]) -> bool {
    if file_eval.iter().any(|&e| e) {
        return true;
    }
    struct TamperFinder<'p, 's, 'a> {
        p: &'p Project<'a>,
        file: FileId,
        sem: &'s Semantic<'a>,
        tampered: bool,
    }
    impl<'a> TamperFinder<'_, '_, 'a> {
        fn is_global_root(&self, e: &Expression<'_>) -> bool {
            ["globalThis", "window", "global", "self"]
                .iter()
                .any(|g| is_unshadowed_global(self.sem, e, g))
        }
        fn is_watched_host(&self, e: &Expression<'_>) -> bool {
            self.is_global_root(e)
                || ["Symbol", "Object", "Reflect"]
                    .iter()
                    .any(|g| is_unshadowed_global(self.sem, e, g))
        }
        fn check_member_mutation(&mut self, m: &MemberExpression<'_>) {
            let static_name = m.static_property_name().and_then(|n| n.as_str());
            if matches!(
                static_name,
                Some(
                    "Symbol"
                        | "defineProperty"
                        | "for"
                        | "Proxy"
                        | "Function"
                        | "eval"
                        | "structuredClone"
                        | "Array"
                        | "Buffer"
                        | "Set"
                        | "RegExp"
                )
            ) {
                self.tampered = true;
                return;
            }
            let obj = m.object().get_inner_expression();
            if is_unshadowed_global(self.sem, obj, "Symbol") {
                self.tampered = true;
                return;
            }
            if self.is_global_root(obj) && static_name.is_none() {
                let sym_key = match m {
                    MemberExpression::ComputedMemberExpression(c) => {
                        is_static_symbol_key(self.p, self.file, self.sem, &c.expression, 0)
                    }
                    _ => false,
                };
                if !sym_key {
                    self.tampered = true;
                    return;
                }
            }
            if (is_unshadowed_global(self.sem, obj, "Object")
                || is_unshadowed_global(self.sem, obj, "Reflect"))
                && static_name.is_none()
            {
                self.tampered = true;
            }
        }
        fn check_target(&mut self, t: &AssignmentTarget<'_>) {
            match t {
                AssignmentTarget::AssignmentTargetIdentifier(id) => {
                    if matches!(
                        id.name.as_str(),
                        "Symbol"
                            | "Object"
                            | "Reflect"
                            | "Proxy"
                            | "Function"
                            | "eval"
                            | "structuredClone"
                            | "Array"
                            | "Buffer"
                            | "Set"
                            | "RegExp"
                    ) && id
                        .reference_id
                        .get()
                        .is_some_and(|r| self.sem.scoping().get_reference(r).symbol_id().is_none())
                    {
                        self.tampered = true;
                    }
                }
                AssignmentTarget::ArrayAssignmentTarget(a) => {
                    for elem in a.elements.iter().flatten() {
                        match elem {
                            oxc_ast::ast::AssignmentTargetMaybeDefault::AssignmentTargetWithDefault(
                                d,
                            ) => self.check_target(&d.binding),
                            other => {
                                if let Some(inner) = other.as_assignment_target() {
                                    self.check_target(inner);
                                }
                            }
                        }
                    }
                    if let Some(rest) = &a.rest {
                        self.check_target(&rest.target);
                    }
                }
                AssignmentTarget::ObjectAssignmentTarget(o) => {
                    for prop in &o.properties {
                        match prop {
                            AssignmentTargetProperty::AssignmentTargetPropertyIdentifier(p) => {
                                if matches!(
                                    p.binding.name.as_str(),
                                    "constructor"
                                        | "Symbol"
                                        | "Object"
                                        | "Reflect"
                                        | "Proxy"
                                        | "for"
                                        | "defineProperty"
                                        | "__proto__"
                                        | "prototype"
                                        | "eval"
                                        | "Function"
                                        | "structuredClone"
                                        | "Array"
                                        | "Buffer"
                                        | "Set"
                                        | "RegExp"
                                ) {
                                    self.tampered = true;
                                }
                            }
                            AssignmentTargetProperty::AssignmentTargetPropertyProperty(p) => {
                                if self.is_watched_destructure_key(&p.name) {
                                    self.tampered = true;
                                    return;
                                }
                                match &p.binding {
                                    oxc_ast::ast::AssignmentTargetMaybeDefault::AssignmentTargetWithDefault(
                                        d,
                                    ) => self.check_target(&d.binding),
                                    other => {
                                        if let Some(inner) = other.as_assignment_target() {
                                            self.check_target(inner);
                                        }
                                    }
                                }
                            }
                        }
                    }
                    if let Some(rest) = &o.rest {
                        self.check_target(&rest.target);
                    }
                }
                other => {
                    if let Some(simple) = other.as_simple_assignment_target()
                        && let Some(m) = simple_target_member_expr(simple)
                    {
                        self.check_member_mutation(m);
                    }
                }
            }
        }
        fn is_swagger_decorator_object(&self, prop_node: NodeId) -> bool {
            let nodes = self.sem.nodes();
            let obj_node = nodes.parent_id(prop_node);
            let AstKind::ObjectExpression(obj) = nodes.kind(obj_node) else {
                return false;
            };
            let call_node = nodes.parent_id(obj_node);
            let AstKind::CallExpression(call) = nodes.kind(call_node) else {
                return false;
            };
            if !call
                .arguments
                .iter()
                .any(|a| a.as_expression().is_some_and(|e| e.span() == obj.span))
            {
                return false;
            }
            if !matches!(nodes.parent_kind(call_node), AstKind::Decorator(_)) {
                return false;
            }
            let Expression::Identifier(id) = call.callee.get_inner_expression() else {
                return false;
            };
            let Some(sym) = id
                .reference_id
                .get()
                .and_then(|r| self.sem.scoping().get_reference(r).symbol_id())
            else {
                return false;
            };
            self.p.files[self.file]
                .imports
                .get(&sym)
                .is_some_and(|imp| imp.specifier == "@nestjs/swagger")
        }
        fn is_class_validator_register_decorator_target(&self, member_node: NodeId) -> bool {
            let nodes = self.sem.nodes();
            let member_span = nodes.kind(member_node).span();
            let prop_node = nodes.parent_id(member_node);
            let AstKind::ObjectProperty(prop) = nodes.kind(prop_node) else {
                return false;
            };
            if prop.value.span() != member_span || !prop.key.is_specific_static_name("target") {
                return false;
            }
            let obj_node = nodes.parent_id(prop_node);
            let AstKind::ObjectExpression(obj) = nodes.kind(obj_node) else {
                return false;
            };
            let call_node = nodes.parent_id(obj_node);
            let AstKind::CallExpression(call) = nodes.kind(call_node) else {
                return false;
            };
            if !call
                .arguments
                .iter()
                .any(|a| a.as_expression().is_some_and(|e| e.span() == obj.span))
            {
                return false;
            }
            let Expression::Identifier(id) = call.callee.get_inner_expression() else {
                return false;
            };
            let Some(sym) = id
                .reference_id
                .get()
                .and_then(|r| self.sem.scoping().get_reference(r).symbol_id())
            else {
                return false;
            };
            self.p.files[self.file]
                .imports
                .get(&sym)
                .is_some_and(|imp| {
                    imp.specifier == "class-validator"
                        && matches!(&imp.name, ImportName::Named(n) if n == "registerDecorator")
                })
        }
        /// Whether a `.constructor` member expression is strictly one of the
        /// two safe read-only forms:
        /// - `<expr>.constructor.name` (strictly reading `.name`, never mutated/called), or
        /// - `registerDecorator({ target: <expr>.constructor, ... })` from `class-validator`.
        fn is_safe_constructor_read(&self, span: Span) -> bool {
            let nodes = self.sem.nodes();
            let Some(member_node) = nodes.iter().find_map(|n| {
                matches!(
                    n.kind(),
                    AstKind::StaticMemberExpression(m) if m.span == span
                )
                .then(|| n.id())
            }) else {
                return false;
            };
            if self.is_class_validator_register_decorator_target(member_node) {
                return true;
            }
            let parent_node = nodes.parent_id(member_node);
            let AstKind::StaticMemberExpression(parent_m) = nodes.kind(parent_node) else {
                return false;
            };
            if parent_m.object.span() != span || parent_m.property.name != "name" {
                return false;
            }
            // Reject mutating/calling `<expr>.constructor.name`.
            let grand = nodes.parent_id(parent_node);
            !matches!(
                nodes.kind(grand),
                AstKind::AssignmentExpression(a) if a.left.span() == parent_m.span
            ) && !matches!(
                nodes.kind(grand),
                AstKind::UpdateExpression(_)
                    | AstKind::UnaryExpression(UnaryExpression {
                        operator: UnaryOperator::Delete,
                        ..
                    })
            ) && !matches!(
                nodes.kind(grand),
                AstKind::CallExpression(c) if c.callee.span() == parent_m.span
            )
        }
        fn is_watched_destructure_key(&self, key: &PropertyKey<'a>) -> bool {
            let name = key.static_name();
            if let Some(s) = name.as_ref().and_then(|n| n.as_str()) {
                return is_watched_destructure_name(s);
            }
            let Some(expr) = key.as_expression() else {
                return true;
            };
            if is_static_symbol_key(self.p, self.file, self.sem, expr, 0) {
                return false;
            }
            const_string_key(self.p, self.file, self.sem, expr, 0)
                .is_none_or(|s| is_watched_destructure_name(&s))
        }
        /// Whether `Object.prototype` at `proto_member_node` is strictly used as
        /// `Object.prototype.<safeReadOnlyMethod>.call(...)` / `.apply(...)` or in
        /// a strict identity comparison (`===` / `!==`).
        fn is_safe_object_prototype_use(&self, proto_member_node: NodeId) -> bool {
            let nodes = self.sem.nodes();
            let proto_span = nodes.kind(proto_member_node).span();
            let parent_node = nodes.parent_id(proto_member_node);
            if let AstKind::BinaryExpression(b) = nodes.kind(parent_node)
                && matches!(
                    b.operator,
                    BinaryOperator::StrictEquality | BinaryOperator::StrictInequality
                )
            {
                return true;
            }
            let AstKind::StaticMemberExpression(m) = nodes.kind(parent_node) else {
                return false;
            };
            if m.object.span() != proto_span
                || !matches!(
                    m.property.name.as_str(),
                    "hasOwnProperty" | "toString" | "propertyIsEnumerable" | "isPrototypeOf"
                )
            {
                return false;
            }
            let call_prop_node = nodes.parent_id(parent_node);
            let AstKind::StaticMemberExpression(cm) = nodes.kind(call_prop_node) else {
                return false;
            };
            if cm.object.span() != m.span || !matches!(cm.property.name.as_str(), "call" | "apply")
            {
                return false;
            }
            let call_node = nodes.parent_id(call_prop_node);
            matches!(nodes.kind(call_node), AstKind::CallExpression(c) if c.callee.span() == cm.span)
        }
        /// Whether an unshadowed reference to `Symbol`, `Object`, `Reflect`, or
        /// `globalThis`/`window`/`global`/`self` stays in a non-escaping position
        /// (direct call, safe static property access, `typeof`/`instanceof`, or a
        /// non-exported `const` alias of `globalThis` used only for safe static
        /// keys or static Symbol keys).
        fn watched_global_ref_safe(&self, id: &IdentifierReference<'a>, name: &str) -> bool {
            let Some(ref_id) = id.reference_id.get() else {
                return false;
            };
            let node = self.sem.scoping().get_reference(ref_id).node_id();
            self.watched_node_use_safe(node, name, 0)
        }
        fn watched_node_use_safe(&self, node: NodeId, name: &str, depth: u32) -> bool {
            if depth > 4 {
                return false;
            }
            let nodes = self.sem.nodes();
            let mut cur = node;
            let mut parent = nodes.parent_id(cur);
            while matches!(
                nodes.kind(parent),
                AstKind::ParenthesizedExpression(_)
                    | AstKind::TSAsExpression(_)
                    | AstKind::TSSatisfiesExpression(_)
                    | AstKind::TSNonNullExpression(_)
                    | AstKind::TSTypeAssertion(_)
                    | AstKind::ChainExpression(_)
            ) {
                cur = parent;
                parent = nodes.parent_id(cur);
            }
            let cur_span = nodes.kind(cur).span();
            match nodes.kind(parent) {
                AstKind::CallExpression(c)
                    if matches!(name, "Symbol" | "Object") && c.callee.span() == cur_span =>
                {
                    true
                }
                AstKind::ObjectProperty(prop)
                    if name == "Object"
                        && prop.value.span() == cur_span
                        && prop.key.is_specific_static_name("type")
                        && self.is_swagger_decorator_object(parent) =>
                {
                    true
                }
                AstKind::StaticMemberExpression(m) if m.object.span() == cur_span => {
                    let prop = m.property.name.as_str();
                    if matches!(
                        prop,
                        "__defineGetter__"
                            | "__defineSetter__"
                            | "__proto__"
                            | "constructor"
                            | "eval"
                            | "Function"
                    ) {
                        return false;
                    }
                    if prop == "prototype" {
                        return name == "Object" && self.is_safe_object_prototype_use(parent);
                    }
                    if matches!(name, "globalThis" | "window" | "global" | "self")
                        && matches!(
                            prop,
                            "Symbol"
                                | "Object"
                                | "Reflect"
                                | "globalThis"
                                | "window"
                                | "global"
                                | "self"
                        )
                    {
                        return self.watched_node_use_safe(parent, prop, depth + 1);
                    }
                    true
                }
                AstKind::ComputedMemberExpression(m) if m.object.span() == cur_span => {
                    matches!(name, "globalThis" | "window" | "global" | "self")
                        && is_static_symbol_key(self.p, self.file, self.sem, &m.expression, 0)
                }
                AstKind::UnaryExpression(u) if u.operator == UnaryOperator::Typeof => true,
                AstKind::BinaryExpression(b)
                    if matches!(
                        b.operator,
                        BinaryOperator::Instanceof
                            | BinaryOperator::Equality
                            | BinaryOperator::Inequality
                            | BinaryOperator::StrictEquality
                            | BinaryOperator::StrictInequality
                    ) =>
                {
                    true
                }
                AstKind::VariableDeclarator(d)
                    if depth == 0
                        && matches!(name, "globalThis" | "window" | "global" | "self")
                        && d.init.as_ref().is_some_and(|i| i.span() == cur_span) =>
                {
                    let BindingPattern::BindingIdentifier(bid) = &d.id else {
                        return false;
                    };
                    let Some(sym) = bid.symbol_id.get() else {
                        return false;
                    };
                    let is_const = matches!(
                        nodes.parent_kind(parent),
                        AstKind::VariableDeclaration(vd) if vd.kind == VariableDeclarationKind::Const
                    );
                    if !is_const
                        || self.sem.scoping().symbol_is_mutated(sym)
                        || self.p.files[self.file]
                            .exports
                            .values()
                            .any(|e| matches!(e, Export::Local(s) if *s == sym))
                    {
                        return false;
                    }
                    self.sem.scoping().get_resolved_references(sym).all(|r| {
                        !r.is_value() || self.watched_node_use_safe(r.node_id(), name, depth + 1)
                    })
                }
                _ => false,
            }
        }
    }
    impl<'a> Visit<'a> for TamperFinder<'_, '_, 'a> {
        fn visit_with_statement(&mut self, _: &WithStatement<'a>) {
            self.tampered = true;
        }
        fn visit_identifier_reference(&mut self, it: &IdentifierReference<'a>) {
            let name = it.name.as_str();
            if !matches!(
                name,
                "eval"
                    | "Function"
                    | "Symbol"
                    | "Object"
                    | "Reflect"
                    | "globalThis"
                    | "window"
                    | "global"
                    | "self"
            ) {
                return;
            }
            let Some(ref_id) = it.reference_id.get() else {
                return;
            };
            let reference = self.sem.scoping().get_reference(ref_id);
            if !reference.is_value() || reference.symbol_id().is_some() {
                return;
            }
            if matches!(name, "eval" | "Function") || !self.watched_global_ref_safe(it, name) {
                self.tampered = true;
            }
        }
        fn visit_assignment_expression(&mut self, it: &AssignmentExpression<'a>) {
            self.check_target(&it.left);
            if !self.tampered {
                walk::walk_assignment_expression(self, it);
            }
        }
        fn visit_update_expression(&mut self, it: &UpdateExpression<'a>) {
            if let Some(m) = simple_target_member_expr(&it.argument) {
                self.check_member_mutation(m);
            }
            if !self.tampered {
                walk::walk_update_expression(self, it);
            }
        }
        fn visit_for_in_statement(&mut self, it: &ForInStatement<'a>) {
            if let Some(t) = it.left.as_assignment_target() {
                self.check_target(t);
            }
            if !self.tampered {
                walk::walk_for_in_statement(self, it);
            }
        }
        fn visit_for_of_statement(&mut self, it: &ForOfStatement<'a>) {
            if !matches!(&it.left, ForStatementLeft::VariableDeclaration(_))
                && let Some(t) = it.left.as_assignment_target()
            {
                self.check_target(t);
            }
            if !self.tampered {
                walk::walk_for_of_statement(self, it);
            }
        }
        fn visit_unary_expression(&mut self, it: &UnaryExpression<'a>) {
            if it.operator == UnaryOperator::Delete
                && let Some(m) = it.argument.get_inner_expression().as_member_expression()
            {
                self.check_member_mutation(m);
            }
            if !self.tampered {
                walk::walk_unary_expression(self, it);
            }
        }
        fn visit_object_pattern(&mut self, it: &ObjectPattern<'a>) {
            for prop in &it.properties {
                if self.is_watched_destructure_key(&prop.key) {
                    self.tampered = true;
                    return;
                }
            }
            walk::walk_object_pattern(self, it);
        }
        fn visit_member_expression(&mut self, it: &MemberExpression<'a>) {
            if it.static_property_name().and_then(|n| n.as_str()) == Some("constructor") {
                let is_safe = matches!(it, MemberExpression::StaticMemberExpression(s) if self.is_safe_constructor_read(s.span));
                if !is_safe {
                    self.tampered = true;
                    return;
                }
            }
            if !self.tampered {
                walk::walk_member_expression(self, it);
            }
        }
        fn visit_new_expression(&mut self, it: &NewExpression<'a>) {
            if is_constructor_member_expr(&it.callee) {
                self.tampered = true;
                return;
            }
            walk::walk_new_expression(self, it);
        }
        fn visit_call_expression(&mut self, it: &CallExpression<'a>) {
            if is_constructor_member_expr(&it.callee) {
                self.tampered = true;
                return;
            }
            if let Some(m) = it.callee.get_inner_expression().as_member_expression() {
                let prop = m.static_property_name().and_then(|n| n.as_str());
                if matches!(prop, Some("call" | "apply" | "bind"))
                    && is_constructor_member_expr(m.object())
                {
                    self.tampered = true;
                    return;
                }
                // Guard descriptor / reflection reads that can bypass `.constructor`
                // or watched-host checks.
                if is_unshadowed_global(self.sem, m.object(), "Object")
                    && prop == Some("getOwnPropertyDescriptors")
                {
                    self.tampered = true;
                    return;
                }
                if (is_unshadowed_global(self.sem, m.object(), "Object")
                    || is_unshadowed_global(self.sem, m.object(), "Reflect"))
                    && prop == Some("getOwnPropertyDescriptor")
                {
                    let key_arg = it.arguments.get(1).and_then(Argument::as_expression);
                    let safe_key = key_arg.is_some_and(|e| {
                        is_static_symbol_key(self.p, self.file, self.sem, e, 0)
                            || static_key_name(e).is_some_and(|k| {
                                !matches!(
                                    k.as_str(),
                                    "constructor"
                                        | "Symbol"
                                        | "for"
                                        | "defineProperty"
                                        | "__proto__"
                                        | "prototype"
                                        | "eval"
                                        | "Function"
                                )
                            })
                    });
                    if !safe_key {
                        self.tampered = true;
                        return;
                    }
                }
                if is_unshadowed_global(self.sem, m.object(), "Reflect") && prop == Some("get") {
                    let target_arg = it.arguments.first().and_then(Argument::as_expression);
                    let key_arg = it.arguments.get(1).and_then(Argument::as_expression);
                    let key_unsafe = match key_arg.and_then(static_key_name) {
                        Some(k) => matches!(
                            k.as_str(),
                            "constructor"
                                | "Symbol"
                                | "for"
                                | "defineProperty"
                                | "__proto__"
                                | "prototype"
                                | "eval"
                                | "Function"
                        ),
                        None => {
                            let sym_key = key_arg.is_some_and(|e| {
                                is_static_symbol_key(self.p, self.file, self.sem, e, 0)
                            });
                            !sym_key
                                && target_arg.is_some_and(|t| {
                                    let inner = t.get_inner_expression();
                                    self.is_watched_host(inner)
                                        || matches!(
                                            inner,
                                            Expression::ArrowFunctionExpression(_)
                                                | Expression::FunctionExpression(_)
                                        )
                                })
                        }
                    };
                    if key_unsafe {
                        self.tampered = true;
                        return;
                    }
                }
                if matches!(prop, Some("__defineGetter__" | "__defineSetter__")) {
                    let key_is_watched = it
                        .arguments
                        .first()
                        .and_then(Argument::as_expression)
                        .and_then(static_key_name)
                        .is_none_or(|k| matches!(k.as_str(), "Symbol" | "for" | "defineProperty"));
                    if key_is_watched {
                        self.tampered = true;
                        return;
                    }
                }
                if writer(m) {
                    let first_is_spread =
                        matches!(it.arguments.first(), Some(Argument::SpreadElement(_)));
                    let first_is_watched = it
                        .arguments
                        .first()
                        .and_then(Argument::as_expression)
                        .is_some_and(|t| self.is_watched_host(t) || is_constructor_member_expr(t));
                    let reflect_set_receiver = is_reflect(m, "set")
                        && (it
                            .arguments
                            .iter()
                            .any(|a| matches!(a, Argument::SpreadElement(_)))
                            || it
                                .arguments
                                .get(3)
                                .and_then(Argument::as_expression)
                                .is_some_and(|t| {
                                    self.is_watched_host(t) || is_constructor_member_expr(t)
                                }));
                    let key_is_watched = match prop {
                        Some("defineProperty") => {
                            let is_safe_sym = is_safe_symbol_data_define_property(
                                self.p, self.file, self.sem, it, false,
                            );
                            !is_safe_sym
                                && it
                                    .arguments
                                    .get(1)
                                    .and_then(Argument::as_expression)
                                    .and_then(static_key_name)
                                    .is_none_or(|k| {
                                        matches!(k.as_str(), "Symbol" | "for" | "defineProperty")
                                    })
                        }
                        Some("deleteProperty" | "set") => it
                            .arguments
                            .get(1)
                            .and_then(Argument::as_expression)
                            .and_then(static_key_name)
                            .is_none_or(|k| {
                                matches!(k.as_str(), "Symbol" | "for" | "defineProperty")
                            }),
                        Some("defineProperties") => true,
                        Some("assign") => it.arguments.iter().skip(1).any(|arg| {
                            arg.as_expression()
                                .map(Expression::get_inner_expression)
                                .is_some_and(|e| {
                                    matches!(
                                        e,
                                        Expression::ObjectExpression(o)
                                            if o.properties.iter().any(|p| match p {
                                                ObjectPropertyKind::ObjectProperty(op) => {
                                                    let n = op.key.static_name();
                                                    matches!(
                                                        n.as_ref().and_then(|s| s.as_str()),
                                                        Some("Symbol" | "for" | "defineProperty")
                                                    )
                                                }
                                                ObjectPropertyKind::MethodProperty(mp) => {
                                                    let n = mp.key.static_name();
                                                    matches!(
                                                        n.as_ref().and_then(|s| s.as_str()),
                                                        Some("Symbol" | "for" | "defineProperty")
                                                    )
                                                }
                                                ObjectPropertyKind::SpreadProperty(_) => false,
                                            })
                                    )
                                })
                        }),
                        _ => false,
                    };
                    if first_is_spread || first_is_watched || reflect_set_receiver || key_is_watched
                    {
                        self.tampered = true;
                        return;
                    }
                }
            }
            if !self.tampered {
                walk::walk_call_expression(self, it);
            }
        }
    }
    for (file, source) in p.files.iter().enumerate() {
        let mut f = TamperFinder {
            p,
            file,
            sem: &source.semantic,
            tampered: false,
        };
        f.visit_program(source.program);
        if f.tampered {
            return true;
        }
    }
    false
}

/// Whether `call` is `Object.defineProperty(target, symKey, dataDesc)` (or
/// `Reflect.defineProperty(...)`) where `symKey` is a proven `Symbol(...)` /
/// `Symbol.for(...)` value and `dataDesc` is a plain object literal data
/// descriptor containing an own `value` property (and no `get`/`set`/`__proto__`,
/// spreads, or computed keys). Such a call cannot define a string property or
/// install any getter/setter (even if `Object.prototype.get`/`set` were set,
/// `ToPropertyDescriptor` throws on the conflicting own `value` property).
pub(crate) fn is_safe_symbol_data_define_property<'a>(
    p: &Project<'a>,
    file: FileId,
    sem: &Semantic<'a>,
    call: &CallExpression<'a>,
    symbol_tampered: bool,
) -> bool {
    if symbol_tampered || call.arguments.len() != 3 {
        return false;
    }
    if call
        .arguments
        .iter()
        .any(|a| matches!(a, Argument::SpreadElement(_)))
    {
        return false;
    }
    let Some(m) = call.callee.get_inner_expression().as_member_expression() else {
        return false;
    };
    if m.static_property_name().and_then(|n| n.as_str()) != Some("defineProperty") {
        return false;
    }
    let host_ok = is_unshadowed_global(sem, m.object(), "Object")
        || is_unshadowed_global(sem, m.object(), "Reflect");
    if !host_ok {
        return false;
    }
    let Some(key_expr) = call.arguments[1].as_expression() else {
        return false;
    };
    let Some(desc_expr) = call.arguments[2].as_expression() else {
        return false;
    };
    is_static_symbol_key(p, file, sem, key_expr, 0)
        && is_plain_data_descriptor_with_value(desc_expr)
}

fn is_symbol_literal_call(sem: &Semantic<'_>, expr: &Expression<'_>) -> bool {
    let Expression::CallExpression(c) = expr.get_inner_expression() else {
        return false;
    };
    if c.arguments
        .iter()
        .any(|a| matches!(a, Argument::SpreadElement(_)))
    {
        return false;
    }
    let is_str_arg = |arg: &Argument<'_>| {
        arg.as_expression()
            .is_some_and(|e| matches!(e.get_inner_expression(), Expression::StringLiteral(_)))
    };
    if is_unshadowed_global(sem, &c.callee, "Symbol") {
        return c.arguments.is_empty() || (c.arguments.len() == 1 && is_str_arg(&c.arguments[0]));
    }
    if let Expression::StaticMemberExpression(m) = c.callee.get_inner_expression()
        && m.property.name == "for"
        && is_unshadowed_global(sem, &m.object, "Symbol")
    {
        return c.arguments.len() == 1 && is_str_arg(&c.arguments[0]);
    }
    false
}

/// Whether `expr` is a proven `Symbol(...)` or `Symbol.for(...)` expression
/// (directly or through an immutable same-file/imported `const` binding).
pub(crate) fn is_safe_symbol_key_expr<'a>(
    p: &Project<'a>,
    file: FileId,
    sem: &Semantic<'a>,
    expr: &Expression<'a>,
    symbol_tampered: bool,
) -> bool {
    !symbol_tampered && is_static_symbol_key(p, file, sem, expr, 0)
}

fn is_static_symbol_key<'a>(
    p: &Project<'a>,
    file: FileId,
    sem: &Semantic<'a>,
    expr: &Expression<'a>,
    depth: u32,
) -> bool {
    if depth > 4 {
        return false;
    }
    if is_symbol_literal_call(sem, expr) {
        return true;
    }
    let Expression::Identifier(id) = expr.get_inner_expression() else {
        return false;
    };
    let scoping = sem.scoping();
    let Some(sym) = id
        .reference_id
        .get()
        .and_then(|r| scoping.get_reference(r).symbol_id())
    else {
        return false;
    };
    if scoping.symbol_is_mutated(sym) || scoping.symbol_redeclarations(sym).len() > 1 {
        return false;
    }
    let decl = sem.symbol_declaration(sym);
    if let AstKind::VariableDeclarator(d) = decl.kind() {
        let is_plain_ident =
            matches!(&d.id, BindingPattern::BindingIdentifier(b) if b.symbol_id.get() == Some(sym));
        let is_const = matches!(
            sem.nodes().kind(sem.nodes().parent_id(decl.id())),
            AstKind::VariableDeclaration(vd) if vd.kind == VariableDeclarationKind::Const
        );
        return is_plain_ident
            && is_const
            && d.init
                .as_ref()
                .is_some_and(|init| is_static_symbol_key(p, file, sem, init, depth + 1));
    }
    // Follow named imports of an exported `const SYM = Symbol(...)` across project files.
    if let Some(imp) = p.files[file].imports.get(&sym)
        && let Some(target_file) = p.resolve(file, &imp.specifier)
    {
        let export_name = match &imp.name {
            ImportName::Named(n) => n.as_str(),
            ImportName::Default => "default",
            ImportName::Namespace => return false,
        };
        if let Some(Export::Local(target_sym)) = p.files[target_file].exports.get(export_name) {
            let tsem = &p.files[target_file].semantic;
            if tsem.scoping().symbol_is_mutated(*target_sym)
                || tsem.scoping().symbol_redeclarations(*target_sym).len() > 1
            {
                return false;
            }
            let tdecl = tsem.symbol_declaration(*target_sym);
            if let AstKind::VariableDeclarator(d) = tdecl.kind() {
                let is_plain_ident = matches!(
                    &d.id,
                    BindingPattern::BindingIdentifier(b) if b.symbol_id.get() == Some(*target_sym)
                );
                let is_const = matches!(
                    tsem.nodes().kind(tsem.nodes().parent_id(tdecl.id())),
                    AstKind::VariableDeclaration(vd) if vd.kind == VariableDeclarationKind::Const
                );
                return is_plain_ident
                    && is_const
                    && d.init.as_ref().is_some_and(|init| {
                        is_static_symbol_key(p, target_file, tsem, init, depth + 1)
                    });
            }
        }
    }
    false
}

fn is_watched_destructure_name(name: &str) -> bool {
    matches!(
        name,
        "constructor"
            | "Symbol"
            | "Proxy"
            | "for"
            | "defineProperty"
            | "__proto__"
            | "prototype"
            | "eval"
            | "Function"
            | "structuredClone"
            | "Array"
            | "Buffer"
            | "Set"
            | "RegExp"
    )
}

fn const_string_key<'a>(
    p: &Project<'a>,
    file: FileId,
    sem: &Semantic<'a>,
    expr: &Expression<'a>,
    depth: u32,
) -> Option<String> {
    if depth > 4 {
        return None;
    }
    match expr.get_inner_expression() {
        Expression::StringLiteral(s) => s.value.as_str().map(str::to_string),
        Expression::TemplateLiteral(t) if t.expressions.is_empty() => t
            .quasis
            .first()
            .and_then(|q| q.value.cooked.as_ref())
            .and_then(|c| c.as_str())
            .map(str::to_string),
        Expression::Identifier(id) => {
            let scoping = sem.scoping();
            let sym = id
                .reference_id
                .get()
                .and_then(|r| scoping.get_reference(r).symbol_id())?;
            if scoping.symbol_is_mutated(sym) || scoping.symbol_redeclarations(sym).len() > 1 {
                return None;
            }
            let decl = sem.symbol_declaration(sym);
            if let AstKind::VariableDeclarator(d) = decl.kind() {
                let is_plain_ident = matches!(
                    &d.id,
                    BindingPattern::BindingIdentifier(b) if b.symbol_id.get() == Some(sym)
                );
                let is_const = matches!(
                    sem.nodes().kind(sem.nodes().parent_id(decl.id())),
                    AstKind::VariableDeclaration(vd) if vd.kind == VariableDeclarationKind::Const
                );
                if is_plain_ident && is_const {
                    return d
                        .init
                        .as_ref()
                        .and_then(|init| const_string_key(p, file, sem, init, depth + 1));
                }
                return None;
            }
            if let Some(imp) = p.files[file].imports.get(&sym)
                && let Some(target_file) = p.resolve(file, &imp.specifier)
            {
                let export_name = match &imp.name {
                    ImportName::Named(n) => n.as_str(),
                    ImportName::Default => "default",
                    ImportName::Namespace => return None,
                };
                if let Some(Export::Local(target_sym)) =
                    p.files[target_file].exports.get(export_name)
                {
                    let tsem = &p.files[target_file].semantic;
                    if tsem.scoping().symbol_is_mutated(*target_sym)
                        || tsem.scoping().symbol_redeclarations(*target_sym).len() > 1
                    {
                        return None;
                    }
                    let tdecl = tsem.symbol_declaration(*target_sym);
                    if let AstKind::VariableDeclarator(d) = tdecl.kind() {
                        let is_plain_ident = matches!(
                            &d.id,
                            BindingPattern::BindingIdentifier(b) if b.symbol_id.get() == Some(*target_sym)
                        );
                        let is_const = matches!(
                            tsem.nodes().kind(tsem.nodes().parent_id(tdecl.id())),
                            AstKind::VariableDeclaration(vd) if vd.kind == VariableDeclarationKind::Const
                        );
                        if is_plain_ident && is_const {
                            return d.init.as_ref().and_then(|init| {
                                const_string_key(p, target_file, tsem, init, depth + 1)
                            });
                        }
                    }
                }
            }
            None
        }
        _ => None,
    }
}

fn is_constructor_member_expr(expr: &Expression<'_>) -> bool {
    expr.get_inner_expression()
        .as_member_expression()
        .is_some_and(|m| m.static_property_name().and_then(|n| n.as_str()) == Some("constructor"))
}

fn simple_target_member_expr<'b, 'a>(
    t: &'b SimpleAssignmentTarget<'a>,
) -> Option<&'b MemberExpression<'a>> {
    match t {
        SimpleAssignmentTarget::TSAsExpression(e) => {
            e.expression.get_inner_expression().as_member_expression()
        }
        SimpleAssignmentTarget::TSSatisfiesExpression(e) => {
            e.expression.get_inner_expression().as_member_expression()
        }
        SimpleAssignmentTarget::TSNonNullExpression(e) => {
            e.expression.get_inner_expression().as_member_expression()
        }
        SimpleAssignmentTarget::TSTypeAssertion(e) => {
            e.expression.get_inner_expression().as_member_expression()
        }
        other => other.as_member_expression(),
    }
}

fn is_plain_data_descriptor_with_value(expr: &Expression<'_>) -> bool {
    let Expression::ObjectExpression(obj) = expr.get_inner_expression() else {
        return false;
    };
    let mut has_value = false;
    for prop in &obj.properties {
        let ObjectPropertyKind::ObjectProperty(p) = prop else {
            return false;
        };
        if !matches!(
            &p.key,
            PropertyKey::StaticIdentifier(_) | PropertyKey::StringLiteral(_)
        ) {
            return false;
        }
        let name = p.key.static_name();
        match name.as_ref().and_then(|n| n.as_str()) {
            Some("value") => has_value = true,
            Some("writable" | "enumerable" | "configurable") => {}
            _ => return false,
        }
    }
    has_value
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

/// Like [`static_key_name`], also resolving unmutated single-declaration `const`
/// string literal bindings in the same file (never prototype-mutating keys).
fn static_key_name_with_sem(
    sem: &Semantic<'_>,
    has_eval: bool,
    e: &Expression<'_>,
) -> Option<String> {
    if let Some(k) = static_key_name(e) {
        return Some(k);
    }
    if has_eval {
        return None;
    }
    let Expression::Identifier(id) = e.get_inner_expression() else {
        return None;
    };
    let scoping = sem.scoping();
    let sym = id
        .reference_id
        .get()
        .and_then(|r| scoping.get_reference(r).symbol_id())?;
    if scoping.symbol_is_mutated(sym) || scoping.symbol_redeclarations(sym).len() > 1 {
        return None;
    }
    let decl = sem.symbol_declaration(sym);
    let AstKind::VariableDeclarator(d) = decl.kind() else {
        return None;
    };
    let is_const = matches!(
        sem.nodes().parent_kind(decl.id()),
        AstKind::VariableDeclaration(vd) if vd.kind == VariableDeclarationKind::Const
    );
    if !is_const || !matches!(d.id, BindingPattern::BindingIdentifier(_)) {
        return None;
    }
    let k = static_key_name(d.init.as_ref()?)?;
    (!is_proto_write_key(&k)).then_some(k)
}

/// Whether `new_expr` is `new Proxy(this, { get(...) { ... } })` whose handler
/// is an inline object literal defining ONLY a `get` trap (no `set`,
/// `defineProperty`, `deleteProperty`, `setPrototypeOf`, `apply`, or `construct`).
fn is_ambient_readonly_proxy_new(sem: &Semantic<'_>, new_expr: &NewExpression<'_>) -> bool {
    if !is_unshadowed_global(sem, new_expr.callee.get_inner_expression(), "Proxy")
        || new_expr.arguments.len() != 2
    {
        return false;
    }
    if !new_expr.arguments[0]
        .as_expression()
        .is_some_and(|t| matches!(t.get_inner_expression(), Expression::ThisExpression(_)))
    {
        return false;
    }
    let Some(Expression::ObjectExpression(handler)) = new_expr.arguments[1]
        .as_expression()
        .map(Expression::get_inner_expression)
    else {
        return false;
    };
    if handler.properties.len() != 1 {
        return false;
    }
    match &handler.properties[0] {
        ObjectPropertyKind::MethodProperty(m) => {
            m.kind == oxc_ast::ast::ObjectMethodKind::Method
                && super::interp::key_name(&m.key).as_deref() == Some("get")
        }
        ObjectPropertyKind::ObjectProperty(p) => {
            super::interp::key_name(&p.key).as_deref() == Some("get")
                && matches!(
                    p.value.get_inner_expression(),
                    Expression::FunctionExpression(_) | Expression::ArrowFunctionExpression(_)
                )
        }
        ObjectPropertyKind::SpreadProperty(_) => false,
    }
}

/// Whether `call` passes `this` ONLY into formal parameters of a resolved
/// same-file or directly-imported `Function` that strictly reads static
/// properties on those parameters (never mutating, calling, or escaping them).
fn is_read_only_this_call(
    p: &Project<'_>,
    file_eval: &[bool],
    file: FileId,
    call: &CallExpression<'_>,
) -> bool {
    if file_eval[file]
        || call
            .arguments
            .iter()
            .any(|a| matches!(a, Argument::SpreadElement(_)))
    {
        return false;
    }
    let Expression::Identifier(callee_id) = call.callee.get_inner_expression() else {
        return false;
    };
    let sem = &p.files[file].semantic;
    let Some(sym) = callee_id
        .reference_id
        .get()
        .and_then(|r| sem.scoping().get_reference(r).symbol_id())
    else {
        return false;
    };
    let (target_file, target_sym) = if let Some(imp) = p.files[file].imports.get(&sym) {
        let ImportName::Named(name) = &imp.name else {
            return false;
        };
        let Some(target) = p.resolve(file, &imp.specifier) else {
            return false;
        };
        let Some(Export::Local(tsym)) = p.files[target].exports.get(name) else {
            return false;
        };
        (target, *tsym)
    } else {
        (file, sym)
    };
    if file_eval[target_file] {
        return false;
    }
    let target_sem = &p.files[target_file].semantic;
    let scoping = target_sem.scoping();
    if scoping.symbol_is_mutated(target_sym) || scoping.symbol_redeclarations(target_sym).len() > 1
    {
        return false;
    }
    let AstKind::Function(f) = target_sem.symbol_declaration(target_sym).kind() else {
        return false;
    };
    if f.body.is_none() || f.params.rest.is_some() {
        return false;
    }
    for (idx, arg) in call.arguments.iter().enumerate() {
        let Some(expr) = arg.as_expression() else {
            return false;
        };
        if !expr_hands_this_with_sem(sem, file_eval[file], expr, 0) {
            continue;
        }
        if !matches!(expr.get_inner_expression(), Expression::ThisExpression(_)) {
            return false;
        }
        let Some(param) = f.params.items.get(idx) else {
            return false;
        };
        if param.initializer.is_some() {
            return false;
        }
        let Some(p_sym) = param
            .pattern
            .get_binding_identifier()
            .and_then(|id| id.symbol_id.get())
        else {
            return false;
        };
        if !param_is_strictly_read_only(target_sem, p_sym) {
            return false;
        }
    }
    true
}

/// Whether every value reference to `param_sym` is strictly a non-mutated,
/// non-callee `StaticMemberExpression` property read (`param.prop`) or a
/// read-only test (`!param`, `typeof param`, `param === null`).
fn param_is_strictly_read_only(sem: &Semantic<'_>, param_sym: SymbolId) -> bool {
    let scoping = sem.scoping();
    if scoping.symbol_is_mutated(param_sym) || scoping.symbol_redeclarations(param_sym).len() > 1 {
        return false;
    }
    let nodes = sem.nodes();
    for r in scoping.get_resolved_references(param_sym) {
        if r.is_write() {
            return false;
        }
        if !r.is_value() {
            continue;
        }
        let (cur, parent) = skip_transparent_up(sem, r.node_id());
        if parent == cur {
            return false;
        }
        if is_read_only_use(sem, cur, parent, true) {
            continue;
        }
        let cur_span = nodes.kind(cur).span();
        let AstKind::StaticMemberExpression(m) = nodes.kind(parent) else {
            return false;
        };
        if m.object.span() != cur_span {
            return false;
        }
        let prop = m.property.name.as_str();
        if is_object_proto_key(prop) {
            return false;
        }
        let (next_node, next_par) = skip_transparent_up(sem, parent);
        if is_member_write_site(sem, next_node, next_par)
            || is_call_or_tag_callee(sem, next_node, next_par)
        {
            return false;
        }
    }
    true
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

/// Whether writing `prop` onto `target` mutates `__proto__` or a built-in
/// prototype (`Object.prototype`, `Array.prototype`, `Promise.prototype`, etc.)
/// rather than assigning `CustomError.prototype = Object.create(Error.prototype)`.
fn is_builtin_proto_mutation(target: &Expression<'_>, prop: &str) -> bool {
    const BUILTIN_CTORS: &[&str] = &[
        "Object",
        "Array",
        "Number",
        "Promise",
        "String",
        "Boolean",
        "Function",
        "Date",
        "Error",
        "TypeError",
        "RangeError",
        "Decimal",
        "Map",
        "Set",
        "RegExp",
        "Symbol",
        "BigInt",
        "globalThis",
        "window",
        "global",
    ];
    if prop == "__proto__" {
        return true;
    }
    let inner = target.get_inner_expression();
    if prop == "prototype" {
        return match inner {
            Expression::Identifier(id) => BUILTIN_CTORS.contains(&id.name.as_str()),
            _ => true,
        };
    }
    // `target` is itself `<obj>.prototype` or `<obj>.__proto__`.
    if let Some(m) = inner.as_member_expression() {
        let member_key = match m {
            MemberExpression::StaticMemberExpression(s) => {
                Some(s.property.name.as_str().to_owned())
            }
            MemberExpression::ComputedMemberExpression(c) => static_key_name(&c.expression),
            MemberExpression::PrivateFieldExpression(_) => None,
        };
        if member_key.as_deref() == Some("__proto__") {
            return true;
        }
        if member_key.as_deref() == Some("prototype") {
            return match m.object().get_inner_expression() {
                Expression::Identifier(id) => BUILTIN_CTORS.contains(&id.name.as_str()),
                _ => true,
            };
        }
    }
    false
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
    if class.id.as_ref().is_some_and(|id| {
        p.config
            .transactions
            .ambient
            .iter()
            .any(|a| a == id.name.as_str())
    }) {
        return None;
    }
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

fn is_object_pattern_rest_binding(pat: &BindingPattern<'_>, sym: SymbolId) -> bool {
    match pat {
        BindingPattern::ObjectPattern(o) => {
            if let Some(rest) = &o.rest
                && let BindingPattern::BindingIdentifier(id) = &rest.argument
                && id.symbol_id.get() == Some(sym)
            {
                return true;
            }
            o.properties
                .iter()
                .any(|p| is_object_pattern_rest_binding(&p.value, sym))
        }
        BindingPattern::ArrayPattern(a) => {
            a.elements
                .iter()
                .flatten()
                .any(|el| is_object_pattern_rest_binding(el, sym))
                || a.rest
                    .as_ref()
                    .is_some_and(|r| is_object_pattern_rest_binding(&r.argument, sym))
        }
        BindingPattern::AssignmentPattern(a) => is_object_pattern_rest_binding(&a.left, sym),
        BindingPattern::BindingIdentifier(_) => false,
    }
}

fn is_null_or_undefined_expr(sem: &Semantic<'_>, e: &Expression<'_>) -> bool {
    match e.get_inner_expression() {
        Expression::NullLiteral(_) => true,
        Expression::Identifier(id) if id.name == "undefined" => id
            .reference_id
            .get()
            .is_some_and(|r| sem.scoping().get_reference(r).symbol_id().is_none()),
        _ => false,
    }
}

/// Whether `key_expr` is guaranteed to evaluate to a finite number (safe for
/// owned arrays without hitting `Array.prototype` string methods like `"map"`).
fn is_numeric_index_key(
    p: &Project<'_>,
    file: FileId,
    sem: &Semantic<'_>,
    symbol_tampered: bool,
    key_expr: &Expression<'_>,
) -> bool {
    match key_expr.get_inner_expression() {
        Expression::NumericLiteral(n) => n.value.is_finite(),
        Expression::Identifier(id) => is_numeric_key_identifier(p, file, sem, symbol_tampered, id),
        _ => false,
    }
}

fn is_numeric_key_identifier(
    p: &Project<'_>,
    file: FileId,
    sem: &Semantic<'_>,
    symbol_tampered: bool,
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
    if matches!(
        sem.nodes().kind(sem.nodes().parent_id(decl.id())),
        AstKind::VariableDeclaration(vd) if vd.kind == VariableDeclarationKind::Var
    ) {
        return false;
    }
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
            return is_safe_literal_array_kind(p, file, sem, symbol_tampered, &for_of.right, true);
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
    symbol_tampered: bool,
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
        Expression::Identifier(id) => is_safe_key_identifier(p, file, sem, symbol_tampered, id),
        _ => false,
    }
}

fn is_safe_key_identifier(
    p: &Project<'_>,
    file: FileId,
    sem: &Semantic<'_>,
    symbol_tampered: bool,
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
    if matches!(
        sem.nodes().kind(sem.nodes().parent_id(decl.id())),
        AstKind::VariableDeclaration(vd) if vd.kind == VariableDeclarationKind::Var
    ) {
        return false;
    }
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
            return is_safe_literal_array_kind(p, file, sem, symbol_tampered, &for_of.right, false);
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
    symbol_tampered: bool,
    expr: &Expression<'_>,
    numeric_only: bool,
) -> bool {
    if symbol_tampered {
        return false;
    }
    let check_elem =
        |f: FileId, s: &Semantic<'_>, e: &Expression<'_>| match e.get_inner_expression() {
            Expression::NumericLiteral(n) => n.value.is_finite(),
            Expression::StringLiteral(st) if !numeric_only => {
                st.value.as_str().is_some_and(|k| !is_object_proto_key(k))
            }
            Expression::StaticMemberExpression(m) if !numeric_only => {
                is_safe_ts_enum_expr(p, f, s, &m.object, 0)
            }
            _ => false,
        };
    let check_arr = |f: FileId, s: &Semantic<'_>, a: &oxc_ast::ast::ArrayExpression<'_>| {
        a.elements.iter().all(|el| match el {
            oxc_ast::ast::ArrayExpressionElement::SpreadElement(_)
            | oxc_ast::ast::ArrayExpressionElement::Elision(_) => false,
            other => other.as_expression().is_some_and(|e| check_elem(f, s, e)),
        })
    };
    match expr.get_inner_expression() {
        Expression::ArrayExpression(a) => check_arr(file, sem, a),
        Expression::CallExpression(c) if !numeric_only => {
            is_object_values_of_safe_enum(p, file, sem, c)
        }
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
            let Some(init) = d.init.as_ref().map(Expression::get_inner_expression) else {
                return false;
            };
            let init_ok = match init {
                Expression::ArrayExpression(a) => check_arr(file, sem, a),
                Expression::CallExpression(c) if !numeric_only => {
                    is_object_values_of_safe_enum(p, file, sem, c)
                }
                _ => false,
            };
            if !init_ok {
                return false;
            }
            // Ensure the array is never mutated or aliased anywhere in this file.
            array_binding_refs_read_only(p, file, sem, sym, 0)
        }
        _ => false,
    }
}

fn is_object_values_of_safe_enum(
    p: &Project<'_>,
    file: FileId,
    sem: &Semantic<'_>,
    c: &CallExpression<'_>,
) -> bool {
    let Expression::StaticMemberExpression(m) = c.callee.get_inner_expression() else {
        return false;
    };
    m.property.name == "values"
        && is_unshadowed_global(sem, &m.object, "Object")
        && c.arguments.len() == 1
        && c.arguments[0]
            .as_expression()
            .is_some_and(|arg| is_safe_ts_enum_expr(p, file, sem, arg, 0))
}

fn is_safe_ts_enum_expr(
    p: &Project<'_>,
    file: FileId,
    sem: &Semantic<'_>,
    expr: &Expression<'_>,
    depth: u32,
) -> bool {
    if depth > 8 {
        return false;
    }
    let Expression::Identifier(id) = expr.get_inner_expression() else {
        return false;
    };
    let Some((target_file, target_sym)) = resolve_const_binding(p, file, sem, id, 0) else {
        return false;
    };
    let tsem = &p.files[target_file].semantic;
    if tsem.scoping().symbol_is_mutated(target_sym)
        || tsem.scoping().symbol_redeclarations(target_sym).len() > 1
    {
        return false;
    }
    let AstKind::TSEnumDeclaration(en) = tsem.symbol_declaration(target_sym).kind() else {
        return false;
    };
    let members_safe = !en.declare
        && en.body.members.iter().all(|mem| {
            // Numeric TS enums emit reverse mappings (`Enum[0] = "memberName"`),
            // so `Object.values(Enum)` yields member names too; reject any
            // member whose own name is an `Object.prototype` key.
            let name_safe = match &mem.id {
                oxc_ast::ast::TSEnumMemberName::Identifier(id) => {
                    !is_object_proto_key(id.name.as_str())
                }
                oxc_ast::ast::TSEnumMemberName::String(s)
                | oxc_ast::ast::TSEnumMemberName::ComputedString(s) => {
                    s.value.as_str().is_some_and(|k| !is_object_proto_key(k))
                }
                oxc_ast::ast::TSEnumMemberName::ComputedTemplateString(t)
                    if t.expressions.is_empty() && t.quasis.len() == 1 =>
                {
                    t.quasis[0]
                        .value
                        .cooked
                        .as_ref()
                        .and_then(|s| s.as_str())
                        .is_some_and(|k| !is_object_proto_key(k))
                }
                _ => false,
            };
            name_safe
                && match &mem.initializer {
                    None => true,
                    Some(init) => match init.get_inner_expression() {
                        Expression::StringLiteral(s) => {
                            s.value.as_str().is_some_and(|k| !is_object_proto_key(k))
                        }
                        Expression::NumericLiteral(n) => n.value.is_finite(),
                        _ => false,
                    },
                }
        });
    members_safe && enum_binding_is_read_only_across_project(p, target_file, target_sym)
}

fn file_reexports_target_file(
    p: &Project<'_>,
    from: FileId,
    target_file: FileId,
    depth: u32,
) -> bool {
    if from == target_file {
        return true;
    }
    if depth > 12 {
        return false;
    }
    if p.files[from]
        .star_exports
        .iter()
        .filter_map(|s| p.resolve(from, s))
        .any(|next| file_reexports_target_file(p, next, target_file, depth + 1))
    {
        return true;
    }
    p.files[from].exports.values().any(|exp| match exp {
        Export::From { specifier, .. } => p
            .resolve(from, specifier)
            .is_some_and(|next| file_reexports_target_file(p, next, target_file, depth + 1)),
        Export::Local(_) => false,
    })
}

fn enum_binding_is_read_only_across_project(
    p: &Project<'_>,
    target_file: FileId,
    target_sym: SymbolId,
) -> bool {
    let check_refs = |file: FileId, sem: &Semantic<'_>, sym: SymbolId| -> bool {
        let nodes = sem.nodes();
        sem.scoping().get_resolved_references(sym).all(|r| {
            if r.is_write() {
                return false;
            }
            if !r.is_value() {
                return true;
            }
            let (cur, par) = skip_transparent_up(sem, r.node_id());
            let cur_span = nodes.kind(cur).span();
            match nodes.kind(par) {
                AstKind::StaticMemberExpression(m) if m.object.span() == cur_span => {
                    let (next_node, next_par) = skip_transparent_up(sem, par);
                    !is_member_write_site(sem, next_node, next_par)
                }
                AstKind::CallExpression(c) => {
                    if let Expression::StaticMemberExpression(m) = c.callee.get_inner_expression()
                        && m.property.name == "values"
                        && is_unshadowed_global(sem, &m.object, "Object")
                        && c.arguments.len() == 1
                        && c.arguments[0]
                            .as_expression()
                            .is_some_and(|e| e.span() == cur_span)
                    {
                        return true;
                    }
                    // Allow `@IsEnum(MyEnum)` decorator from `class-validator`.
                    if matches!(nodes.parent_kind(par), AstKind::Decorator(_))
                        && let Expression::Identifier(id) = c.callee.get_inner_expression()
                        && let Some(csym) = id
                            .reference_id
                            .get()
                            .and_then(|r| sem.scoping().get_reference(r).symbol_id())
                        && p.files[file]
                            .imports
                            .get(&csym)
                            .is_some_and(|imp| imp.specifier == "class-validator")
                    {
                        return true;
                    }
                    false
                }
                // Allow `@ApiProperty({ enum: MyEnum })` decorator from `@nestjs/swagger`.
                AstKind::ObjectProperty(prop)
                    if prop.value.span() == cur_span
                        && prop.key.is_specific_static_name("enum") =>
                {
                    let obj_id = nodes.parent_id(par);
                    let AstKind::ObjectExpression(obj) = nodes.kind(obj_id) else {
                        return false;
                    };
                    let call_id = nodes.parent_id(obj_id);
                    let AstKind::CallExpression(call) = nodes.kind(call_id) else {
                        return false;
                    };
                    if !call
                        .arguments
                        .iter()
                        .any(|a| a.as_expression().is_some_and(|e| e.span() == obj.span))
                        || !matches!(nodes.parent_kind(call_id), AstKind::Decorator(_))
                    {
                        return false;
                    }
                    let Expression::Identifier(id) = call.callee.get_inner_expression() else {
                        return false;
                    };
                    let Some(csym) = id
                        .reference_id
                        .get()
                        .and_then(|r| sem.scoping().get_reference(r).symbol_id())
                    else {
                        return false;
                    };
                    p.files[file]
                        .imports
                        .get(&csym)
                        .is_some_and(|imp| imp.specifier == "@nestjs/swagger")
                }
                _ => false,
            }
        })
    };
    if !check_refs(target_file, &p.files[target_file].semantic, target_sym) {
        return false;
    }
    if !is_exported_symbol(p, target_file, target_sym) {
        return true;
    }
    for (f, src) in p.files.iter().enumerate() {
        for (&sym, imp) in &src.imports {
            let Some(resolved_file) = p.resolve(f, &imp.specifier) else {
                continue;
            };
            match &imp.name {
                ImportName::Named(n) => {
                    if resolve_exported_sym(p, resolved_file, n, 0)
                        == Some((target_file, target_sym))
                        && !check_refs(f, &src.semantic, sym)
                    {
                        return false;
                    }
                }
                ImportName::Namespace => {
                    if src
                        .semantic
                        .scoping()
                        .get_resolved_references(sym)
                        .any(|r| r.is_value())
                        && file_reexports_target_file(p, resolved_file, target_file, 0)
                    {
                        return false;
                    }
                }
                ImportName::Default => {}
            }
        }
    }
    true
}

fn resolve_const_binding(
    p: &Project<'_>,
    file: FileId,
    sem: &Semantic<'_>,
    id: &IdentifierReference<'_>,
    depth: u32,
) -> Option<(FileId, SymbolId)> {
    if depth > 12 {
        return None;
    }
    let sym = id
        .reference_id
        .get()
        .and_then(|r| sem.scoping().get_reference(r).symbol_id())?;
    if let Some(imp) = p.files[file].imports.get(&sym) {
        let ImportName::Named(name) = &imp.name else {
            return None;
        };
        let target = p.resolve(file, &imp.specifier)?;
        resolve_exported_sym(p, target, name, depth + 1)
    } else {
        Some((file, sym))
    }
}

fn resolve_exported_sym(
    p: &Project<'_>,
    file: FileId,
    name: &str,
    depth: u32,
) -> Option<(FileId, SymbolId)> {
    if depth > 12 {
        return None;
    }
    if let Some(exp) = p.files[file].exports.get(name) {
        return match exp {
            Export::Local(sym) => Some((file, *sym)),
            Export::From { specifier, name } => {
                let ImportName::Named(next_name) = name else {
                    return None;
                };
                let target = p.resolve(file, specifier)?;
                resolve_exported_sym(p, target, next_name, depth + 1)
            }
        };
    }
    let mut found = None;
    for spec in &p.files[file].star_exports {
        let Some(target) = p.resolve(file, spec) else {
            continue;
        };
        if let Some(res) = resolve_exported_sym(p, target, name, depth + 1) {
            if found.is_some() && found != Some(res) {
                return None;
            }
            found = Some(res);
        }
    }
    found
}

fn array_binding_refs_read_only(
    p: &Project<'_>,
    file: FileId,
    sem: &Semantic<'_>,
    sym: SymbolId,
    depth: u32,
) -> bool {
    if depth > 4 {
        return false;
    }
    let nodes = sem.nodes();
    sem.scoping().get_resolved_references(sym).all(|r| {
        if r.is_write() {
            return false;
        }
        if !r.is_value() {
            return true;
        }
        let (cur, par) = skip_transparent_up(sem, r.node_id());
        let cur_span = nodes.kind(cur).span();
        match nodes.kind(par) {
            AstKind::ForOfStatement(f) => f.right.span() == cur_span,
            // `[...ARR, extra]` copies elements into a new array without exposing `ARR`.
            AstKind::SpreadElement(_) => {
                matches!(nodes.parent_kind(par), AstKind::ArrayExpression(_))
            }
            AstKind::StaticMemberExpression(m) if m.object.span() == cur_span => {
                let (next_node, next_par) = skip_transparent_up(sem, par);
                let next_span = nodes.kind(next_node).span();
                match m.property.name.as_str() {
                    "length" => !is_member_write_site(sem, next_node, next_par),
                    "includes" | "indexOf" | "slice" => {
                        matches!(
                            nodes.kind(next_par),
                            AstKind::CallExpression(c) if c.callee.span() == next_span
                        )
                    }
                    // Reject callbacks with >2 params or rest params so the 3rd
                    // `(element, index, array)` argument cannot escape `ARR`.
                    "map" | "flatMap" | "filter" | "some" | "every" | "forEach" | "find" => {
                        matches!(
                            nodes.kind(next_par),
                            AstKind::CallExpression(c)
                                if c.callee.span() == next_span
                                    && c.arguments.len() == 1
                                    && c.arguments[0].as_expression().is_some_and(|arg| {
                                        matches!(
                                            arg.get_inner_expression(),
                                            Expression::ArrowFunctionExpression(af)
                                                if af.params.items.len() <= 2
                                                    && af.params.rest.is_none()
                                        )
                                    })
                        )
                    }
                    _ => false,
                }
            }
            AstKind::NewExpression(n)
                if is_unshadowed_global(sem, &n.callee, "Set")
                    && n.arguments.len() == 1
                    && n.arguments[0]
                        .as_expression()
                        .is_some_and(|e| e.span() == cur_span) =>
            {
                true
            }
            // Local `const xs = cond ? [...] : ARR;` where `xs` is itself read-only.
            AstKind::ConditionalExpression(c)
                if c.consequent.span() == cur_span || c.alternate.span() == cur_span =>
            {
                let (_, cpar) = skip_transparent_up(sem, par);
                if let AstKind::VariableDeclarator(vd) = nodes.kind(cpar)
                    && let BindingPattern::BindingIdentifier(bi) = &vd.id
                    && let Some(alias_sym) = bi.symbol_id.get()
                    && !sem.scoping().symbol_is_mutated(alias_sym)
                    && sem.scoping().symbol_redeclarations(alias_sym).len() <= 1
                    && !is_exported_symbol(p, file, alias_sym)
                {
                    array_binding_refs_read_only(p, file, sem, alias_sym, depth + 1)
                } else {
                    false
                }
            }
            _ => false,
        }
    })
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

/// Whether `e` hands `this` (directly, through TS wrappers, immutable local
/// aliases like `const self = this`, or inside an object/array/conditional/
/// logical/sequence/spread expression, stopping at member reads like `this.id`).
fn expr_hands_this_with_sem(
    sem: &Semantic<'_>,
    has_eval: bool,
    e: &Expression<'_>,
    depth: u32,
) -> bool {
    if depth > 6 {
        return false;
    }
    match e.get_inner_expression() {
        Expression::ThisExpression(_) => true,
        Expression::Identifier(id) if !has_eval => {
            let scoping = sem.scoping();
            let Some(sym) = id
                .reference_id
                .get()
                .and_then(|r| scoping.get_reference(r).symbol_id())
            else {
                return false;
            };
            if scoping.symbol_is_mutated(sym) || scoping.symbol_redeclarations(sym).len() > 1 {
                return false;
            }
            let decl = sem.symbol_declaration(sym);
            let AstKind::VariableDeclarator(d) = decl.kind() else {
                return false;
            };
            if !matches!(d.id, BindingPattern::BindingIdentifier(_)) {
                return false;
            }
            d.init
                .as_ref()
                .is_some_and(|init| expr_hands_this_with_sem(sem, has_eval, init, depth + 1))
        }
        Expression::ObjectExpression(o) => o.properties.iter().any(|p| match p {
            ObjectPropertyKind::ObjectProperty(prop) => {
                expr_hands_this_with_sem(sem, has_eval, &prop.value, depth + 1)
            }
            ObjectPropertyKind::SpreadProperty(s) => {
                expr_hands_this_with_sem(sem, has_eval, &s.argument, depth + 1)
            }
            ObjectPropertyKind::MethodProperty(_) => false,
        }),
        Expression::ArrayExpression(a) => a.elements.iter().any(|el| match el {
            oxc_ast::ast::ArrayExpressionElement::SpreadElement(s) => {
                expr_hands_this_with_sem(sem, has_eval, &s.argument, depth + 1)
            }
            oxc_ast::ast::ArrayExpressionElement::Elision(_) => false,
            other => other
                .as_expression()
                .is_some_and(|ex| expr_hands_this_with_sem(sem, has_eval, ex, depth + 1)),
        }),
        Expression::ConditionalExpression(c) => {
            expr_hands_this_with_sem(sem, has_eval, &c.consequent, depth + 1)
                || expr_hands_this_with_sem(sem, has_eval, &c.alternate, depth + 1)
        }
        Expression::LogicalExpression(l) => {
            expr_hands_this_with_sem(sem, has_eval, &l.left, depth + 1)
                || expr_hands_this_with_sem(sem, has_eval, &l.right, depth + 1)
        }
        Expression::SequenceExpression(s) => s
            .expressions
            .last()
            .is_some_and(|ex| expr_hands_this_with_sem(sem, has_eval, ex, depth + 1)),
        Expression::AssignmentExpression(a) => {
            expr_hands_this_with_sem(sem, has_eval, &a.right, depth + 1)
        }
        Expression::AwaitExpression(a) => {
            expr_hands_this_with_sem(sem, has_eval, &a.argument, depth + 1)
        }
        _ => false,
    }
}

/// Whether `this` is handed through any argument.
fn hands_this_with_sem(sem: &Semantic<'_>, has_eval: bool, args: &[Argument<'_>]) -> bool {
    args.iter().any(|a| match a {
        Argument::SpreadElement(s) => expr_hands_this_with_sem(sem, has_eval, &s.argument, 0),
        other => other
            .as_expression()
            .is_some_and(|e| expr_hands_this_with_sem(sem, has_eval, e, 0)),
    })
}

/// `Reflect.<name>`, also through `globalThis.Reflect`.
fn is_reflect(m: &MemberExpression<'_>, name: &str) -> bool {
    member_static_name(m).as_deref() == Some(name) && is_reflect_obj(m.object())
}

fn is_reflect_obj(e: &Expression<'_>) -> bool {
    let object = e.get_inner_expression();
    object.is_specific_id("Reflect")
        || object
            .as_member_expression()
            .and_then(member_static_name)
            .as_deref()
            == Some("Reflect")
}

fn is_object_global(sem: &Semantic<'_>, e: &Expression<'_>) -> bool {
    let object = e.get_inner_expression();
    is_unshadowed_global(sem, object, "Object")
        || object
            .as_member_expression()
            .and_then(member_static_name)
            .as_deref()
            == Some("Object")
}

fn is_unshadowed_typed_array_global(sem: &Semantic<'_>, e: &Expression<'_>) -> bool {
    const NAMES: &[&str] = &[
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
    NAMES.iter().any(|g| is_unshadowed_global(sem, e, g))
}

/// Static property name from a `MemberExpression` (`a.b`, `a['b']`, ``a[`b`]``).
fn member_static_name(m: &MemberExpression<'_>) -> Option<String> {
    match m {
        MemberExpression::StaticMemberExpression(s) => Some(s.property.name.as_str().to_owned()),
        MemberExpression::ComputedMemberExpression(c) => static_key_name(&c.expression),
        MemberExpression::PrivateFieldExpression(_) => None,
    }
}

fn member_static_or_private_name(m: &MemberExpression<'_>) -> Option<String> {
    match m {
        MemberExpression::PrivateFieldExpression(p) => Some(format!("#{}", p.field.name)),
        other => member_static_name(other),
    }
}

fn property_key_static_or_private_name(key: &PropertyKey<'_>) -> Option<String> {
    match key {
        PropertyKey::PrivateIdentifier(p) => Some(format!("#{}", p.name)),
        other => super::interp::key_name(other),
    }
}

fn is_numeric_or_special_method_name(name: &str) -> bool {
    matches!(name, "Infinity" | "-Infinity" | "NaN" | "undefined")
        || (!name.is_empty() && name.parse::<f64>().is_ok_and(f64::is_finite))
}

fn is_typed_array_global_name(name: &str) -> bool {
    matches!(
        name,
        "Int8Array"
            | "Uint8Array"
            | "Uint8ClampedArray"
            | "Int16Array"
            | "Uint16Array"
            | "Int32Array"
            | "Uint32Array"
            | "Float32Array"
            | "Float64Array"
            | "BigInt64Array"
            | "BigUint64Array"
            | "Float16Array"
    )
}

fn is_audit_dangerous_prop(name: &str) -> bool {
    is_typed_array_global_name(name)
        || matches!(
            name,
            "call"
                | "apply"
                | "bind"
                | "prototype"
                | "__proto__"
                | "constructor"
                | "eval"
                | "Function"
                | "Proxy"
                | "Reflect"
                | "Object"
                | "JSON"
                | "Array"
                | "get"
                | "construct"
                | "defineProperty"
                | "defineProperties"
                | "getOwnPropertyDescriptor"
                | "getOwnPropertyDescriptors"
                | "getPrototypeOf"
                | "setPrototypeOf"
                | "__defineGetter__"
                | "__defineSetter__"
                | "__lookupGetter__"
                | "__lookupSetter__"
                | "forEach"
                | "map"
                | "filter"
                | "some"
                | "every"
                | "find"
                | "findIndex"
                | "findLast"
                | "findLastIndex"
                | "flatMap"
                | "from"
                | "fromAsync"
                | "stringify"
                | "parse"
                | "create"
        )
}

fn is_audit_dangerous_member_prop(name: &str) -> bool {
    is_typed_array_global_name(name)
        || matches!(
            name,
            "call"
                | "apply"
                | "bind"
                | "eval"
                | "Function"
                | "Proxy"
                | "Reflect"
                | "Object"
                | "JSON"
                | "Array"
                | "defineProperty"
                | "defineProperties"
                | "getOwnPropertyDescriptor"
                | "getOwnPropertyDescriptors"
                | "getPrototypeOf"
                | "setPrototypeOf"
                | "__defineGetter__"
                | "__defineSetter__"
                | "__lookupGetter__"
                | "__lookupSetter__"
        )
}

fn is_audit_dangerous_destructure_prop(name: &str) -> bool {
    is_typed_array_global_name(name)
        || matches!(
            name,
            "call"
                | "apply"
                | "bind"
                | "prototype"
                | "__proto__"
                | "constructor"
                | "eval"
                | "Function"
                | "Proxy"
                | "Reflect"
                | "Object"
                | "JSON"
                | "Array"
                | "defineProperty"
                | "defineProperties"
                | "getOwnPropertyDescriptor"
                | "getOwnPropertyDescriptors"
                | "getPrototypeOf"
                | "setPrototypeOf"
                | "__defineGetter__"
                | "__defineSetter__"
                | "__lookupGetter__"
                | "__lookupSetter__"
                | "forEach"
                | "map"
                | "filter"
                | "some"
                | "every"
                | "find"
                | "findIndex"
                | "findLast"
                | "findLastIndex"
                | "flatMap"
                | "from"
                | "fromAsync"
                | "stringify"
                | "parse"
        )
}

fn is_thisarg_or_json_method(name: &str) -> bool {
    matches!(
        name,
        "forEach"
            | "map"
            | "filter"
            | "some"
            | "every"
            | "find"
            | "findIndex"
            | "findLast"
            | "findLastIndex"
            | "flatMap"
            | "from"
            | "fromAsync"
            | "stringify"
            | "parse"
    )
}

/// Whether a local plain binding `sym` cannot have had its `[[Prototype]]`
/// mutated to a class instance via `sym[k] = obj` (when `k === '__proto__'`),
/// `Object.assign(sym, ...)`, or escaping to an external call (`attachProto(sym, ...)`).
/// Only `Object.freeze(...)` is non-extensible; `Object.create(null)` is still
/// extensible so its references are checked too (#130 R2 F5).
fn sym_is_proto_safe(
    p: &Project<'_>,
    file: FileId,
    sem: &Semantic<'_>,
    sym: SymbolId,
    is_null_proto: bool,
    relied_global_props: &mut HashSet<&'static str>,
) -> bool {
    let scoping = sem.scoping();
    if scoping.symbol_redeclarations(sym).len() > 1 {
        return false;
    }
    let decl_node = sem.symbol_declaration(sym);
    let AstKind::VariableDeclarator(d) = decl_node.kind() else {
        return false;
    };
    if !scoping.symbol_is_mutated(sym)
        && let Some(init) = &d.init
        && is_frozen_plain_const(sem, init)
    {
        return true;
    }
    let (decl_callable, decl_is_generator) = enclosing_callable(sem, decl_node.id());
    let allow_return = !decl_is_generator
        && scoping
            .get_resolved_references(sym)
            .all(|r| enclosing_callable(sem, r.node_id()).0 == decl_callable);
    let nodes = sem.nodes();
    for r in scoping.get_resolved_references(sym) {
        let (cur, par) = skip_transparent_up(sem, r.node_id());
        let cur_span = nodes.kind(cur).span();
        if r.is_write() {
            return false;
        }
        if is_read_only_use(sem, cur, par, true) {
            continue;
        }
        if allow_return && is_direct_return_use(sem, cur, par) {
            continue;
        }
        match nodes.kind(par) {
            AstKind::StaticMemberExpression(m) if m.object.span() == cur_span => {
                if m.property.name == "__proto__" {
                    return false;
                }
            }
            AstKind::ComputedMemberExpression(m) if m.object.span() == cur_span => {
                let (m_cur, m_par) = skip_transparent_up(sem, par);
                if is_member_write_site(sem, m_cur, m_par) && !is_null_proto {
                    let safe_key = is_safe_index_key(p, file, sem, true, &m.expression)
                        || is_guaranteed_numeric_key(
                            p,
                            file,
                            sem,
                            &m.expression,
                            relied_global_props,
                            0,
                        );
                    let non_class_rhs = match nodes.kind(m_par) {
                        AstKind::UpdateExpression(_) => true,
                        AstKind::AssignmentExpression(a)
                            if a.left.span() == nodes.kind(m_cur).span() =>
                        {
                            is_guaranteed_non_class_rhs(&a.right)
                        }
                        _ => false,
                    };
                    if !safe_key && !non_class_rhs {
                        return false;
                    }
                }
            }
            AstKind::SpreadElement(_) => {}
            AstKind::CallExpression(c)
                if is_read_only_object_call(sem, c, cur_span, relied_global_props) => {}
            _ => return false,
        }
    }
    true
}

fn is_frozen_plain_const(sem: &Semantic<'_>, e: &Expression<'_>) -> bool {
    matches!(
        e.get_inner_expression(),
        Expression::CallExpression(c)
            if matches!(
                c.callee.get_inner_expression(),
                Expression::StaticMemberExpression(m)
                    if m.property.name == "freeze"
                        && is_unshadowed_global(sem, &m.object, "Object")
            ) && c.arguments.len() == 1
    )
}

/// Whether `e` is guaranteed to evaluate to a JS number (finite number,
/// `NaN`, or `+/-Infinity`) — can NEVER evaluate to `"constructor"`,
/// `"__proto__"`, `"forEach"`, `"__lookupGetter__"`, or any eligible
/// ordinary method name (#130 R1 F6, R2 F3).
fn is_guaranteed_numeric_key(
    p: &Project<'_>,
    file: FileId,
    sem: &Semantic<'_>,
    e: &Expression<'_>,
    relied_global_props: &mut HashSet<&'static str>,
    depth: u32,
) -> bool {
    if depth > 4 {
        return false;
    }
    if is_numeric_index_key(p, file, sem, true, e) {
        return true;
    }
    match e.get_inner_expression() {
        Expression::UnaryExpression(u) => matches!(
            u.operator,
            UnaryOperator::UnaryPlus | UnaryOperator::UnaryNegation | UnaryOperator::BitwiseNot
        ),
        Expression::BinaryExpression(b) => matches!(
            b.operator,
            BinaryOperator::Subtraction
                | BinaryOperator::Multiplication
                | BinaryOperator::Division
                | BinaryOperator::Remainder
                | BinaryOperator::Exponential
                | BinaryOperator::ShiftLeft
                | BinaryOperator::ShiftRight
                | BinaryOperator::ShiftRightZeroFill
                | BinaryOperator::BitwiseOR
                | BinaryOperator::BitwiseXOR
                | BinaryOperator::BitwiseAnd
        ),
        Expression::CallExpression(c) => {
            if let Expression::StaticMemberExpression(m) = c.callee.get_inner_expression()
                && is_unshadowed_global(sem, &m.object, "Math")
            {
                const MATH_NUM_FNS: &[&str] = &[
                    "floor", "ceil", "round", "trunc", "abs", "min", "max", "random",
                ];
                if let Some(&fn_name) = MATH_NUM_FNS
                    .iter()
                    .find(|&&f| f == m.property.name.as_str())
                {
                    relied_global_props.insert("Math");
                    relied_global_props.insert(fn_name);
                    return true;
                }
            }
            false
        }
        Expression::Identifier(id) => {
            let scoping = sem.scoping();
            let Some(sym) = id
                .reference_id
                .get()
                .and_then(|r| scoping.get_reference(r).symbol_id())
            else {
                return false;
            };
            if scoping.symbol_redeclarations(sym).len() > 1 {
                return false;
            }
            let decl = sem.symbol_declaration(sym);
            let AstKind::VariableDeclarator(d) = decl.kind() else {
                return false;
            };
            if matches!(
                sem.nodes().kind(sem.nodes().parent_id(decl.id())),
                AstKind::VariableDeclaration(vd) if vd.kind == VariableDeclarationKind::Var
            ) {
                return false;
            }
            let Some(init) = &d.init else {
                return false;
            };
            if !is_guaranteed_numeric_key(p, file, sem, init, relied_global_props, depth + 1) {
                return false;
            }
            if !scoping.symbol_is_mutated(sym) {
                return true;
            }
            let nodes = sem.nodes();
            scoping.get_resolved_references(sym).all(|r| {
                if !r.is_write() {
                    return true;
                }
                let node = r.node_id();
                let span = nodes.kind(node).span();
                let parent = nodes.parent_id(node);
                match nodes.kind(parent) {
                    AstKind::UpdateExpression(_) => true,
                    AstKind::AssignmentExpression(a) if a.left.span() == span => match a.operator {
                        AssignmentOperator::Subtraction
                        | AssignmentOperator::Multiplication
                        | AssignmentOperator::Division
                        | AssignmentOperator::Remainder
                        | AssignmentOperator::Exponential
                        | AssignmentOperator::ShiftLeft
                        | AssignmentOperator::ShiftRight
                        | AssignmentOperator::ShiftRightZeroFill
                        | AssignmentOperator::BitwiseOR
                        | AssignmentOperator::BitwiseXOR
                        | AssignmentOperator::BitwiseAnd => true,
                        AssignmentOperator::Assign => is_guaranteed_numeric_key(
                            p,
                            file,
                            sem,
                            &a.right,
                            relied_global_props,
                            depth + 1,
                        ),
                        _ => false,
                    },
                    _ => false,
                }
            })
        }
        _ => false,
    }
}

fn is_guaranteed_non_class_rhs(e: &Expression<'_>) -> bool {
    match e.get_inner_expression() {
        Expression::ArrayExpression(_) => true,
        Expression::ObjectExpression(o) => !obj_has_proto_key(o),
        Expression::NumericLiteral(_)
        | Expression::StringLiteral(_)
        | Expression::BooleanLiteral(_)
        | Expression::NullLiteral(_)
        | Expression::BigIntLiteral(_)
        | Expression::TemplateLiteral(_) => true,
        Expression::UnaryExpression(u) => matches!(
            u.operator,
            UnaryOperator::UnaryPlus
                | UnaryOperator::UnaryNegation
                | UnaryOperator::BitwiseNot
                | UnaryOperator::LogicalNot
                | UnaryOperator::Typeof
                | UnaryOperator::Void
        ),
        Expression::BinaryExpression(b) => matches!(
            b.operator,
            BinaryOperator::Addition
                | BinaryOperator::Subtraction
                | BinaryOperator::Multiplication
                | BinaryOperator::Division
                | BinaryOperator::Remainder
                | BinaryOperator::Exponential
                | BinaryOperator::ShiftLeft
                | BinaryOperator::ShiftRight
                | BinaryOperator::ShiftRightZeroFill
                | BinaryOperator::BitwiseOR
                | BinaryOperator::BitwiseXOR
                | BinaryOperator::BitwiseAnd
                | BinaryOperator::Equality
                | BinaryOperator::Inequality
                | BinaryOperator::StrictEquality
                | BinaryOperator::StrictInequality
                | BinaryOperator::LessThan
                | BinaryOperator::LessEqualThan
                | BinaryOperator::GreaterThan
                | BinaryOperator::GreaterEqualThan
        ),
        _ => false,
    }
}

fn is_read_only_object_call(
    sem: &Semantic<'_>,
    c: &CallExpression<'_>,
    arg_span: Span,
    relied_global_props: &mut HashSet<&'static str>,
) -> bool {
    if !c
        .arguments
        .iter()
        .any(|a| a.as_expression().is_some_and(|e| e.span() == arg_span))
    {
        return false;
    }
    let Expression::StaticMemberExpression(m) = c.callee.get_inner_expression() else {
        return false;
    };
    if is_unshadowed_global(sem, &m.object, "Object") {
        let prop = match m.property.name.as_str() {
            "keys" => "keys",
            "values" => "values",
            "entries" => "entries",
            "hasOwn" => "hasOwn",
            _ => return false,
        };
        relied_global_props.insert("Object");
        relied_global_props.insert(prop);
        return true;
    }
    if is_unshadowed_global(sem, &m.object, "Array") && m.property.name == "isArray" {
        relied_global_props.insert("Array");
        relied_global_props.insert("isArray");
        return true;
    }
    false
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

enum HeritageTarget<'a> {
    ProjectClass(FileId, &'a Class<'a>),
    External,
    Dynamic,
}

fn resolve_heritage_class<'a>(
    p: &Project<'a>,
    file_eval: &[bool],
    file: FileId,
    expr: &Expression<'a>,
    relied_global_props: &mut HashSet<&'static str>,
) -> HeritageTarget<'a> {
    const BUILTIN_BASE_CLASSES: &[&str] = &[
        "Error",
        "TypeError",
        "RangeError",
        "SyntaxError",
        "ReferenceError",
        "URIError",
        "EvalError",
        "AggregateError",
        "Array",
        "Map",
        "Set",
        "WeakMap",
        "WeakSet",
        "Date",
        "RegExp",
        "Promise",
        "EventTarget",
    ];
    let Expression::Identifier(id) = expr.get_inner_expression() else {
        return HeritageTarget::Dynamic;
    };
    let source = &p.files[file];
    let scoping = source.semantic.scoping();
    let Some(sym) = id
        .reference_id
        .get()
        .and_then(|r| scoping.get_reference(r).symbol_id())
    else {
        // Only treat known built-in JS base classes as external; any other
        // unshadowed global (`globalThis.PatcherGlobal = Patcher`) may alias a
        // project class (#130 R1 F10).
        if let Some(&builtin) = BUILTIN_BASE_CLASSES
            .iter()
            .find(|&&g| g == id.name.as_str())
        {
            relied_global_props.insert(builtin);
            return HeritageTarget::External;
        }
        return HeritageTarget::Dynamic;
    };
    if let Some(imp) = source.imports.get(&sym)
        && p.resolve(file, &imp.specifier).is_none()
    {
        // External package class (`PrismaClient`, `WorkerHost`, etc.).
        return HeritageTarget::External;
    }
    match resolve_project_class(p, file_eval, file, sym, 0) {
        Some((f, c)) => HeritageTarget::ProjectClass(f, c),
        None => HeritageTarget::Dynamic,
    }
}

fn resolve_project_class<'a>(
    p: &Project<'a>,
    file_eval: &[bool],
    file: FileId,
    sym: SymbolId,
    depth: u32,
) -> Option<(FileId, &'a Class<'a>)> {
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
        return resolve_exported_project_class(p, file_eval, target, export_name, depth + 1);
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
    Some((file, class))
}

fn resolve_exported_project_class<'a>(
    p: &Project<'a>,
    file_eval: &[bool],
    file: FileId,
    name: &str,
    depth: u32,
) -> Option<(FileId, &'a Class<'a>)> {
    if depth > 12 {
        return None;
    }
    match p.files[file].exports.get(name)? {
        Export::Local(sym) => resolve_project_class(p, file_eval, file, *sym, depth + 1),
        Export::From { specifier, name } => {
            let target = p.resolve(file, specifier)?;
            let next_name = match name {
                ImportName::Named(n) => n.as_str(),
                ImportName::Default => "default",
                ImportName::Namespace => return None,
            };
            resolve_exported_project_class(p, file_eval, target, next_name, depth + 1)
        }
    }
}

/// Whether `class` (and its project superclasses) satisfies
/// `class_always_returns_fresh_this` AND has no custom decorators on any
/// member (methods, constructors, getters/setters, parameters, properties, or
/// accessors), since custom member decorators receive `C.prototype` or `C`
/// (#130 R1 F5).
fn class_safe_for_ordinary_methods(
    p: &Project<'_>,
    file_eval: &[bool],
    file: FileId,
    class: &Class<'_>,
    depth: u32,
) -> bool {
    if depth > 12 || !class_always_returns_fresh_this(p, file_eval, file, class, depth) {
        return false;
    }
    for el in &class.body.body {
        match el {
            ClassElement::MethodDefinition(m) => {
                if !m
                    .decorators
                    .iter()
                    .all(|d| is_nestjs_method_metadata_decorator(p, file, d))
                {
                    return false;
                }
                if !m.value.params.items.iter().all(|param| {
                    param
                        .decorators
                        .iter()
                        .all(|d| is_nestjs_param_metadata_decorator(p, file, d))
                }) || !m.value.params.rest.as_ref().is_none_or(|rest| {
                    rest.decorators
                        .iter()
                        .all(|d| is_nestjs_param_metadata_decorator(p, file, d))
                }) {
                    return false;
                }
            }
            ClassElement::PropertyDefinition(prop) => {
                if !prop.decorators.is_empty() {
                    return false;
                }
            }
            ClassElement::AccessorProperty(acc) => {
                if !acc.decorators.is_empty() {
                    return false;
                }
            }
            ClassElement::StaticBlock(_) | ClassElement::TSIndexSignature(_) => {}
        }
    }
    if let Some(heritage) = &class.heritage {
        let mut ignored = HashSet::new();
        match resolve_heritage_class(p, file_eval, file, &heritage.expression, &mut ignored) {
            HeritageTarget::ProjectClass(parent_file, parent_class) => {
                return class_safe_for_ordinary_methods(
                    p,
                    file_eval,
                    parent_file,
                    parent_class,
                    depth + 1,
                );
            }
            _ => return false,
        }
    }
    true
}

/// Whether `cls_ptr`, any of its project superclasses, or any project subclass
/// of `cls_ptr` declares a non-method instance member (property, constructor
/// parameter property, accessor, getter, or setter) that could shadow `name`
/// and break H1 `this.<name>.bind(this)` (#130 R1 F8).
fn class_hierarchy_has_non_method_member(
    p: &Project<'_>,
    file_eval: &[bool],
    class_by_ptr: &HashMap<usize, ClassRef<'_>>,
    cls_ptr: usize,
    name: &str,
) -> bool {
    let class_has_conflict = |class: &Class<'_>| -> bool {
        for el in &class.body.body {
            match el {
                ClassElement::PropertyDefinition(prop) if !prop.r#static => {
                    let key_matches = match property_key_static_or_private_name(&prop.key) {
                        Some(k) => k == name,
                        None => true,
                    };
                    if key_matches {
                        let is_arrow = prop.value.as_ref().is_some_and(|v| {
                            matches!(
                                v.get_inner_expression(),
                                Expression::ArrowFunctionExpression(_)
                            )
                        });
                        if !is_arrow {
                            return true;
                        }
                    }
                }
                ClassElement::AccessorProperty(acc) if !acc.r#static => {
                    let key_matches = match property_key_static_or_private_name(&acc.key) {
                        Some(k) => k == name,
                        None => true,
                    };
                    if key_matches {
                        return true;
                    }
                }
                ClassElement::MethodDefinition(m)
                    if !m.r#static
                        && matches!(
                            m.kind,
                            MethodDefinitionKind::Get | MethodDefinitionKind::Set
                        ) =>
                {
                    let key_matches = match property_key_static_or_private_name(&m.key) {
                        Some(k) => k == name,
                        None => true,
                    };
                    if key_matches {
                        return true;
                    }
                }
                ClassElement::MethodDefinition(m)
                    if m.kind == MethodDefinitionKind::Constructor =>
                {
                    for param in &m.value.params.items {
                        if param.accessibility.is_some() || param.readonly {
                            match param.pattern.get_binding_identifier() {
                                Some(id) if id.name.as_str() == name => return true,
                                None => return true,
                                _ => {}
                            }
                        }
                    }
                }
                _ => {}
            }
        }
        false
    };

    let Some(&start) = class_by_ptr.get(&cls_ptr) else {
        return true;
    };
    let mut ignored = HashSet::new();
    // 1. Check `cls_ptr` and all its project superclasses.
    let mut cur_file = start.file;
    let mut cur_class = start.class;
    for _ in 0..16 {
        if class_has_conflict(cur_class) {
            return true;
        }
        let Some(heritage) = &cur_class.heritage else {
            break;
        };
        match resolve_heritage_class(p, file_eval, cur_file, &heritage.expression, &mut ignored) {
            HeritageTarget::ProjectClass(nf, nc) => {
                cur_file = nf;
                cur_class = nc;
            }
            _ => break,
        }
    }
    // 2. Check every project class that inherits (directly or transitively) from `cls_ptr`.
    for &cref in class_by_ptr.values() {
        let mut cf = cref.file;
        let mut cc = cref.class;
        let mut is_descendant = false;
        for _ in 0..16 {
            let Some(heritage) = &cc.heritage else {
                break;
            };
            match resolve_heritage_class(p, file_eval, cf, &heritage.expression, &mut ignored) {
                HeritageTarget::ProjectClass(nf, nc) => {
                    if std::ptr::from_ref(nc) as usize == cls_ptr {
                        is_descendant = true;
                        break;
                    }
                    cf = nf;
                    cc = nc;
                }
                _ => break,
            }
        }
        if is_descendant && class_has_conflict(cref.class) {
            return true;
        }
    }
    false
}

/// Find every project class that has a direct or transitive unsafe subclass
/// (e.g. a subclass whose constructor returns a non-`this` object or has a
/// custom class/member decorator), and whether any class has unresolvable/
/// dynamic heritage (`extends mixin(Base)` or unknown unshadowed global).
fn collect_unsafe_subclasses(
    p: &Project<'_>,
    file_eval: &[bool],
    relied_global_props: &mut HashSet<&'static str>,
) -> (HashSet<usize>, bool) {
    let mut unsafe_ancestors = HashSet::new();
    let mut unsafe_dynamic = false;
    for (file, source) in p.files.iter().enumerate() {
        for node in source.semantic.nodes().iter() {
            let AstKind::Class(class) = node.kind() else {
                continue;
            };
            let Some(heritage) = &class.heritage else {
                continue;
            };
            match resolve_heritage_class(
                p,
                file_eval,
                file,
                &heritage.expression,
                relied_global_props,
            ) {
                HeritageTarget::External => {}
                HeritageTarget::Dynamic => {
                    unsafe_dynamic = true;
                }
                HeritageTarget::ProjectClass(mut cur_file, mut cur_class) => {
                    if !class_safe_for_ordinary_methods(p, file_eval, file, class, 0) {
                        for _ in 0..32 {
                            unsafe_ancestors.insert(std::ptr::from_ref(cur_class) as usize);
                            let Some(parent_h) = &cur_class.heritage else {
                                break;
                            };
                            match resolve_heritage_class(
                                p,
                                file_eval,
                                cur_file,
                                &parent_h.expression,
                                relied_global_props,
                            ) {
                                HeritageTarget::ProjectClass(nf, nc) => {
                                    cur_file = nf;
                                    cur_class = nc;
                                }
                                HeritageTarget::External => break,
                                HeritageTarget::Dynamic => {
                                    unsafe_dynamic = true;
                                    break;
                                }
                            }
                        }
                    }
                }
            }
        }
    }
    (unsafe_ancestors, unsafe_dynamic)
}

/// Whether `sym` resolves (locally or across project imports) to an immutable
/// `const` initialized to a proto-safe plain object literal (no `__proto__`),
/// array literal, `Object.create(null)`, or `Object.freeze(...)` of one.
fn resolve_const_plain_object(
    p: &Project<'_>,
    file_eval: &[bool],
    file: FileId,
    sym: SymbolId,
    relied_global_props: &mut HashSet<&'static str>,
    depth: u32,
) -> bool {
    if depth > 12 || file_eval[file] {
        return false;
    }
    let source = &p.files[file];
    let scoping = source.semantic.scoping();
    if scoping.symbol_is_mutated(sym) || scoping.symbol_redeclarations(sym).len() > 1 {
        return false;
    }
    if let Some(imp) = source.imports.get(&sym) {
        let Some(target) = p.resolve(file, &imp.specifier) else {
            return false;
        };
        let export_name = match &imp.name {
            ImportName::Named(n) => n.as_str(),
            ImportName::Default => "default",
            ImportName::Namespace => return false,
        };
        return resolve_exported_const_plain_object(
            p,
            file_eval,
            target,
            export_name,
            relied_global_props,
            depth + 1,
        );
    }
    let AstKind::VariableDeclarator(d) = source.semantic.symbol_declaration(sym).kind() else {
        return false;
    };
    if !matches!(d.id, BindingPattern::BindingIdentifier(_)) {
        return false;
    }
    let Some(init) = d.init.as_ref() else {
        return false;
    };
    if !is_plain_const_expr(&source.semantic, init, relied_global_props) {
        return false;
    }
    let is_null_proto = matches!(
        init.get_inner_expression(),
        Expression::CallExpression(c) if is_object_create_null(&source.semantic, c)
    );
    if !sym_is_proto_safe(
        p,
        file,
        &source.semantic,
        sym,
        is_null_proto,
        relied_global_props,
    ) {
        return false;
    }
    let is_exported = source
        .exports
        .values()
        .any(|e| matches!(e, Export::Local(s) if *s == sym));
    if is_exported && !is_frozen_plain_const(&source.semantic, init) {
        return exported_const_is_proto_safe(p, file, sym, relied_global_props);
    }
    true
}

/// Verify that an unfrozen exported `const` plain table `(def_file, def_sym)`
/// is never re-exported via `export *` / `export { ... } from`, never imported
/// as a namespace (`import * as ns`), and never mutated or passed to an
/// escaping call in any importing file (#130 R2 F5).
fn exported_const_is_proto_safe(
    p: &Project<'_>,
    def_file: FileId,
    def_sym: SymbolId,
    relied_global_props: &mut HashSet<&'static str>,
) -> bool {
    let exported_names: Vec<&str> = p.files[def_file]
        .exports
        .iter()
        .filter_map(|(name, exp)| match exp {
            Export::Local(s) if *s == def_sym => Some(name.as_str()),
            _ => None,
        })
        .collect();
    for (other_file, other_src) in p.files.iter().enumerate() {
        if other_src
            .star_exports
            .iter()
            .any(|spec| p.resolve(other_file, spec) == Some(def_file))
        {
            return false;
        }
        if other_src.exports.values().any(|exp| {
            matches!(
                exp,
                Export::From { specifier, .. } if p.resolve(other_file, specifier) == Some(def_file)
            )
        }) {
            return false;
        }
        for (&imp_sym, imp) in &other_src.imports {
            if p.resolve(other_file, &imp.specifier) != Some(def_file) {
                continue;
            }
            let matches_export = match &imp.name {
                ImportName::Namespace => return false,
                ImportName::Named(n) => exported_names.contains(&n.as_str()),
                ImportName::Default => exported_names.contains(&"default"),
            };
            if !matches_export {
                continue;
            }
            let sem = &other_src.semantic;
            let scoping = sem.scoping();
            let nodes = sem.nodes();
            for r in scoping.get_resolved_references(imp_sym) {
                if r.is_write() {
                    return false;
                }
                let (cur, par) = skip_transparent_up(sem, r.node_id());
                let cur_span = nodes.kind(cur).span();
                if is_read_only_use(sem, cur, par, true) {
                    continue;
                }
                match nodes.kind(par) {
                    AstKind::StaticMemberExpression(m) if m.object.span() == cur_span => {
                        let (m_cur, m_par) = skip_transparent_up(sem, par);
                        if m.property.name == "__proto__" || is_member_write_site(sem, m_cur, m_par)
                        {
                            return false;
                        }
                    }
                    AstKind::ComputedMemberExpression(m) if m.object.span() == cur_span => {
                        let (m_cur, m_par) = skip_transparent_up(sem, par);
                        if is_member_write_site(sem, m_cur, m_par) {
                            return false;
                        }
                    }
                    AstKind::CallExpression(c)
                        if is_read_only_object_call(sem, c, cur_span, relied_global_props) => {}
                    _ => return false,
                }
            }
        }
    }
    true
}

fn resolve_exported_const_plain_object(
    p: &Project<'_>,
    file_eval: &[bool],
    file: FileId,
    name: &str,
    relied_global_props: &mut HashSet<&'static str>,
    depth: u32,
) -> bool {
    if depth > 12 {
        return false;
    }
    let Some(exp) = p.files[file].exports.get(name) else {
        return false;
    };
    match exp {
        Export::Local(sym) => {
            resolve_const_plain_object(p, file_eval, file, *sym, relied_global_props, depth + 1)
        }
        Export::From { specifier, name } => {
            let Some(target) = p.resolve(file, specifier) else {
                return false;
            };
            let next_name = match name {
                ImportName::Named(n) => n.as_str(),
                ImportName::Default => "default",
                ImportName::Namespace => return false,
            };
            resolve_exported_const_plain_object(
                p,
                file_eval,
                target,
                next_name,
                relied_global_props,
                depth + 1,
            )
        }
    }
}

fn is_plain_const_expr(
    sem: &Semantic<'_>,
    e: &Expression<'_>,
    relied_global_props: &mut HashSet<&'static str>,
) -> bool {
    match e.get_inner_expression() {
        Expression::ObjectExpression(o) => !obj_has_proto_key(o),
        Expression::ArrayExpression(_) => true,
        Expression::CallExpression(c) => {
            if is_object_create_null(sem, c) {
                relied_global_props.insert("Object");
                relied_global_props.insert("create");
                return true;
            }
            if let Expression::StaticMemberExpression(m) = c.callee.get_inner_expression()
                && m.property.name == "freeze"
                && is_unshadowed_global(sem, &m.object, "Object")
                && c.arguments.len() == 1
                && let Some(arg) = c.arguments[0].as_expression()
            {
                relied_global_props.insert("Object");
                relied_global_props.insert("freeze");
                return is_plain_const_expr(sem, arg, relied_global_props);
            }
            false
        }
        _ => false,
    }
}

/// Whether `class_ptr` (or one of its safe project superclasses) declares an
/// ordinary instance method named `name` (excluding mutable arrow-function
/// fields, which never need `.bind(this)`; #130 R2 F4).
fn class_declares_method(
    p: &Project<'_>,
    file_eval: &[bool],
    class_by_ptr: &HashMap<usize, ClassRef<'_>>,
    class_ptr: usize,
    name: &str,
) -> bool {
    let Some(&start) = class_by_ptr.get(&class_ptr) else {
        return false;
    };
    let mut ignored = HashSet::new();
    let mut cur_file = start.file;
    let mut cur_class = start.class;
    for _ in 0..16 {
        for el in &cur_class.body.body {
            if let ClassElement::MethodDefinition(m) = el
                && !m.r#static
                && m.kind == MethodDefinitionKind::Method
                && property_key_static_or_private_name(&m.key).as_deref() == Some(name)
            {
                return true;
            }
        }
        let Some(heritage) = &cur_class.heritage else {
            break;
        };
        match resolve_heritage_class(p, file_eval, cur_file, &heritage.expression, &mut ignored) {
            HeritageTarget::ProjectClass(nf, nc) => {
                cur_file = nf;
                cur_class = nc;
            }
            _ => break,
        }
    }
    false
}

/// Known metadata-only NestJS method decorators that attach reflection
/// metadata without extracting or invoking the method on another receiver.
fn is_nestjs_method_metadata_decorator(
    p: &Project<'_>,
    file: FileId,
    dec: &oxc_ast::ast::Decorator<'_>,
) -> bool {
    let Some((specifier, name)) = imported_decorator_name(p, file, dec) else {
        return false;
    };
    match specifier {
        "@nestjs/common" => matches!(
            name,
            "Get"
                | "Post"
                | "Put"
                | "Patch"
                | "Delete"
                | "Head"
                | "Options"
                | "All"
                | "HttpCode"
                | "Header"
                | "Redirect"
                | "Render"
                | "Version"
                | "SetMetadata"
        ),
        "@nestjs/schedule" => matches!(name, "Cron" | "Interval" | "Timeout"),
        "@nestjs/microservices" => matches!(name, "MessagePattern" | "EventPattern"),
        "@nestjs/event-emitter" => name == "OnEvent",
        "@nestjs/bullmq" => name == "OnWorkerEvent",
        "@nestjs/websockets" => name == "SubscribeMessage",
        _ => false,
    }
}

/// Known metadata-only NestJS parameter decorators.
fn is_nestjs_param_metadata_decorator(
    p: &Project<'_>,
    file: FileId,
    dec: &oxc_ast::ast::Decorator<'_>,
) -> bool {
    let Some((specifier, name)) = imported_decorator_name(p, file, dec) else {
        return false;
    };
    match specifier {
        "@nestjs/common" => matches!(
            name,
            "Body"
                | "Param"
                | "Query"
                | "Headers"
                | "Req"
                | "Request"
                | "Res"
                | "Response"
                | "Next"
                | "Session"
                | "Ip"
                | "HostParam"
                | "UploadedFile"
                | "UploadedFiles"
                | "Inject"
                | "Optional"
        ),
        "@nestjs/microservices" => matches!(name, "Payload" | "Ctx"),
        "@nestjs/websockets" => matches!(name, "MessageBody" | "ConnectedSocket"),
        _ => false,
    }
}

fn imported_decorator_name<'p>(
    p: &'p Project<'_>,
    file: FileId,
    dec: &oxc_ast::ast::Decorator<'_>,
) -> Option<(&'p str, &'p str)> {
    let expr = dec.expression.get_inner_expression();
    let callee = match expr {
        Expression::CallExpression(c) => c.callee.get_inner_expression(),
        other => other,
    };
    let Expression::Identifier(id) = callee else {
        return None;
    };
    let source = &p.files[file];
    let scoping = source.semantic.scoping();
    let sym = id
        .reference_id
        .get()
        .and_then(|r| scoping.get_reference(r).symbol_id())?;
    if scoping.symbol_is_mutated(sym) {
        return None;
    }
    let imp = source.imports.get(&sym)?;
    match &imp.name {
        ImportName::Named(name) => Some((imp.specifier.as_str(), name.as_str())),
        _ => None,
    }
}

/// H3: `<Builtin>.prototype.<safeMethod>` in `<Builtin>.prototype.<safeMethod>.call/apply(...)`.
/// Returns `(proto_method_span, proto_access_span, builtin_ident_span, builtin_name)` on match.
fn is_safe_builtin_proto_call(
    sem: &Semantic<'_>,
    expr: &Expression<'_>,
) -> Option<(Span, Span, Span, &'static str)> {
    let Expression::StaticMemberExpression(proto_m) = expr.get_inner_expression() else {
        return None;
    };
    let Expression::StaticMemberExpression(proto_access) = proto_m.object.get_inner_expression()
    else {
        return None;
    };
    if proto_access.property.name != "prototype" {
        return None;
    }
    let Expression::Identifier(builtin_id) = proto_access.object.get_inner_expression() else {
        return None;
    };
    let builtin_name = [
        "Object", "Array", "String", "Number", "Date", "RegExp", "Map", "Set",
    ]
    .into_iter()
    .find(|&g| is_unshadowed_global(sem, &proto_access.object, g))?;
    let method_ok = matches!(
        proto_m.property.name.as_str(),
        "hasOwnProperty"
            | "toString"
            | "valueOf"
            | "isPrototypeOf"
            | "propertyIsEnumerable"
            | "slice"
            | "test"
            | "exec"
    );
    method_ok.then_some((
        proto_m.span,
        proto_access.span,
        builtin_id.span,
        builtin_name,
    ))
}

struct H2ProxySpans {
    reflect_ident_span: Span,
    reflect_get_member_span: Span,
    value_bind_member_span: Span,
}

/// Check whether `val_sym` is an immutable local initialized to
/// `Reflect.get(client, prop)` (unshadowed `Reflect`, 2 non-spread args,
/// immutable `client_sym`, and `prop` literally referencing the `get` trap's
/// unmutated 2nd parameter `prop_param_sym`) whose every reference only binds
/// functions to that exact same `client_sym` (`typeof value === 'function' ?
/// value.bind(client) : value` or `value.bind(client)`).
fn safe_self_reflect_binding_client(
    sem: &Semantic<'_>,
    has_eval: bool,
    val_sym: SymbolId,
    prop_param_sym: SymbolId,
) -> Option<(SymbolId, H2ProxySpans)> {
    if has_eval {
        return None;
    }
    let scoping = sem.scoping();
    if scoping.symbol_is_mutated(val_sym) || scoping.symbol_redeclarations(val_sym).len() > 1 {
        return None;
    }
    let AstKind::VariableDeclarator(d) = sem.symbol_declaration(val_sym).kind() else {
        return None;
    };
    if !matches!(d.id, BindingPattern::BindingIdentifier(_)) {
        return None;
    }
    let Expression::CallExpression(init_call) = d.init.as_ref()?.get_inner_expression() else {
        return None;
    };
    let m = init_call
        .callee
        .get_inner_expression()
        .as_member_expression()?;
    if !is_unshadowed_global(sem, m.object(), "Reflect")
        || member_static_name(m).as_deref() != Some("get")
    {
        return None;
    }
    let Expression::Identifier(reflect_id) = m.object().get_inner_expression() else {
        return None;
    };
    if init_call.arguments.len() != 2
        || init_call
            .arguments
            .iter()
            .any(|a| matches!(a, Argument::SpreadElement(_)))
    {
        return None;
    }
    let Expression::Identifier(client_id) = init_call.arguments[0]
        .as_expression()?
        .get_inner_expression()
    else {
        return None;
    };
    let client_sym = client_id
        .reference_id
        .get()
        .and_then(|r| scoping.get_reference(r).symbol_id())?;
    if scoping.symbol_is_mutated(client_sym) || scoping.symbol_redeclarations(client_sym).len() > 1
    {
        return None;
    }
    // Require `Reflect.get(client, prop)`'s 2nd arg to be the `get` trap's
    // unmutated 2nd parameter (`prop`), never a crafted key like `'constructor'`
    // or `'call'` (#130 R1 F4).
    let Expression::Identifier(prop_id) = init_call.arguments[1]
        .as_expression()?
        .get_inner_expression()
    else {
        return None;
    };
    let prop_sym = prop_id
        .reference_id
        .get()
        .and_then(|r| scoping.get_reference(r).symbol_id())?;
    if prop_sym != prop_param_sym {
        return None;
    }

    let nodes = sem.nodes();
    let mut bind_span: Option<Span> = None;
    for r in scoping.get_resolved_references(val_sym) {
        if r.is_write() {
            return None;
        }
        let (cur, par) = skip_transparent_up(sem, r.node_id());
        let cur_span = nodes.kind(cur).span();
        match nodes.kind(par) {
            AstKind::StaticMemberExpression(bm)
                if bm.object.span() == cur_span && bm.property.name == "bind" =>
            {
                let (m_cur, m_par) = skip_transparent_up(sem, par);
                let AstKind::CallExpression(bc) = nodes.kind(m_par) else {
                    return None;
                };
                if bc.callee.span() != nodes.kind(m_cur).span() || bc.arguments.len() != 1 {
                    return None;
                }
                let Some(Expression::Identifier(arg_id)) = bc.arguments[0]
                    .as_expression()
                    .map(Expression::get_inner_expression)
                else {
                    return None;
                };
                let arg_sym = arg_id
                    .reference_id
                    .get()
                    .and_then(|ar| scoping.get_reference(ar).symbol_id())?;
                if arg_sym != client_sym || bind_span.is_some() {
                    return None;
                }
                bind_span = Some(bm.span);
            }
            AstKind::UnaryExpression(u) if u.operator == UnaryOperator::Typeof => {
                // Allowed only as part of `typeof value === 'function'` / `!== 'function'`.
                let (u_cur, u_par) = skip_transparent_up(sem, par);
                let AstKind::BinaryExpression(bin) = nodes.kind(u_par) else {
                    return None;
                };
                if !is_typeof_function_check(bin, nodes.kind(u_cur).span()) {
                    return None;
                }
            }
            AstKind::ConditionalExpression(cond) => {
                // Allowed only in the non-function branch of
                // `typeof value === 'function' ? value.bind(client) : value`
                // (or `!== 'function' ? value : value.bind(client)`).
                let Expression::BinaryExpression(bin) = cond.test.get_inner_expression() else {
                    return None;
                };
                let is_eq = matches!(
                    bin.operator,
                    BinaryOperator::StrictEquality | BinaryOperator::Equality
                );
                let is_neq = matches!(
                    bin.operator,
                    BinaryOperator::StrictInequality | BinaryOperator::Inequality
                );
                if !(is_eq || is_neq) || !is_typeof_sym_function_check(sem, bin, val_sym) {
                    return None;
                }
                let non_fn_branch = if is_eq {
                    &cond.alternate
                } else {
                    &cond.consequent
                };
                if non_fn_branch.span() != cur_span {
                    return None;
                }
            }
            _ => return None,
        }
    }
    let value_bind_member_span = bind_span?;
    Some((
        client_sym,
        H2ProxySpans {
            reflect_ident_span: reflect_id.span,
            reflect_get_member_span: m.span(),
            value_bind_member_span,
        },
    ))
}

fn is_typeof_function_check(bin: &BinaryExpression<'_>, typeof_span: Span) -> bool {
    if !matches!(
        bin.operator,
        BinaryOperator::StrictEquality
            | BinaryOperator::Equality
            | BinaryOperator::StrictInequality
            | BinaryOperator::Inequality
    ) {
        return false;
    }
    let other = if bin.left.span() == typeof_span {
        &bin.right
    } else if bin.right.span() == typeof_span {
        &bin.left
    } else {
        return false;
    };
    matches!(
        other.get_inner_expression(),
        Expression::StringLiteral(s) if s.value == "function"
    )
}

fn is_typeof_sym_function_check(
    sem: &Semantic<'_>,
    bin: &BinaryExpression<'_>,
    sym: SymbolId,
) -> bool {
    let check_pair = |u_expr: &Expression<'_>, s_expr: &Expression<'_>| -> bool {
        let Expression::UnaryExpression(u) = u_expr.get_inner_expression() else {
            return false;
        };
        if u.operator != UnaryOperator::Typeof {
            return false;
        }
        let Expression::Identifier(id) = u.argument.get_inner_expression() else {
            return false;
        };
        let same_sym = id
            .reference_id
            .get()
            .and_then(|r| sem.scoping().get_reference(r).symbol_id())
            == Some(sym);
        same_sym
            && matches!(
                s_expr.get_inner_expression(),
                Expression::StringLiteral(s) if s.value == "function"
            )
    };
    check_pair(&bin.left, &bin.right) || check_pair(&bin.right, &bin.left)
}

/// Whether `new Proxy(target, handler)` is the read-only self-binding `get`-trap
/// proxy pattern (`ambientDb` in cases 25/98/121/125): handler is an inline
/// object literal whose sole property is a `get(target, prop)` trap returning
/// `typeof value === 'function' ? value.bind(client) : value` where `value`
/// comes from `Reflect.get(client, prop)` using the trap's unmutated 2nd
/// parameter `prop` (#130 R1 F4).
fn is_safe_self_bind_proxy(
    sem: &Semantic<'_>,
    has_eval: bool,
    new_expr: &NewExpression<'_>,
) -> Option<H2ProxySpans> {
    if has_eval || new_expr.arguments.len() != 2 {
        return None;
    }
    if new_expr.arguments[0].as_expression().is_none_or(|t| {
        matches!(
            t.get_inner_expression(),
            Expression::ObjectExpression(_)
                | Expression::ArrayExpression(_)
                | Expression::ArrowFunctionExpression(_)
                | Expression::FunctionExpression(_)
        )
    }) {
        return None;
    }
    let Expression::ObjectExpression(handler) = new_expr.arguments[1]
        .as_expression()?
        .get_inner_expression()
    else {
        return None;
    };
    if handler.properties.len() != 1 {
        return None;
    }
    let (params, body) = match &handler.properties[0] {
        ObjectPropertyKind::MethodProperty(m)
            if m.kind == oxc_ast::ast::ObjectMethodKind::Method
                && super::interp::key_name(&m.key).as_deref() == Some("get") =>
        {
            (&m.value.params, m.value.body.as_deref()?)
        }
        ObjectPropertyKind::ObjectProperty(p)
            if super::interp::key_name(&p.key).as_deref() == Some("get") =>
        {
            match p.value.get_inner_expression() {
                Expression::FunctionExpression(f) => (&f.params, f.body.as_deref()?),
                Expression::ArrowFunctionExpression(a) => (
                    &a.params,
                    match &a.body {
                        oxc_ast::ast::ArrowFunctionBody::FunctionBody(body) => &**body,
                        _ => return None,
                    },
                ),
                _ => return None,
            }
        }
        _ => return None,
    };
    let prop_param = params.items.get(1)?;
    let BindingPattern::BindingIdentifier(prop_bid) = &prop_param.pattern else {
        return None;
    };
    let prop_param_sym = prop_bid.symbol_id.get()?;
    let scoping = sem.scoping();
    if scoping.symbol_is_mutated(prop_param_sym)
        || scoping.symbol_redeclarations(prop_param_sym).len() > 1
    {
        return None;
    }
    if body.statements.is_empty() {
        return None;
    }
    for stmt in &body.statements[..body.statements.len() - 1] {
        if !matches!(stmt, Statement::VariableDeclaration(_)) {
            return None;
        }
    }
    let Statement::ReturnStatement(ret) = &body.statements[body.statements.len() - 1] else {
        return None;
    };
    let ret_expr = ret.argument.as_ref()?;
    let verify_bind_call = |bc: &CallExpression<'_>| -> Option<(SymbolId, H2ProxySpans)> {
        let bm = bc.callee.get_inner_expression().as_member_expression()?;
        if member_static_name(bm).as_deref() != Some("bind") || bc.arguments.len() != 1 {
            return None;
        }
        let Expression::Identifier(val_id) = bm.object().get_inner_expression() else {
            return None;
        };
        let Expression::Identifier(arg_id) =
            bc.arguments[0].as_expression()?.get_inner_expression()
        else {
            return None;
        };
        let val_sym = val_id
            .reference_id
            .get()
            .and_then(|r| scoping.get_reference(r).symbol_id())?;
        let arg_sym = arg_id
            .reference_id
            .get()
            .and_then(|r| scoping.get_reference(r).symbol_id())?;
        let (client_sym, spans) =
            safe_self_reflect_binding_client(sem, has_eval, val_sym, prop_param_sym)?;
        (client_sym == arg_sym && spans.value_bind_member_span == bm.span())
            .then_some((val_sym, spans))
    };
    match ret_expr.get_inner_expression() {
        Expression::ConditionalExpression(cond) => {
            let Expression::BinaryExpression(bin) = cond.test.get_inner_expression() else {
                return None;
            };
            let is_eq = matches!(
                bin.operator,
                BinaryOperator::StrictEquality | BinaryOperator::Equality
            );
            let is_neq = matches!(
                bin.operator,
                BinaryOperator::StrictInequality | BinaryOperator::Inequality
            );
            if !(is_eq || is_neq) {
                return None;
            }
            let (fn_branch, non_fn_branch) = if is_eq {
                (&cond.consequent, &cond.alternate)
            } else {
                (&cond.alternate, &cond.consequent)
            };
            let Expression::Identifier(val_id) = non_fn_branch.get_inner_expression() else {
                return None;
            };
            let non_fn_sym = val_id
                .reference_id
                .get()
                .and_then(|r| scoping.get_reference(r).symbol_id())?;
            let Expression::CallExpression(bc) = fn_branch.get_inner_expression() else {
                return None;
            };
            let (val_sym, spans) = verify_bind_call(bc)?;
            (val_sym == non_fn_sym && is_typeof_sym_function_check(sem, bin, val_sym))
                .then_some(spans)
        }
        Expression::CallExpression(bc) => verify_bind_call(bc).map(|(_, spans)| spans),
        _ => None,
    }
}
