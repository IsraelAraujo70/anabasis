//! Properties the application writes in memory, anywhere.
//!
//! A status the code read can be overwritten in memory before it is tested
//! (`order.status = X`), through any alias (`copy.order.status = X`,
//! `Object.assign(row, patch)`), in any file. Following every alias is a lost
//! cause; this module answers a simpler question for the whole project: is a
//! property with this name ever written? When it is, the extractor stops
//! trusting values of that property: a status test on a read becomes opaque,
//! a name through that property becomes unknown, an object that could gain
//! it is opaque. Writes to `this.<field>` are kept apart: a row is never a
//! class instance, but a class field the code assigns (a counter kept in a
//! singleton service) is not the value it starts with.
//!
//! A write whose property is data (`target[key] = v`, a swap
//! `[a[i], a[j]] = [a[j], a[i]]`, `Object.assign(target, ...)`) may write
//! any property, but only of the object its target holds. When that object
//! is `this` in a class, it is an instance of that class (or the class), and
//! only fields of the classes in its line are in doubt. When it is a local
//! bound once to an object made right there (`{}`, `[]`, `[...items]`,
//! `new Map()`), it is no read, no input and no instance. Any other target
//! may be anything, and puts every property in doubt.
//!
//! `this` counts as an instance of its class only where nothing can make it
//! anything else: a constructor, a field initializer or a static block of a
//! class that extends nothing (a parent's constructor may return any object
//! as `this`). In any other method `this` is what the method is called on,
//! and a method moves too easily to tell (`m.call(row)`, a field holding
//! another class's method, `items.forEach(m, row)`, `row[name]()`): a write
//! into `this` there, or in a decorator, reaches anything, as before #120.

use std::collections::HashSet;

use oxc_ast::AstKind;
use oxc_ast::ast::{
    AccessorProperty, Argument, AssignmentExpression, AssignmentTarget, BindingPattern,
    CallExpression, Class, Expression, ForInStatement, ForOfStatement, ForStatementLeft, Function,
    MemberExpression, MethodDefinition, MethodDefinitionKind, NewExpression, PropertyDefinition,
    SimpleAssignmentTarget, StaticBlock, UnaryExpression, UnaryOperator, UpdateExpression,
};
use oxc_ast_visit::{Visit, walk};
use oxc_semantic::{ScopeFlags, Semantic};

use super::value::ClassRef;
use crate::project::Project;

