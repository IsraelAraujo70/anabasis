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

use std::collections::HashSet;

use oxc_ast::ast::{
    AssignmentExpression, AssignmentTarget, CallExpression, Expression, ForInStatement,
    ForOfStatement, ForStatementLeft, MemberExpression, SimpleAssignmentTarget, UnaryExpression,
    UnaryOperator, UpdateExpression,
};
use oxc_ast_visit::{Visit, walk};

use crate::project::Project;

#[derive(Debug, Default)]
pub(crate) struct WriteSet {
    props: HashSet<String>,
    /// Properties written through `this`.
    fields: HashSet<String>,
    /// `this` handed to code that may write any of its fields
    /// (`set(this, 'step', 1)`).
    any_field: bool,
    /// Some write whose property the extractor cannot name.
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

impl WriteSet {
    pub fn of(p: &Project<'_>) -> WriteSet {
        let mut finder = Finder(WriteSet::default());
        for file in &p.files {
            finder.visit_program(file.program);
        }
        finder.0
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
    /// through `this` or not.
    pub fn writes_field(&self, field: &str) -> bool {
        self.writes(field) || self.any_field || self.fields.contains(field)
    }
}

struct Finder(WriteSet);

impl Finder {
    fn member(&mut self, m: &MemberExpression<'_>) {
        if matches!(m.object(), Expression::ThisExpression(_)) {
            match m {
                MemberExpression::StaticMemberExpression(s) => {
                    self.0.fields.insert(s.property.name.as_str().to_owned());
                }
                MemberExpression::ComputedMemberExpression(_) => self.0.dynamic = true,
                MemberExpression::PrivateFieldExpression(p) => {
                    self.0.fields.insert(format!("#{}", p.field.name));
                }
            }
            return;
        }
        match m {
            MemberExpression::StaticMemberExpression(s) => {
                self.0.props.insert(s.property.name.as_str().to_owned());
            }
            MemberExpression::ComputedMemberExpression(c) => match &c.expression {
                Expression::StringLiteral(s) => {
                    self.0
                        .props
                        .insert(s.value.as_str().unwrap_or_default().to_owned());
                }
                _ => self.0.dynamic = true,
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

struct TargetMembers<'f>(&'f mut Finder);

impl<'a> Visit<'a> for TargetMembers<'_> {
    fn visit_simple_assignment_target(&mut self, it: &SimpleAssignmentTarget<'a>) {
        self.0.simple_target(it);
    }
}

impl Finder {
    fn accessor(&mut self, key: &oxc_ast::ast::PropertyKey<'_>) {
        match super::interp::key_name(key) {
            Some(name) => {
                self.0.accessors.insert(name);
            }
            None => self.0.dynamic_accessor = true,
        }
    }
}

impl<'a> Visit<'a> for Finder {
    fn visit_method_definition(&mut self, it: &oxc_ast::ast::MethodDefinition<'a>) {
        if matches!(
            it.kind,
            oxc_ast::ast::MethodDefinitionKind::Get | oxc_ast::ast::MethodDefinitionKind::Set
        ) {
            self.accessor(&it.key);
        }
        walk::walk_method_definition(self, it);
    }

    fn visit_accessor_property(&mut self, it: &oxc_ast::ast::AccessorProperty<'a>) {
        self.accessor(&it.key);
        walk::walk_accessor_property(self, it);
    }

    fn visit_object_method_property(&mut self, it: &oxc_ast::ast::ObjectMethodProperty<'a>) {
        if it.kind != oxc_ast::ast::ObjectMethodKind::Method {
            self.accessor(&it.key);
        }
        walk::walk_object_method_property(self, it);
    }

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

    fn visit_call_expression(&mut self, it: &CallExpression<'a>) {
        // `this` handed to any call (a library's `set`, an aliased
        // `Object.assign`) may get any field written.
        if it
            .arguments
            .iter()
            .any(|a| matches!(a.as_expression(), Some(Expression::ThisExpression(_))))
        {
            self.0.any_field = true;
        }
        walk::walk_call_expression(self, it);
    }

    fn visit_new_expression(&mut self, it: &oxc_ast::ast::NewExpression<'a>) {
        if it
            .arguments
            .iter()
            .any(|a| matches!(a.as_expression(), Some(Expression::ThisExpression(_))))
        {
            self.0.any_field = true;
        }
        walk::walk_new_expression(self, it);
    }

    fn visit_member_expression(&mut self, it: &MemberExpression<'a>) {
        // Writes whose property is data: Object.assign, defineProperty,
        // Reflect.set, called or taken as a value (`const assign =
        // Object.assign`), also through `globalThis.Object`.
        if let Some(name) = it.static_property_name().and_then(|n| n.as_str()) {
            let object = it.object().get_inner_expression();
            let is = |global: &str| {
                object.is_specific_id(global)
                    || object
                        .as_member_expression()
                        .and_then(|m| m.static_property_name())
                        .and_then(|n| n.as_str())
                        == Some(global)
            };
            let writer = (is("Object")
                && matches!(
                    name,
                    "assign" | "defineProperty" | "defineProperties" | "setPrototypeOf"
                ))
                || (is("Reflect")
                    && matches!(
                        name,
                        "set" | "defineProperty" | "deleteProperty" | "setPrototypeOf"
                    ));
            if writer {
                self.0.dynamic = true;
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
                self.0.date_setters = true;
            }
        }
        walk::walk_member_expression(self, it);
    }
}
