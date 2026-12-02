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
//! `this` in a constructor, a field initializer or a static block is the
//! instance being built (or the class). In any other method it is what the
//! method is called on, which is in the class's line unless the project
//! calls a function with another `this` (`m.call(row)`, `m.bind(row)`,
//! `Reflect.apply(m, row, [])`); then a write into `this` there may reach
//! anything. A method stored on a read and called through it (`row.m()`)
//! is code the extractor does not follow, which dirties `row` itself
//! (`Extractor::call_method`).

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
use oxc_span::{GetSpan, Span};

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
}

impl<'a> WriteSet<'a> {
    pub fn of(p: &Project<'a>) -> WriteSet<'a> {
        let mut set = WriteSet::default();
        let mut marks = Vec::new();
        let mut rebinds = false;
        for (file, source) in p.files.iter().enumerate() {
            let mut finder = Finder {
                set: &mut set,
                sem: &source.semantic,
                file,
                class: None,
                this_at: None,
                method: None,
                marks: &mut marks,
                rebinds: &mut rebinds,
                callees: HashSet::new(),
            };
            finder.visit_program(source.program);
        }
        for mark in marks {
            let safe = match mark.at {
                ThisAt::Construction => true,
                ThisAt::Method => !rebinds,
            };
            if !safe {
                match mark.doubt {
                    Doubt::Write => set.dynamic = true,
                    Doubt::Handed => set.any_field = true,
                }
                continue;
            }
            let found =
                p.files[mark.file]
                    .semantic
                    .nodes()
                    .iter()
                    .find_map(|node| match node.kind() {
                        AstKind::Class(class)
                            if std::ptr::from_ref(class) as usize == mark.class =>
                        {
                            Some(class)
                        }
                        _ => None,
                    });
            if let Some(class) = found
                && !set.this_any.iter().any(|c| c.key() == mark.class)
            {
                set.this_any.push(ClassRef {
                    file: mark.file,
                    class,
                });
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

    /// Whether a class field with this name may be written somewhere,
    /// through `this` or not, leaving aside `this_any`, which depends on the
    /// class.
    pub fn writes_field(&self, field: &str) -> bool {
        self.writes(field) || self.any_field || self.fields.contains(field)
    }
}

/// Where in a class `this` is read.
#[derive(Clone, Copy)]
enum ThisAt {
    /// A constructor, a field initializer, a static block: the instance
    /// being built, or the class.
    Construction,
    /// Any other method: what it is called on.
    Method,
}

/// What was done to `this`.
#[derive(Clone, Copy)]
enum Doubt {
    /// Written through a property that is data.
    Write,
    /// Handed to a call.
    Handed,
}

/// `this` of a class written or handed out, decided once the whole project
/// is walked (`ThisAt`).
struct Mark {
    file: usize,
    class: usize,
    at: ThisAt,
    doubt: Doubt,
}

struct Finder<'s, 'w, 'a> {
    set: &'w mut WriteSet<'a>,
    sem: &'s Semantic<'a>,
    file: usize,
    /// The class being walked.
    class: Option<usize>,
    /// The class `this` is an instance of (or the class itself, in a static
    /// member) where the walk is, and where in it; `None` outside any class
    /// body, or in a function that is not a method (its `this` is whatever
    /// it is called on).
    this_at: Option<(usize, ThisAt)>,
    /// The function of the method definition being walked, and where its
    /// `this` is.
    method: Option<(usize, ThisAt)>,
    marks: &'w mut Vec<Mark>,
    /// Some function is called with a `this` the extractor cannot place.
    rebinds: &'w mut bool,
    /// Member expressions of this file that are called.
    callees: HashSet<Span>,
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
            (Some((class, at)), _) => self.marks.push(Mark {
                file: self.file,
                class,
                at,
                doubt,
            }),
            (None, Doubt::Write) => self.set.dynamic = true,
            (None, Doubt::Handed) => self.set.any_field = true,
        }
    }

    /// Whether `e`, the `this` a function is called with, may be something
    /// other than an instance of the class it is in: anything but nothing,
    /// `null`, `undefined` or `this` in a class.
    fn foreign_this(&self, e: Option<&Argument<'_>>) -> bool {
        match e.map(|a| a.as_expression().map(Expression::get_inner_expression)) {
            None => false,
            Some(Some(Expression::NullLiteral(_))) => false,
            Some(Some(Expression::Identifier(id))) if id.name == "undefined" => false,
            Some(Some(Expression::ThisExpression(_))) => self.this_at.is_none(),
            Some(_) => true,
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
        let outer = self.class.replace(std::ptr::from_ref(it) as usize);
        walk::walk_class(self, it);
        self.class = outer;
    }

    // A computed key and a decorator run with the `this` around the class;
    // a field's value, a static block and a method's body with the class's.

    fn visit_property_definition(&mut self, it: &PropertyDefinition<'a>) {
        for decorator in &it.decorators {
            self.visit_decorator(decorator);
        }
        self.visit_property_key(&it.key);
        if let Some(value) = &it.value {
            let outer = std::mem::replace(
                &mut self.this_at,
                self.class.map(|c| (c, ThisAt::Construction)),
            );
            self.visit_expression(value);
            self.this_at = outer;
        }
    }

    fn visit_accessor_property(&mut self, it: &AccessorProperty<'a>) {
        self.accessor(&it.key);
        for decorator in &it.decorators {
            self.visit_decorator(decorator);
        }
        self.visit_property_key(&it.key);
        if let Some(value) = &it.value {
            let outer = std::mem::replace(
                &mut self.this_at,
                self.class.map(|c| (c, ThisAt::Construction)),
            );
            self.visit_expression(value);
            self.this_at = outer;
        }
    }

    fn visit_static_block(&mut self, it: &StaticBlock<'a>) {
        let outer = std::mem::replace(
            &mut self.this_at,
            self.class.map(|c| (c, ThisAt::Construction)),
        );
        walk::walk_static_block(self, it);
        self.this_at = outer;
    }

    fn visit_object_method_property(&mut self, it: &oxc_ast::ast::ObjectMethodProperty<'a>) {
        if it.kind != oxc_ast::ast::ObjectMethodKind::Method {
            self.accessor(&it.key);
        }
        walk::walk_object_method_property(self, it);
    }

    fn visit_method_definition(&mut self, it: &MethodDefinition<'a>) {
        if matches!(
            it.kind,
            MethodDefinitionKind::Get | MethodDefinitionKind::Set
        ) {
            self.accessor(&it.key);
        }
        let at = if it.kind == MethodDefinitionKind::Constructor {
            ThisAt::Construction
        } else {
            ThisAt::Method
        };
        let outer = self
            .method
            .replace((std::ptr::from_ref(&*it.value) as usize, at));
        walk::walk_method_definition(self, it);
        self.method = outer;
    }

    fn visit_function(&mut self, it: &Function<'a>, flags: ScopeFlags) {
        let at = match self.method {
            Some((f, at)) if f == std::ptr::from_ref(it) as usize => self.class.map(|c| (c, at)),
            _ => None,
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
        if let Some(m) = it.callee.get_inner_expression().as_member_expression() {
            self.callees.insert(m.span());
            let name = m.static_property_name().and_then(|n| n.as_str());
            // `f.call(x)`, `f.apply(x)`, `f.bind(x)`, `Reflect.apply(f, x)`:
            // `f` runs with `this` = `x`.
            let this_arg = if is_reflect(m, "apply") {
                Some(it.arguments.get(1))
            } else if matches!(name, Some("call" | "apply" | "bind")) {
                Some(it.arguments.first())
            } else {
                None
            };
            if let Some(arg) = this_arg
                && self.foreign_this(arg)
            {
                *self.rebinds = true;
            }
        }
        // A writer called directly writes into its first argument only (and
        // `Reflect.set` into its receiver, the fourth); taken as a value
        // (`const assign = Object.assign`), it may write into anything
        // (`visit_member_expression`).
        if let Some(m) = it.callee.get_inner_expression().as_member_expression()
            && writer(m)
        {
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
        // `call`, `apply`, `bind` or `Reflect.apply` taken as a value may
        // run a function with any `this`.
        let rebinder = matches!(
            it.static_property_name().and_then(|n| n.as_str()),
            Some("call" | "apply" | "bind")
        ) || is_reflect(it, "apply");
        if rebinder && !self.callees.contains(&it.span()) {
            *self.rebinds = true;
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