#[derive(Default)]
pub(crate) struct WriteSet<'a> {
    props: HashSet<String>,
    /// Properties written through `this`.
    fields: HashSet<String>,
    /// `this` outside any class handed to code that may write any of its
    /// fields, or written by a property that is data.
    any_field: bool,
    /// Classes whose `this` is handed to code that may write any of its
    /// fields (`set(this, 'step', 1)`, `new Helper(this)`), or written by a
    /// property that is data (`Object.assign(this, init)`): any field of an
    /// instance of a class in their line may be written.
    pub this_any: Vec<ClassRef<'a>>,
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
        for (file, source) in p.files.iter().enumerate() {
            let mut finder = Finder {
                set: &mut set,
                sem: &source.semantic,
                class: None,
                this_at: None,
                constructor: 0,
                classes: HashSet::new(),
            };
            finder.visit_program(source.program);
            let classes = finder.classes;
            for node in source.semantic.nodes().iter() {
                if let AstKind::Class(class) = node.kind()
                    && classes.contains(&(std::ptr::from_ref(class) as usize))
                {
                    set.this_any.push(ClassRef { file, class });
                }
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
    /// through `this` or not, leaving aside `this_any`, which depends on the
    /// class.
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

struct Finder<'s, 'w, 'a> {
    set: &'w mut WriteSet<'a>,
    sem: &'s Semantic<'a>,
    /// The class being walked, when it extends nothing.
    class: Option<usize>,
    /// The class `this` is the instance being built of (or the class
    /// itself, in a static block) where the walk is; `None` anywhere else.
    this_at: Option<usize>,
    /// The function of the constructor being walked.
    constructor: usize,
    /// The classes `this_any` is made of, by address.
    classes: HashSet<usize>,
}

impl Finder<'_, '_, '_> {
    /// An object a property that is data was written into: `this` in a
    /// class, a new object, or anything.
    fn any_property_of(&mut self, target: &Expression<'_>) {
        match target.get_inner_expression() {
            Expression::ThisExpression(_) => self.this_in_doubt(Doubt::Write),
            e if fresh_value(self.sem, e) || fresh_binding(self.sem, e) => {}
            _ => self.set.dynamic = true,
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
        if matches!(m.object(), Expression::ThisExpression(_)) {
            match m {
                MemberExpression::StaticMemberExpression(s) => {
                    self.set.fields.insert(s.property.name.as_str().to_owned());
                }
                MemberExpression::ComputedMemberExpression(c) => self.any_property_of(&c.object),
                MemberExpression::PrivateFieldExpression(p) => {
                    self.set.fields.insert(format!("#{}", p.field.name));
                }
            }
            return;
        }
        match m {
            MemberExpression::StaticMemberExpression(s) => {
                self.set.props.insert(s.property.name.as_str().to_owned());
            }
            MemberExpression::ComputedMemberExpression(c) => match &c.expression {
                Expression::StringLiteral(s) => {
                    self.set
                        .props
                        .insert(s.value.as_str().unwrap_or_default().to_owned());
                }
                _ => self.any_property_of(&c.object),
            },
            MemberExpression::PrivateFieldExpression(_) => {}
        }
    }

    fn simple_target(&mut self, t: &SimpleAssignmentTarget<'_>) {
        if let Some(m) = t.as_member_expression() {
            self.member(m);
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
}

struct TargetMembers<'f, 's, 'w, 'a>(&'f mut Finder<'s, 'w, 'a>);

impl<'a> Visit<'a> for TargetMembers<'_, '_, '_, '_> {
    fn visit_simple_assignment_target(&mut self, it: &SimpleAssignmentTarget<'a>) {
        self.0.simple_target(it);
    }
}

impl<'a> Visit<'a> for Finder<'_, '_, '_> {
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
            && let Some(m) = it.argument.get_inner_expression().as_member_expression()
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
        let plain = it.heritage.is_none();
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
        walk::walk_decorator(self, it);
        self.this_at = outer;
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
            self.visit_expression(value);
            self.this_at = outer;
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
            self.visit_expression(value);
            self.this_at = outer;
        }
    }

    fn visit_static_block(&mut self, it: &StaticBlock<'a>) {
        let outer = std::mem::replace(&mut self.this_at, self.class);
        walk::walk_static_block(self, it);
        self.this_at = outer;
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
        let outer = self.constructor;
        if it.kind == MethodDefinitionKind::Constructor {
            self.constructor = std::ptr::from_ref(&*it.value) as usize;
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
        self.constructor = outer;
    }

    fn visit_function(&mut self, it: &Function<'a>, flags: ScopeFlags) {
        let at = if std::ptr::from_ref(it) as usize == self.constructor {
            self.class
        } else {
            None
        };
        let outer = std::mem::replace(&mut self.this_at, at);
        walk::walk_function(self, it, flags);
        self.this_at = outer;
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
            if let Some(name) = m.static_property_name().and_then(|n| n.as_str()) {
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
            let mut targets = vec![it.arguments.first()];
            if is_reflect(m, "set") && it.arguments.len() > 3 {
                targets.push(it.arguments.get(3));
            }
            for target in targets {
                match target.and_then(Argument::as_expression) {
                    Some(target) => self.any_property_of(target),
                    None => self.set.dynamic = true,
                }
            }
            if it
                .arguments
                .iter()
                .any(|a| matches!(a, Argument::SpreadElement(_)))
            {
                self.set.dynamic = true;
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

    fn visit_member_expression(&mut self, it: &MemberExpression<'a>) {
        // Writes whose property is data (`Object.assign`, `defineProperty`,
        // `Reflect.set`) taken as a value, also through `globalThis.Object`.
        if writer(it) {
            self.set.dynamic = true;
        }
        if let Some(name) = it.static_property_name().and_then(|n| n.as_str()) {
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

/// Whether `this` is one of the arguments.
fn hands_this(args: &[Argument<'_>]) -> bool {
    args.iter()
        .any(|a| matches!(a.as_expression(), Some(Expression::ThisExpression(_))))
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

/// An expression that makes a new object or array, which holds no read, no
/// input and no instance: a literal (a spread copies what it spreads), a
/// new collection, `Array.from`, `Object.fromEntries`. (`new Object(x)` and
/// `new Proxy(x, h)` give `x` back, or write into it.)
fn fresh_value(sem: &Semantic<'_>, e: &Expression<'_>) -> bool {
    let global = |e: &Expression<'_>, name: &str| match e.get_inner_expression() {
        Expression::Identifier(id) => {
            id.name == name
                && id
                    .reference_id
                    .get()
                    .is_some_and(|r| sem.scoping().get_reference(r).symbol_id().is_none())
        }
        _ => false,
    };
    match e.get_inner_expression() {
        Expression::ObjectExpression(_) | Expression::ArrayExpression(_) => true,
        Expression::NewExpression(n) => ["Map", "Set", "WeakMap", "WeakSet", "Array"]
            .iter()
            .any(|g| global(&n.callee, g)),
        Expression::CallExpression(c) => match c.callee.get_inner_expression() {
            Expression::StaticMemberExpression(m) => {
                (m.property.name == "from" && global(&m.object, "Array"))
                    || (m.property.name == "fromEntries" && global(&m.object, "Object"))
            }
            _ => false,
        },
        _ => false,
    }
}

/// A name bound once, and never reassigned, to a new object or array
/// (`fresh_value`): writing into it reaches nothing else.
fn fresh_binding(sem: &Semantic<'_>, e: &Expression<'_>) -> bool {
    let Expression::Identifier(id) = e.get_inner_expression() else {
        return false;
    };
    let scoping = sem.scoping();
    let Some(symbol) = id
        .reference_id
        .get()
        .and_then(|r| scoping.get_reference(r).symbol_id())
    else {
        return false;
    };
    if scoping.symbol_is_mutated(symbol) || scoping.symbol_redeclarations(symbol).len() > 1 {
        return false;
    }
    match sem.symbol_declaration(symbol).kind() {
        AstKind::VariableDeclarator(d) => {
            matches!(d.id, BindingPattern::BindingIdentifier(_))
                && d.init.as_ref().is_some_and(|i| fresh_value(sem, i))
        }
        _ => false,
    }
}
