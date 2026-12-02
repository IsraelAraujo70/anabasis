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

use std::collections::HashSet;

use oxc_ast::AstKind;
use oxc_ast::ast::{
    Argument, AssignmentExpression, AssignmentTarget, BindingPattern, CallExpression, Class,
    ClassBody, Expression, ForInStatement, ForOfStatement, ForStatementLeft, Function,
    MemberExpression, MethodDefinition, NewExpression, SimpleAssignmentTarget, UnaryExpression,
    UnaryOperator, UpdateExpression,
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
}

impl<'a> WriteSet<'a> {
    pub fn of(p: &Project<'a>) -> WriteSet<'a> {
        let mut set = WriteSet::default();
        for (file, source) in p.files.iter().enumerate() {
            let mut finder = Finder {
                set: &mut set,
                sem: &source.semantic,
                class: None,
                this_class: None,
                method: 0,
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

    /// Whether a class field with this name may be written somewhere,
    /// through `this` or not, leaving aside `this_any`, which depends on the
    /// class.
    pub fn writes_field(&self, field: &str) -> bool {
        self.writes(field) || self.any_field || self.fields.contains(field)
    }
}

struct Finder<'s, 'w, 'a> {
    set: &'w mut WriteSet<'a>,
    sem: &'s Semantic<'a>,
    /// The class being walked.
    class: Option<usize>,
    /// The class `this` is an instance of (or the class itself, in a static
    /// member) where the walk is; `None` outside any class, or in a function
    /// that is not a method (its `this` is whatever it is called on).
    this_class: Option<usize>,
    /// The function of the method definition being walked.
    method: usize,
    /// The classes `this_any` is made of, by address.
    classes: HashSet<usize>,
}

impl Finder<'_, '_, '_> {
    /// An object a property that is data was written into: `this` in a
    /// class, a new object, or anything.
    fn any_property_of(&mut self, target: &Expression<'_>) {
        match target.get_inner_expression() {
            Expression::ThisExpression(_) if self.this_class.is_some() => self.this_handed_out(),
            e if fresh_value(self.sem, e) || fresh_binding(self.sem, e) => {}
            _ => self.set.dynamic = true,
        }
    }

    /// `this` may get any field written.
    fn this_handed_out(&mut self) {
        match self.this_class {
            Some(class) => {
                self.classes.insert(class);
            }
            None => self.set.any_field = true,
        }
    }

    fn member(&mut self, m: &MemberExpression<'_>) {
        if matches!(m.object(), Expression::ThisExpression(_)) {
            match m {
                MemberExpression::StaticMemberExpression(s) => {
                    self.set.fields.insert(s.property.name.as_str().to_owned());
                }
                MemberExpression::ComputedMemberExpression(_) => self.this_handed_out(),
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

    fn visit_class_body(&mut self, it: &ClassBody<'a>) {
        let outer = std::mem::replace(&mut self.this_class, self.class);
        walk::walk_class_body(self, it);
        self.this_class = outer;
    }

    fn visit_method_definition(&mut self, it: &MethodDefinition<'a>) {
        let outer = std::mem::replace(&mut self.method, std::ptr::from_ref(&*it.value) as usize);
        walk::walk_method_definition(self, it);
        self.method = outer;
    }

    fn visit_function(&mut self, it: &Function<'a>, flags: ScopeFlags) {
        let outer = self.this_class;
        if std::ptr::from_ref(it) as usize != self.method {
            self.this_class = None;
        }
        walk::walk_function(self, it, flags);
        self.this_class = outer;
    }

    fn visit_call_expression(&mut self, it: &CallExpression<'a>) {
        // `this` handed to any call (a library's `set`, an aliased
        // `Object.assign`) may get any field written.
        if hands_this(&it.arguments) {
            self.this_handed_out();
        }
        // A writer called directly writes into its first argument only;
        // taken as a value (`const assign = Object.assign`), it may write
        // into anything (`visit_member_expression`).
        if let Some(m) = it.callee.get_inner_expression().as_member_expression()
            && writer(m)
        {
            if let Some(target) = it.arguments.first().and_then(Argument::as_expression) {
                self.any_property_of(target);
            } else {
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
            self.this_handed_out();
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

/// Whether `this` is one of the arguments.
fn hands_this(args: &[Argument<'_>]) -> bool {
    args.iter()
        .any(|a| matches!(a.as_expression(), Some(Expression::ThisExpression(_))))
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
