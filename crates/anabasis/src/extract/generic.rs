//! Generic entry points (#136, #150): exported functions, exported objects
//! (including method shorthands and nested objects), functions handed to safe
//! wrapper calls, exported class expressions and aliases, aliases of
//! overloaded functions, public function fields on exported classes, and
//! member-by-member resolution of union and destructured object parameter types.

use std::collections::{HashMap, HashSet};
use std::rc::Rc;

use oxc_ast::ast::{
    Argument, ArrayExpressionElement, ArrowFunctionBody, BindingPattern, Class, Declaration,
    ExportDefaultDeclarationKind, Expression, FormalParameters, Function, IdentifierReference,
    ObjectMethodKind, ObjectPropertyKind, PropertyDefinition, Statement, TSAccessibility,
    TSSignature, TSType, TSTypeName, UnaryOperator,
};
use oxc_ast_visit::Visit;
use oxc_semantic::SymbolId;
use oxc_span::GetSpan;

use super::ops::{ICond, IOp};
use super::value::{self, ClassRef, Func, FuncKind, Handle, Instance, Value};
use super::{Extractor, interp, keep_generic};
use crate::ir::{self, Loc, Trigger, Uncovered};
use crate::project::{FileId, Project};

/// What `uncovered` says of exported code generic mode does not read.
pub(crate) const UNREAD: &str = "exported code generic mode does not take as an entry point: what it does is in the model only where an entry point calls it";

/// Maximum alternatives in a union parameter type before collapsing to havoc.
const MAX_UNION_ALTS: usize = 8;

/// An exported entry-point candidate discovered by generic mode.
pub(crate) enum GenericExport<'a> {
    Func {
        id: String,
        func_file: FileId,
        kind: FuncKind<'a>,
        at: Loc,
        /// Invoked as an object member or via a wrapper, so a non-arrow
        /// `function` may receive any `this` (`Value::Reaching`).
        any_this: bool,
    },
    Class {
        name: String,
        class: ClassRef<'a>,
    },
}

/// The top-level declarations a file exports (`export class`, `export
/// function`, `export const`, `export default`, `export { name }`), by
/// their binding.
pub(crate) fn exported_symbols(project: &Project<'_>, file: FileId) -> HashSet<SymbolId> {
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
pub(crate) fn is_exported(project: &Project<'_>, class: ClassRef<'_>) -> bool {
    match class.class.id.as_ref().and_then(|id| id.symbol_id.get()) {
        Some(symbol) => exported_symbols(project, class.file).contains(&symbol),
        None => true,
    }
}

/// The implementation body of a top-level function symbol, handling TypeScript
/// function overloads (where `symbol_declaration` points to the first
/// body-less overload signature).
pub(crate) fn function_impl<'a>(
    project: &Project<'a>,
    file: FileId,
    symbol: SymbolId,
) -> Option<&'a Function<'a>> {
    let sem = &project.files[file].semantic;
    if let oxc_ast::AstKind::Function(f) = sem.symbol_declaration(symbol).kind()
        && f.body.is_some()
    {
        return Some(f);
    }
    for stmt in &project.files[file].program.body {
        let f = match stmt {
            Statement::FunctionDeclaration(f) => Some(&**f),
            Statement::ExportDeclaration(e) => match &e.declaration {
                Declaration::FunctionDeclaration(f) => Some(&**f),
                _ => None,
            },
            Statement::ExportDefaultDeclaration(e) => match &e.declaration {
                ExportDefaultDeclarationKind::FunctionDeclaration(f) => Some(&**f),
                _ => None,
            },
            _ => None,
        };
        if let Some(f) = f
            && f.body.is_some()
            && f.id.as_ref().and_then(|id| id.symbol_id.get()) == Some(symbol)
        {
            return Some(f);
        }
    }
    None
}

/// Finds code (a function, an arrow or a class) anywhere in a node.
#[derive(Default)]
struct CodeFinder(bool);

impl<'a> Visit<'a> for CodeFinder {
    fn visit_function(&mut self, _: &Function<'a>, _: oxc_semantic::ScopeFlags) {
        self.0 = true;
    }
    fn visit_arrow_function_expression(&mut self, _: &oxc_ast::ast::ArrowFunctionExpression<'a>) {
        self.0 = true;
    }
    fn visit_class(&mut self, _: &Class<'a>) {
        self.0 = true;
    }
}

/// Whether an expression holds code anywhere inside it.
pub(crate) fn has_code(e: &Expression<'_>) -> bool {
    let mut f = CodeFinder::default();
    f.visit_expression(e);
    f.0
}

/// Whether a member of an object literal holds code (a method shorthand,
/// a getter, a spread of an object holding methods).
fn prop_has_code(p: &ObjectPropertyKind<'_>) -> bool {
    let mut f = CodeFinder::default();
    f.visit_object_property_kind(p);
    f.0
}

/// Strips type-level parentheses (`(A | B)`).
fn strip_type_parens<'b, 'a>(mut ty: &'b TSType<'a>) -> &'b TSType<'a> {
    while let TSType::TSParenthesizedType(p) = ty {
        ty = &p.type_annotation;
    }
    ty
}

/// Shape of a parameter's declared type in generic mode.
#[derive(Clone)]
enum ParamShape<'a> {
    /// Pure plain data: stays `Value::Name`.
    Plain,
    /// Unresolvable (`any`, `unknown`, external type, function type, index
    /// signature, etc.): collapses to `Value::Reaching` (havoc on call).
    Opaque,
    /// A resolved runtime value (`Db`, `Instance`, `Unresolved`, `Null`,
    /// `Undefined`, or a `OneOf` of them).
    Val(Value<'a>),
    /// A fixed-key object type whose properties were resolved member-by-member.
    Obj(Vec<(String, ParamShape<'a>)>),
    /// A union of `Obj` shapes (at most `MAX_UNION_ALTS` arms).
    UnionObj(Vec<ParamShape<'a>>),
}

impl<'a> ParamShape<'a> {
    fn prop(&self, key: &str) -> Option<&ParamShape<'a>> {
        match self {
            ParamShape::Obj(props) => props.iter().rev().find(|(k, _)| k == key).map(|(_, v)| v),
            _ => None,
        }
    }
}

impl<'p, 'a> Extractor<'p, 'a> {
    /// Collects every exported function, object of functions, wrapped function,
    /// and class expression/alias in `file`, plus locations of exported code
    /// generic mode still cannot read (`unread`).
    pub(crate) fn exported_generic(&mut self, file: FileId) -> (Vec<GenericExport<'a>>, Vec<Loc>) {
        let exported = exported_symbols(self.p, file);
        let is_exported = |id: &oxc_ast::ast::BindingIdentifier<'_>| {
            id.symbol_id.get().is_some_and(|s| exported.contains(&s))
        };
        let mut out = Vec::new();
        let mut unread = Vec::new();
        let mut visited = HashSet::new();
        for stmt in &self.p.files[file].program.body {
            let decl = match stmt {
                Statement::ExportDeclaration(e) => &e.declaration,
                Statement::ExportDefaultDeclaration(e) => {
                    match &e.declaration {
                        ExportDefaultDeclarationKind::FunctionDeclaration(f) => {
                            if f.body.is_some() {
                                let name = f.id.as_ref().map_or("default", |id| id.name.as_str());
                                out.push(GenericExport::Func {
                                    id: name.to_owned(),
                                    func_file: file,
                                    kind: FuncKind::Function(f),
                                    at: self.p.loc(file, f.span.start),
                                    any_this: false,
                                });
                            }
                        }
                        other => {
                            if let Some(e) = other.as_expression() {
                                self.generic_value(
                                    file,
                                    "default",
                                    e,
                                    None,
                                    false,
                                    false,
                                    0,
                                    &mut visited,
                                    &mut out,
                                    &mut unread,
                                );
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
                        out.push(GenericExport::Func {
                            id: id.name.as_str().to_owned(),
                            func_file: file,
                            kind: FuncKind::Function(f),
                            at: self.p.loc(file, f.span.start),
                            any_this: false,
                        });
                    }
                }
                Declaration::VariableDeclaration(v) => {
                    for d in &v.declarations {
                        let Some(id) = d.id.get_binding_identifier().filter(|id| is_exported(id))
                        else {
                            continue;
                        };
                        if let Some(sym) = id.symbol_id.get()
                            && self.is_mutated(file, sym)
                        {
                            if self.mutated_export_may_hold_code(file, sym, d.init.as_ref()) {
                                unread.push(self.p.loc(file, id.span.start));
                            }
                            continue;
                        }
                        if let Some(init) = &d.init {
                            self.generic_value(
                                file,
                                id.name.as_str(),
                                init,
                                None,
                                false,
                                false,
                                0,
                                &mut visited,
                                &mut out,
                                &mut unread,
                            );
                        }
                    }
                }
                _ => {}
            }
        }
        (out, unread)
    }

    #[allow(clippy::too_many_arguments)]
    fn generic_value(
        &mut self,
        file: FileId,
        name: &str,
        e: &'a Expression<'a>,
        at: Option<Loc>,
        any_this: bool,
        in_call: bool,
        depth: u32,
        visited: &mut HashSet<(FileId, SymbolId)>,
        out: &mut Vec<GenericExport<'a>>,
        unread: &mut Vec<Loc>,
    ) {
        if depth > 8 {
            if has_code(e) || self.expr_names_code(file, e, 0) {
                unread.push(at.unwrap_or_else(|| self.p.loc(file, e.span().start)));
            }
            return;
        }
        match interp::strip_parens(e) {
            Expression::ArrowFunctionExpression(f) => {
                out.push(GenericExport::Func {
                    id: name.to_owned(),
                    func_file: file,
                    kind: FuncKind::Arrow(f),
                    at: at.unwrap_or_else(|| self.p.loc(file, f.span.start)),
                    any_this,
                });
            }
            Expression::FunctionExpression(f) => {
                out.push(GenericExport::Func {
                    id: name.to_owned(),
                    func_file: file,
                    kind: FuncKind::Function(f),
                    at: at.unwrap_or_else(|| self.p.loc(file, f.span.start)),
                    any_this,
                });
            }
            Expression::ClassExpression(c) => {
                // A class expression handed to a mixin call may be transformed
                // by the call: keep it unread rather than guessing.
                if in_call {
                    unread.push(at.unwrap_or_else(|| self.p.loc(file, c.span.start)));
                } else {
                    out.push(GenericExport::Class {
                        name: name.to_owned(),
                        class: ClassRef { file, class: c },
                    });
                }
            }
            Expression::Identifier(id) => {
                let loc = at.unwrap_or_else(|| self.p.loc(file, id.span.start));
                let Some(symbol) = self.symbol_of(file, id) else {
                    return;
                };
                if !visited.insert((file, symbol)) {
                    if self.names_code(file, id, 0) {
                        unread.push(loc);
                    }
                    return;
                }
                if self.is_mutated(file, symbol) {
                    if self.names_code(file, id, 0) {
                        unread.push(loc);
                    }
                    visited.remove(&(file, symbol));
                    return;
                }
                let out_before_id = out.len();
                let unread_before_id = unread.len();
                match self.p.files[file]
                    .semantic
                    .symbol_declaration(symbol)
                    .kind()
                {
                    oxc_ast::AstKind::Function(_) => {
                        if let Some(f) = function_impl(self.p, file, symbol) {
                            out.push(GenericExport::Func {
                                id: name.to_owned(),
                                func_file: file,
                                kind: FuncKind::Function(f),
                                at: loc,
                                any_this,
                            });
                        }
                    }
                    oxc_ast::AstKind::Class(c) => {
                        if in_call {
                            unread.push(loc);
                        } else {
                            out.push(GenericExport::Class {
                                name: name.to_owned(),
                                class: ClassRef { file, class: c },
                            });
                        }
                    }
                    oxc_ast::AstKind::VariableDeclarator(d) => {
                        let named =
                            d.id.get_binding_identifier()
                                .is_some_and(|b| b.symbol_id.get() == Some(symbol));
                        match (&d.init, named) {
                            (Some(init), true) => {
                                self.generic_value(
                                    file,
                                    name,
                                    init,
                                    Some(loc),
                                    any_this,
                                    in_call,
                                    depth + 1,
                                    visited,
                                    out,
                                    unread,
                                );
                            }
                            _ if self.names_code(file, id, 0) => unread.push(loc),
                            _ => {}
                        }
                    }
                    oxc_ast::AstKind::ImportSpecifier(_)
                    | oxc_ast::AstKind::ImportDefaultSpecifier(_)
                        if any_this =>
                    {
                        let local_import = self.p.files[file]
                            .imports
                            .get(&symbol)
                            .is_some_and(|imp| self.p.resolve(file, &imp.specifier).is_some());
                        match self.declaration_through_barrels(file, id) {
                            Some((target_file, target_sym)) if target_file != file => {
                                if self.is_mutated(target_file, target_sym) {
                                    unread.push(loc);
                                } else {
                                    match self.p.files[target_file]
                                        .semantic
                                        .symbol_declaration(target_sym)
                                        .kind()
                                    {
                                        oxc_ast::AstKind::Function(_) => {
                                            if let Some(f) =
                                                function_impl(self.p, target_file, target_sym)
                                            {
                                                out.push(GenericExport::Func {
                                                    id: name.to_owned(),
                                                    func_file: target_file,
                                                    kind: FuncKind::Function(f),
                                                    at: loc,
                                                    any_this,
                                                });
                                            }
                                        }
                                        oxc_ast::AstKind::VariableDeclarator(d)
                                            if d.id.get_binding_identifier().is_some_and(|b| {
                                                b.symbol_id.get() == Some(target_sym)
                                            }) =>
                                        {
                                            if let Some(init) = &d.init {
                                                self.generic_value(
                                                    target_file,
                                                    name,
                                                    init,
                                                    Some(loc),
                                                    any_this,
                                                    in_call,
                                                    depth + 1,
                                                    visited,
                                                    out,
                                                    unread,
                                                );
                                            } else {
                                                unread.push(loc);
                                            }
                                        }
                                        oxc_ast::AstKind::Class(c) => {
                                            if in_call {
                                                unread.push(loc);
                                            } else {
                                                out.push(GenericExport::Class {
                                                    name: name.to_owned(),
                                                    class: ClassRef {
                                                        file: target_file,
                                                        class: c,
                                                    },
                                                });
                                            }
                                        }
                                        _ if in_call => unread.push(loc),
                                        _ => {}
                                    }
                                }
                            }
                            None if local_import => unread.push(loc),
                            _ => {}
                        }
                    }
                    _ => {}
                }
                if out.len() > out_before_id && unread.len() == unread_before_id {
                    self.unwrapped_export_args.insert((file, id.span.start));
                }
                visited.remove(&(file, symbol));
            }
            Expression::ObjectExpression(o) => {
                for prop in &o.properties {
                    match prop {
                        ObjectPropertyKind::ObjectProperty(p) => {
                            if let Some(key) = interp::key_name(&p.key) {
                                let member = format!("{name}.{key}");
                                let prop_out_before = out.len();
                                let prop_unread_before = unread.len();
                                self.generic_value(
                                    file,
                                    &member,
                                    &p.value,
                                    Some(self.p.loc(file, p.span.start)),
                                    true,
                                    in_call,
                                    depth + 1,
                                    visited,
                                    out,
                                    unread,
                                );
                                if in_call
                                    && out.len() == prop_out_before
                                    && unread.len() == prop_unread_before
                                    && !self.is_inert_literal(file, &p.value)
                                {
                                    unread.push(self.p.loc(file, p.span.start));
                                }
                            } else if prop_has_code(prop) || self.expr_names_code(file, &p.value, 0)
                            {
                                unread.push(self.p.loc(file, p.span.start));
                            }
                        }
                        ObjectPropertyKind::MethodProperty(m) => {
                            if m.kind == ObjectMethodKind::Method
                                && m.value.body.is_some()
                                && let Some(key) = interp::key_name(&m.key)
                            {
                                out.push(GenericExport::Func {
                                    id: format!("{name}.{key}"),
                                    func_file: file,
                                    kind: FuncKind::Function(&m.value),
                                    at: self.p.loc(file, m.span.start),
                                    any_this: true,
                                });
                            } else if prop_has_code(prop) {
                                unread.push(self.p.loc(file, m.span.start));
                            }
                        }
                        ObjectPropertyKind::SpreadProperty(s) => {
                            if prop_has_code(prop) || self.expr_names_code(file, &s.argument, 0) {
                                unread.push(self.p.loc(file, s.span.start));
                            }
                        }
                    }
                }
            }
            Expression::CallExpression(call) => {
                // `Object.freeze(expr)` is inert and preserves the wrapped shape.
                if let Some(m) = call.callee.as_member_expression()
                    && self.is_global_in(file, m.object(), "Object")
                    && interp::prop_name(m) == Some("freeze")
                    && let [arg] = call.arguments.as_slice()
                    && let Some(arg_expr) = arg.as_expression()
                {
                    let out_before = out.len();
                    let unread_before = unread.len();
                    let saved_exports = self.unwrapped_exports.clone();
                    let saved_args = self.unwrapped_export_args.clone();
                    let freeze_strict = in_call
                        || matches!(interp::strip_parens(arg_expr), Expression::Identifier(_));
                    self.generic_value(
                        file,
                        name,
                        arg_expr,
                        at,
                        any_this,
                        freeze_strict,
                        depth + 1,
                        visited,
                        out,
                        unread,
                    );
                    if out.len() > out_before && unread.len() == unread_before {
                        self.unwrapped_exports.insert((file, call.span.start));
                    } else {
                        self.unwrapped_exports = saved_exports;
                        self.unwrapped_export_args = saved_args;
                    }
                    return;
                }
                let has_spread = call
                    .arguments
                    .iter()
                    .any(|a| matches!(a, Argument::SpreadElement(_)));
                let code_args: Vec<&'a Expression<'a>> = call
                    .arguments
                    .iter()
                    .filter_map(|a| a.as_expression())
                    .filter(|arg| has_code(arg) || self.expr_names_code(file, arg, 0))
                    .collect();
                if code_args.is_empty() && !has_spread {
                    // An IIFE (`(() => ...)()`) has code in its callee.
                    if has_code(&call.callee) {
                        unread.push(at.unwrap_or_else(|| self.p.loc(file, call.span.start)));
                    }
                    return;
                }
                let non_code_args: Vec<&'a Expression<'a>> = call
                    .arguments
                    .iter()
                    .filter_map(|a| a.as_expression())
                    .filter(|arg| !(has_code(arg) || self.expr_names_code(file, arg, 0)))
                    .collect();
                let non_code_safe = !has_spread
                    && non_code_args
                        .into_iter()
                        .all(|arg| self.is_inert_literal(file, arg));
                if !code_args.is_empty()
                    && non_code_safe
                    && self.is_safe_export_wrapper(file, &call.callee, 0)
                {
                    let out_before = out.len();
                    let unread_before = unread.len();
                    let saved_exports = self.unwrapped_exports.clone();
                    let saved_args = self.unwrapped_export_args.clone();
                    let mut all_extracted = true;
                    for (idx, arg) in code_args.iter().enumerate() {
                        let arg_name = if code_args.len() == 1 {
                            name.to_owned()
                        } else {
                            format!("{name}${}", idx + 1)
                        };
                        let arg_at = if code_args.len() == 1 {
                            at.clone()
                                .or_else(|| Some(self.p.loc(file, arg.span().start)))
                        } else {
                            Some(self.p.loc(file, arg.span().start))
                        };
                        let arg_out_before = out.len();
                        let arg_unread_before = unread.len();
                        self.generic_value(
                            file,
                            &arg_name,
                            arg,
                            arg_at.clone(),
                            true,
                            true,
                            depth + 1,
                            visited,
                            out,
                            unread,
                        );
                        if out.len() == arg_out_before || unread.len() > arg_unread_before {
                            all_extracted = false;
                            unread.truncate(arg_unread_before);
                            unread
                                .push(arg_at.unwrap_or_else(|| self.p.loc(file, arg.span().start)));
                        }
                    }
                    if all_extracted && unread.len() == unread_before {
                        self.unwrapped_exports.insert((file, call.span.start));
                    } else {
                        out.truncate(out_before);
                        self.unwrapped_exports = saved_exports;
                        self.unwrapped_export_args = saved_args;
                    }
                } else {
                    unread.push(at.unwrap_or_else(|| self.p.loc(file, call.span.start)));
                }
            }
            other => {
                if has_code(other) || self.expr_names_code(file, other, 0) {
                    unread.push(at.unwrap_or_else(|| self.p.loc(file, other.span().start)));
                }
            }
        }
    }

    /// Whether an exported mutated variable (`export let`) may hold code either
    /// from its initializer or from any reassignment in `file`.
    fn mutated_export_may_hold_code(
        &self,
        file: FileId,
        symbol: SymbolId,
        init: Option<&'a Expression<'a>>,
    ) -> bool {
        if let Some(init) = init {
            if has_code(init)
                || self.expr_names_code(file, init, 0)
                || !self.is_inert_literal(file, init)
            {
                return true;
            }
        } else {
            return true;
        }
        let sem = &self.p.files[file].semantic;
        for r in sem.scoping().get_resolved_references(symbol) {
            if !r.is_write() {
                continue;
            }
            let mut node = r.node_id();
            loop {
                let parent = sem.nodes().parent_id(node);
                if parent == node {
                    return true;
                }
                match sem.nodes().kind(parent) {
                    oxc_ast::AstKind::AssignmentExpression(a) => {
                        if has_code(&a.right)
                            || self.expr_names_code(file, &a.right, 0)
                            || !self.is_inert_literal(file, &a.right)
                        {
                            return true;
                        }
                        break;
                    }
                    oxc_ast::AstKind::UpdateExpression(_) => break,
                    oxc_ast::AstKind::IdentifierReference(_)
                    | oxc_ast::AstKind::ParenthesizedExpression(_) => node = parent,
                    _ => return true,
                }
            }
        }
        false
    }

    /// Whether an expression is an inert data literal with no references,
    /// calls, member accesses, or spreads.
    fn is_inert_literal(&self, file: FileId, e: &Expression<'_>) -> bool {
        match interp::strip_parens(e) {
            Expression::StringLiteral(_)
            | Expression::NumericLiteral(_)
            | Expression::BooleanLiteral(_)
            | Expression::NullLiteral(_)
            | Expression::BigIntLiteral(_)
            | Expression::RegExpLiteral(_) => true,
            Expression::Identifier(id) => {
                id.name == "undefined" && self.symbol_of(file, id).is_none()
            }
            Expression::TemplateLiteral(t) => t.expressions.is_empty(),
            Expression::UnaryExpression(u) => {
                matches!(
                    u.operator,
                    UnaryOperator::UnaryNegation
                        | UnaryOperator::UnaryPlus
                        | UnaryOperator::LogicalNot
                        | UnaryOperator::BitwiseNot
                        | UnaryOperator::Void
                ) && self.is_inert_literal(file, &u.argument)
            }
            Expression::ArrayExpression(a) => a.elements.iter().all(|el| match el {
                ArrayExpressionElement::Elision(_) => true,
                ArrayExpressionElement::SpreadElement(_) => false,
                other => other
                    .as_expression()
                    .is_some_and(|e| self.is_inert_literal(file, e)),
            }),
            Expression::ObjectExpression(o) => o.properties.iter().all(|p| match p {
                ObjectPropertyKind::ObjectProperty(p) => {
                    interp::key_name(&p.key).is_some() && self.is_inert_literal(file, &p.value)
                }
                _ => false,
            }),
            _ => false,
        }
    }

    /// Whether `callee` in `export const h = callee(..., fn)` is guaranteed not
    /// to reach the database or invoke hidden code on its own: an external
    /// non-data-access package import, a project pure pass-through wrapper, or
    /// a curried call of one with inert literal arguments.
    fn is_safe_export_wrapper(
        &mut self,
        file: FileId,
        callee: &'a Expression<'a>,
        curry_depth: u32,
    ) -> bool {
        if curry_depth > 4 {
            return false;
        }
        match interp::strip_parens(callee) {
            Expression::Identifier(id) => {
                let Some(symbol) = self.symbol_of(file, id) else {
                    // Global (e.g. `setInterval`, `eval`): not a safe wrapper.
                    return false;
                };
                if self.is_external_non_data_import(file, symbol) {
                    return true;
                }
                let Some((def_file, def_sym)) = self.declaration_through_barrels(file, id) else {
                    return false;
                };
                if self.is_mutated(def_file, def_sym) {
                    return false;
                }
                match self.module_value(def_file, def_sym) {
                    Value::Func(func) => self.is_pure_passthrough_wrapper(&func, curry_depth),
                    _ => false,
                }
            }
            Expression::StaticMemberExpression(s) => {
                // External namespace/member wrapper (e.g. `pkg.asyncHandler(fn)`).
                // Project-local member wrappers (`obj.wrap`, `Cls.wrap`) stay
                // unread to avoid getter side-effects and monkey-patching.
                self.root_is_external_import(file, &s.object)
            }
            Expression::CallExpression(inner) => {
                let args_safe = inner.arguments.iter().all(|a| {
                    a.as_expression()
                        .is_some_and(|arg| self.is_inert_literal(file, arg))
                });
                args_safe && self.is_safe_export_wrapper(file, &inner.callee, curry_depth + 1)
            }
            _ => false,
        }
    }

    fn is_external_non_data_import(&self, file: FileId, symbol: SymbolId) -> bool {
        let Some(import) = self.p.files[file].imports.get(&symbol) else {
            return false;
        };
        if self.p.resolve(file, &import.specifier).is_some() {
            return false;
        }
        let spec_lower = import.specifier.to_ascii_lowercase();
        if spec_lower.contains("prisma") {
            return false;
        }
        !matches!(
            &import.name,
            crate::project::ImportName::Named(n)
                if self.p.data.is_client_class(n)
                    || !matches!(
                        self.p.data.package_import(&self.p.schema, n),
                        Value::Unknown
                    )
        )
    }

    fn root_is_external_import(&self, file: FileId, e: &'a Expression<'a>) -> bool {
        match interp::strip_parens(e) {
            Expression::Identifier(id) => self
                .symbol_of(file, id)
                .is_some_and(|sym| self.is_external_non_data_import(file, sym)),
            Expression::StaticMemberExpression(s) => self.root_is_external_import(file, &s.object),
            _ => false,
        }
    }

    /// Whether a project function is syntactically a pure pass-through wrapper:
    /// references no module-level or outer state, invokes only its own callback
    /// parameter(s) (optionally wrapped in `Promise.resolve(...).catch(noop)`
    /// or a `try { ... } catch {}`), and has no side-effecting defaults.
    fn is_pure_passthrough_wrapper(&self, func: &Rc<Func<'a>>, curry_depth: u32) -> bool {
        let file = func.file;
        let (params, body_expr, body_stmts) = match func.kind {
            FuncKind::Function(f) => {
                let Some(body) = &f.body else {
                    return false;
                };
                (&*f.params, None, Some(body.statements.as_slice()))
            }
            FuncKind::Arrow(a) => match &a.body {
                ArrowFunctionBody::FunctionBody(body) => {
                    (&*a.params, None, Some(body.statements.as_slice()))
                }
                other => (&*a.params, other.as_expression(), None),
            },
        };
        self.check_wrapper_fn(file, params, body_expr, body_stmts, curry_depth)
    }

    fn check_wrapper_fn(
        &self,
        file: FileId,
        params: &FormalParameters<'_>,
        body_expr: Option<&Expression<'_>>,
        body_stmts: Option<&[Statement<'_>]>,
        curry_depth: u32,
    ) -> bool {
        let Some(wrapper_params) = self.collect_inert_param_symbols(file, params) else {
            return false;
        };
        let returned = match (body_expr, body_stmts) {
            (Some(e), _) => Some(e),
            (None, Some([Statement::ReturnStatement(r)])) => r.argument.as_ref(),
            _ => None,
        };
        let Some(ret) = returned else {
            return false;
        };
        let ret = interp::strip_parens(ret);
        if curry_depth > 0 {
            return match ret {
                Expression::ArrowFunctionExpression(a) => match &a.body {
                    ArrowFunctionBody::FunctionBody(body) => self.check_wrapper_fn(
                        file,
                        &a.params,
                        None,
                        Some(&body.statements),
                        curry_depth - 1,
                    ),
                    other => self.check_wrapper_fn(
                        file,
                        &a.params,
                        other.as_expression(),
                        None,
                        curry_depth - 1,
                    ),
                },
                Expression::FunctionExpression(f) => f.body.as_ref().is_some_and(|body| {
                    self.check_wrapper_fn(
                        file,
                        &f.params,
                        None,
                        Some(&body.statements),
                        curry_depth - 1,
                    )
                }),
                _ => false,
            };
        }
        // `(fn) => fn`
        if let Expression::Identifier(id) = ret {
            return self
                .symbol_of(file, id)
                .is_some_and(|s| wrapper_params.contains(&s));
        }
        // `(fn) => (...args) => fn(...args)` (or `Promise.resolve(fn(...args)).catch(...)`)
        match ret {
            Expression::ArrowFunctionExpression(a) => {
                let Some(inner_params) = self.collect_inert_param_symbols(file, &a.params) else {
                    return false;
                };
                match &a.body {
                    ArrowFunctionBody::FunctionBody(body) => self.is_pure_forwarding_stmts(
                        file,
                        &body.statements,
                        &wrapper_params,
                        &inner_params,
                    ),
                    other => other.as_expression().is_some_and(|e| {
                        self.is_pure_forwarding_expr(file, e, &wrapper_params, &inner_params)
                    }),
                }
            }
            Expression::FunctionExpression(f) => {
                let Some(body) = &f.body else {
                    return false;
                };
                let Some(inner_params) = self.collect_inert_param_symbols(file, &f.params) else {
                    return false;
                };
                self.is_pure_forwarding_stmts(
                    file,
                    &body.statements,
                    &wrapper_params,
                    &inner_params,
                )
            }
            _ => false,
        }
    }

    fn collect_inert_param_symbols(
        &self,
        file: FileId,
        params: &FormalParameters<'_>,
    ) -> Option<HashSet<SymbolId>> {
        let mut syms = HashSet::new();
        for p in &params.items {
            if let Some(init) = &p.initializer
                && !self.is_inert_literal(file, init)
            {
                return None;
            }
            let BindingPattern::BindingIdentifier(id) = &p.pattern else {
                return None;
            };
            syms.insert(id.symbol_id.get()?);
        }
        if let Some(rest) = &params.rest {
            let BindingPattern::BindingIdentifier(id) = &rest.rest.argument else {
                return None;
            };
            syms.insert(id.symbol_id.get()?);
        }
        Some(syms)
    }

    fn is_pure_forwarding_stmts(
        &self,
        file: FileId,
        stmts: &[Statement<'_>],
        wrapper_params: &HashSet<SymbolId>,
        inner_params: &HashSet<SymbolId>,
    ) -> bool {
        match stmts {
            [Statement::ReturnStatement(r)] => r.argument.as_ref().is_none_or(|e| {
                self.is_pure_forwarding_expr(file, e, wrapper_params, inner_params)
            }),
            [Statement::ExpressionStatement(s)] => {
                self.is_pure_forwarding_expr(file, &s.expression, wrapper_params, inner_params)
            }
            [Statement::TryStatement(t)] => {
                let try_ok = self.is_pure_forwarding_stmts(
                    file,
                    &t.block.body,
                    wrapper_params,
                    inner_params,
                );
                let catch_ok = t
                    .handler
                    .as_ref()
                    .is_none_or(|h| self.is_inert_block(file, &h.body.body));
                let fin_ok = t
                    .finalizer
                    .as_ref()
                    .is_none_or(|f| self.is_inert_block(file, &f.body));
                try_ok && catch_ok && fin_ok
            }
            _ => false,
        }
    }

    fn is_inert_block(&self, file: FileId, stmts: &[Statement<'_>]) -> bool {
        match stmts {
            [] => true,
            [Statement::ReturnStatement(r)] => r
                .argument
                .as_ref()
                .is_none_or(|e| self.is_inert_literal(file, e)),
            _ => false,
        }
    }

    fn is_inert_callback(&self, file: FileId, e: &Expression<'_>) -> bool {
        match interp::strip_parens(e) {
            Expression::ArrowFunctionExpression(a) => {
                self.collect_inert_param_symbols(file, &a.params).is_some()
                    && match &a.body {
                        ArrowFunctionBody::FunctionBody(body) => {
                            self.is_inert_block(file, &body.statements)
                        }
                        other => other
                            .as_expression()
                            .is_some_and(|e| self.is_inert_literal(file, e)),
                    }
            }
            Expression::FunctionExpression(f) => {
                self.collect_inert_param_symbols(file, &f.params).is_some()
                    && f.body
                        .as_ref()
                        .is_some_and(|b| self.is_inert_block(file, &b.statements))
            }
            _ => false,
        }
    }

    fn is_pure_forwarding_expr(
        &self,
        file: FileId,
        e: &Expression<'_>,
        wrapper_params: &HashSet<SymbolId>,
        inner_params: &HashSet<SymbolId>,
    ) -> bool {
        match interp::strip_parens(e) {
            Expression::AwaitExpression(a) => {
                self.is_pure_forwarding_expr(file, &a.argument, wrapper_params, inner_params)
            }
            Expression::CallExpression(call) => {
                // Direct call to a wrapper callback parameter: `fn(...args)`.
                if let Expression::Identifier(id) = interp::strip_parens(&call.callee)
                    && self
                        .symbol_of(file, id)
                        .is_some_and(|s| wrapper_params.contains(&s))
                {
                    return call.arguments.iter().all(|a| match a {
                        Argument::SpreadElement(s) => {
                            if let Expression::Identifier(id) = interp::strip_parens(&s.argument) {
                                self.symbol_of(file, id)
                                    .is_some_and(|sym| inner_params.contains(&sym))
                            } else {
                                false
                            }
                        }
                        other => other.as_expression().is_some_and(|arg| {
                            self.is_inert_literal(file, arg)
                                || matches!(
                                    interp::strip_parens(arg),
                                    Expression::Identifier(id)
                                        if self
                                            .symbol_of(file, id)
                                            .is_some_and(|sym| inner_params.contains(&sym))
                                )
                        }),
                    });
                }
                // `Promise.resolve(<fwd>)` and `.then/.catch/.finally(<inert>)`.
                if let Some(m) = call.callee.as_member_expression() {
                    let prop = interp::prop_name(m);
                    if self.is_global_in(file, m.object(), "Promise")
                        && prop == Some("resolve")
                        && let [arg] = call.arguments.as_slice()
                        && let Some(arg_expr) = arg.as_expression()
                    {
                        return self.is_pure_forwarding_expr(
                            file,
                            arg_expr,
                            wrapper_params,
                            inner_params,
                        );
                    }
                    if matches!(prop, Some("catch" | "finally" | "then"))
                        && self.is_pure_forwarding_expr(
                            file,
                            m.object(),
                            wrapper_params,
                            inner_params,
                        )
                        && call.arguments.iter().all(|a| {
                            a.as_expression().is_some_and(|arg| {
                                self.is_inert_literal(file, arg)
                                    || self.is_inert_callback(file, arg)
                            })
                        })
                    {
                        return true;
                    }
                }
                false
            }
            _ => false,
        }
    }

    fn is_global_in(&self, file: FileId, e: &Expression<'_>, name: &str) -> bool {
        match interp::strip_parens(e) {
            Expression::Identifier(id) => id.name == name && self.symbol_of(file, id).is_none(),
            _ => false,
        }
    }

    /// Whether an expression holds code or references a binding that holds code.
    fn expr_names_code(&self, file: FileId, e: &'a Expression<'a>, depth: u32) -> bool {
        if depth > 8 {
            return has_code(e);
        }
        if has_code(e) {
            return true;
        }
        match interp::strip_parens(e) {
            Expression::Identifier(id) => self.names_code(file, id, depth + 1),
            Expression::ObjectExpression(o) => o.properties.iter().any(|p| match p {
                ObjectPropertyKind::ObjectProperty(p) => {
                    self.expr_names_code(file, &p.value, depth + 1)
                }
                ObjectPropertyKind::SpreadProperty(s) => {
                    self.expr_names_code(file, &s.argument, depth + 1)
                }
                ObjectPropertyKind::MethodProperty(_) => true,
            }),
            Expression::ArrayExpression(a) => a.elements.iter().any(|el| match el {
                ArrayExpressionElement::SpreadElement(s) => {
                    self.expr_names_code(file, &s.argument, depth + 1)
                }
                other => other
                    .as_expression()
                    .is_some_and(|e| self.expr_names_code(file, e, depth + 1)),
            }),
            Expression::StaticMemberExpression(s) => {
                self.expr_names_code(file, &s.object, depth + 1)
            }
            Expression::ComputedMemberExpression(c) => {
                self.expr_names_code(file, &c.object, depth + 1)
                    || self.expr_names_code(file, &c.expression, depth + 1)
            }
            Expression::ConditionalExpression(c) => {
                self.expr_names_code(file, &c.consequent, depth + 1)
                    || self.expr_names_code(file, &c.alternate, depth + 1)
            }
            Expression::LogicalExpression(l) => {
                self.expr_names_code(file, &l.left, depth + 1)
                    || self.expr_names_code(file, &l.right, depth + 1)
            }
            Expression::SequenceExpression(s) => s
                .expressions
                .iter()
                .any(|e| self.expr_names_code(file, e, depth + 1)),
            Expression::CallExpression(c) => {
                self.expr_names_code(file, &c.callee, depth + 1)
                    || c.arguments.iter().any(|a| match a {
                        Argument::SpreadElement(s) => {
                            self.expr_names_code(file, &s.argument, depth + 1)
                        }
                        other => other
                            .as_expression()
                            .is_some_and(|e| self.expr_names_code(file, e, depth + 1)),
                    })
            }
            Expression::NewExpression(n) => {
                self.expr_names_code(file, &n.callee, depth + 1)
                    || n.arguments.iter().any(|a| match a {
                        Argument::SpreadElement(s) => {
                            self.expr_names_code(file, &s.argument, depth + 1)
                        }
                        other => other
                            .as_expression()
                            .is_some_and(|e| self.expr_names_code(file, e, depth + 1)),
                    })
            }
            _ => false,
        }
    }

    /// Whether an identifier of `file` names code: a function declaration (or
    /// overload), a class, or a `const`/`let` whose initializer holds code.
    fn names_code(&self, file: FileId, id: &IdentifierReference<'a>, depth: u32) -> bool {
        if depth > 8 {
            return false;
        }
        let Some((f, symbol)) = self.declaration_through_barrels(file, id) else {
            // A local project import that could not be resolved to a single
            // binding (namespace import, star re-export, anonymous default)
            // may hold code: keep it unread rather than silently dropping it.
            return self.symbol_of(file, id).is_some_and(|sym| {
                self.p.files[file]
                    .imports
                    .get(&sym)
                    .is_some_and(|imp| self.p.resolve(file, &imp.specifier).is_some())
            });
        };
        match self.p.files[f].semantic.symbol_declaration(symbol).kind() {
            oxc_ast::AstKind::Function(_) | oxc_ast::AstKind::Class(_) => true,
            oxc_ast::AstKind::VariableDeclarator(d) => {
                if self.is_mutated(f, symbol) {
                    self.mutated_export_may_hold_code(f, symbol, d.init.as_ref())
                } else {
                    d.init
                        .as_ref()
                        .is_some_and(|e| self.expr_names_code(f, e, depth + 1))
                }
            }
            _ => false,
        }
    }

    /// Extracts a public class property of an exported concrete class in
    /// generic mode: inline arrows/functions, aliases to functions/overloads/
    /// methods (`cancel = doCancel`), and functions handed to a safe wrapper.
    /// Any other field that may hold code is recorded in `uncovered` (`UNREAD`).
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn extract_class_prop_generic(
        &mut self,
        class: ClassRef<'a>,
        class_name: &str,
        declaring: ClassRef<'a>,
        prop: &'a PropertyDefinition<'a>,
        trigger: &Trigger,
        seen: &mut HashSet<(bool, String)>,
        processes: &mut Vec<ir::Process>,
        processed: &mut HashSet<(usize, String)>,
    ) {
        if prop.accessibility == Some(TSAccessibility::Private) || prop.key.is_private_identifier()
        {
            return;
        }
        let Some(raw_value) = &prop.value else {
            return;
        };
        let value = interp::strip_parens(raw_value);
        let Some(name) = interp::key_name(&prop.key) else {
            if has_code(value) || self.expr_names_code(declaring.file, value, 0) {
                self.uncovered.insert(Uncovered {
                    at: self.p.loc(declaring.file, prop.span.start),
                    why: UNREAD.to_owned(),
                });
            }
            return;
        };
        if !seen.insert((prop.r#static, name.clone())) {
            return;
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
        let at = self.p.loc(declaring.file, prop.span.start);
        let id = format!("{class_name}.{name}");

        let mut extracted: Vec<(
            FileId,
            Option<ClassRef<'a>>,
            Value<'a>,
            FuncKind<'a>,
            String,
        )> = Vec::new();
        let mut mark_unread = false;

        match value {
            Expression::ArrowFunctionExpression(f) => {
                extracted.push((
                    declaring.file,
                    Some(declaring),
                    this.clone(),
                    FuncKind::Arrow(f),
                    id,
                ));
            }
            Expression::FunctionExpression(f) => {
                extracted.push((
                    declaring.file,
                    Some(declaring),
                    this.clone(),
                    FuncKind::Function(f),
                    id,
                ));
            }
            Expression::Identifier(_) | Expression::StaticMemberExpression(_) => {
                match self.eval_pure_this(declaring.file, value, this.clone()) {
                    Value::Func(func) => {
                        let entry_this = match func.kind {
                            FuncKind::Function(_) => this.clone(),
                            FuncKind::Arrow(_) => func.this.clone(),
                        };
                        extracted.push((
                            func.file,
                            func.home.or(Some(declaring)),
                            entry_this,
                            func.kind,
                            id,
                        ));
                    }
                    val @ (Value::Bool(_)
                    | Value::Num(_)
                    | Value::Str(_)
                    | Value::Null
                    | Value::Undefined
                    | Value::Enum(_)
                    | Value::Decimal(_)
                    | Value::Time(_)) => {
                        if self.field_written(&name, class)
                            || (matches!(value, Expression::StaticMemberExpression(_))
                                && !matches!(val, Value::Enum(_)))
                        {
                            mark_unread = true;
                        } else {
                            return;
                        }
                    }
                    _ => mark_unread = true,
                }
            }
            Expression::CallExpression(call) => {
                let has_spread = call
                    .arguments
                    .iter()
                    .any(|a| matches!(a, Argument::SpreadElement(_)));
                let code_args: Vec<&'a Expression<'a>> = call
                    .arguments
                    .iter()
                    .filter_map(|a| a.as_expression())
                    .filter(|arg| has_code(arg) || self.expr_names_code(declaring.file, arg, 0))
                    .collect();
                let non_code_args: Vec<&'a Expression<'a>> = call
                    .arguments
                    .iter()
                    .filter_map(|a| a.as_expression())
                    .filter(|arg| !(has_code(arg) || self.expr_names_code(declaring.file, arg, 0)))
                    .collect();
                let non_code_safe = !has_spread
                    && non_code_args
                        .into_iter()
                        .all(|arg| self.is_inert_literal(declaring.file, arg));
                if !code_args.is_empty()
                    && non_code_safe
                    && self.is_safe_export_wrapper(declaring.file, &call.callee, 0)
                {
                    let mut ok = true;
                    for (idx, arg) in code_args.iter().enumerate() {
                        let arg_id = if code_args.len() == 1 {
                            id.clone()
                        } else {
                            format!("{id}${}", idx + 1)
                        };
                        match interp::strip_parens(arg) {
                            Expression::ArrowFunctionExpression(f) => {
                                extracted.push((
                                    declaring.file,
                                    Some(declaring),
                                    this.clone(),
                                    FuncKind::Arrow(f),
                                    arg_id,
                                ));
                            }
                            Expression::FunctionExpression(f) => {
                                extracted.push((
                                    declaring.file,
                                    Some(declaring),
                                    Value::Reaching(Rc::new(Vec::new())),
                                    FuncKind::Function(f),
                                    arg_id,
                                ));
                            }
                            Expression::Identifier(_) | Expression::StaticMemberExpression(_) => {
                                match self.eval_pure_this(declaring.file, arg, this.clone()) {
                                    Value::Func(func) => {
                                        let entry_this = match func.kind {
                                            FuncKind::Function(_) => {
                                                Value::Reaching(Rc::new(Vec::new()))
                                            }
                                            FuncKind::Arrow(_) => func.this.clone(),
                                        };
                                        extracted.push((
                                            func.file,
                                            func.home.or(Some(declaring)),
                                            entry_this,
                                            func.kind,
                                            arg_id,
                                        ));
                                    }
                                    _ => ok = false,
                                }
                            }
                            _ => ok = false,
                        }
                    }
                    if !ok {
                        mark_unread = true;
                    }
                } else {
                    mark_unread = true;
                }
            }
            other => {
                if has_code(other)
                    || self.expr_names_code(declaring.file, other, 0)
                    || matches!(
                        other,
                        Expression::ComputedMemberExpression(_)
                            | Expression::ConditionalExpression(_)
                            | Expression::LogicalExpression(_)
                    )
                {
                    mark_unread = true;
                }
            }
        }

        if !extracted.is_empty() && self.field_written(&name, class) {
            mark_unread = true;
        }
        for (func_file, home, entry_this, kind, entry_id) in extracted {
            let entry = self.generic_entry(
                func_file,
                home,
                entry_this,
                kind,
                entry_id,
                at.clone(),
                trigger.clone(),
            );
            if let Some(process) = entry {
                processes.push(process);
                if !prop.r#static {
                    processed.insert((declaring.key(), name.clone()));
                }
            }
        }
        if mark_unread {
            self.uncovered.insert(Uncovered {
                at,
                why: UNREAD.to_owned(),
            });
        }
    }

    /// The parameters of an entry point of generic mode, by what their
    /// declared types say. A class, client, union of classes (and nullish),
    /// or destructured/literal object type holding classes is resolved member
    /// by member. Plain data stays an input (`Value::Name`). Anything else
    /// (no type, `any`, `unknown`, unresolvable external type, mutated
    /// binding, `...rest` on a non-plain object) becomes `Value::Reaching`
    /// so a call through it is havoc, never silence.
    pub(crate) fn typed_params(
        &mut self,
        file: FileId,
        params: &'a FormalParameters<'a>,
    ) -> HashMap<SymbolId, Value<'a>> {
        let mut out = HashMap::new();
        for param in &params.items {
            let ty = param.type_annotation.as_deref();
            let destructured = matches!(param.pattern, BindingPattern::ObjectPattern(_));
            let shape = match ty {
                Some(ty) => {
                    let mut s = self.resolve_param_type(file, &ty.type_annotation, destructured, 0);
                    if param.optional {
                        s = match s {
                            ParamShape::Plain => ParamShape::Plain,
                            ParamShape::Val(v) => {
                                ParamShape::Val(interp::one_of(vec![v, Value::Undefined]))
                            }
                            ParamShape::Obj(_) | ParamShape::UnionObj(_) | ParamShape::Opaque => {
                                ParamShape::Opaque
                            }
                        };
                    }
                    if let Some(init) = &param.initializer
                        && !self.is_plain_default_expr(file, init)
                    {
                        s = ParamShape::Opaque;
                    }
                    s
                }
                // `now = new Date()` or a primitive literal: plain; any other
                // untyped default (`opts = {}`, `x = make()`) is opaque (havoc
                // on call).
                None => match &param.initializer {
                    Some(init) if self.is_plain_default_expr(file, init) => ParamShape::Plain,
                    _ => ParamShape::Opaque,
                },
            };
            self.bind_typed_pattern(file, &param.pattern, &shape, &mut out);
        }
        if let Some(rest) = &params.rest {
            let shape = match rest.type_annotation.as_deref() {
                Some(ty) => self.resolve_param_type(file, &ty.type_annotation, false, 0),
                None => ParamShape::Opaque,
            };
            let rest_shape = match shape {
                ParamShape::Plain => ParamShape::Plain,
                _ => ParamShape::Opaque,
            };
            self.bind_typed_pattern(file, &rest.rest.argument, &rest_shape, &mut out);
        }
        out
    }

    /// Evaluates every default initializer on `params` (both top-level parameter
    /// initializers and nested destructuring defaults) inside an opaque branch
    /// so side-effecting defaults in generic entry points are modeled instead of
    /// silently dropped.
    pub(crate) fn eval_entry_param_defaults(&mut self, params: &'a FormalParameters<'a>) {
        for param in &params.items {
            if let Some(init) = &param.initializer {
                self.eval_optional_default(init);
            }
            self.eval_pattern_defaults(&param.pattern);
        }
        if let Some(rest) = &params.rest {
            self.eval_pattern_defaults(&rest.rest.argument);
        }
    }

    fn eval_pattern_defaults(&mut self, pattern: &'a BindingPattern<'a>) {
        match pattern {
            BindingPattern::BindingIdentifier(_) => {}
            BindingPattern::AssignmentPattern(p) => {
                self.eval_optional_default(&p.right);
                self.eval_pattern_defaults(&p.left);
            }
            BindingPattern::ObjectPattern(p) => {
                for prop in &p.properties {
                    if prop.key.static_name().is_none()
                        && let Some(expr) = prop.key.as_expression()
                    {
                        self.eval(expr);
                    }
                    self.eval_pattern_defaults(&prop.value);
                }
                if let Some(rest) = &p.rest {
                    self.eval_pattern_defaults(&rest.argument);
                }
            }
            BindingPattern::ArrayPattern(p) => {
                for elem in p.elements.iter().flatten() {
                    self.eval_pattern_defaults(elem);
                }
                if let Some(rest) = &p.rest {
                    self.eval_pattern_defaults(&rest.argument);
                }
            }
        }
    }

    fn eval_optional_default(&mut self, init: &'a Expression<'a>) {
        let ops = self.capture(|x| {
            x.eval(init);
        });
        if !ops.is_empty() {
            let site = self.site(init.span());
            self.emit(IOp::If {
                cond: ICond::Opaque,
                site,
                then: ops,
                otherwise: Vec::new(),
            });
        }
    }

    /// Whether an untyped default initializer is guaranteed to be plain data:
    /// a primitive literal or global `new Date(...)` with primitive literal
    /// arguments. Objects (`{}`), arrays, identifiers, and calls stay opaque.
    fn is_plain_default_expr(&self, file: FileId, e: &Expression<'_>) -> bool {
        // Strip only parenthesized expressions — NOT TypeScript casts/assertions
        // (`undefined as unknown as Service`), which infer a non-plain type.
        let mut e = e;
        while let Expression::ParenthesizedExpression(p) = e {
            e = &p.expression;
        }
        match e {
            Expression::StringLiteral(_)
            | Expression::NumericLiteral(_)
            | Expression::BooleanLiteral(_)
            | Expression::NullLiteral(_)
            | Expression::BigIntLiteral(_) => true,
            Expression::Identifier(id) => {
                id.name == "undefined" && self.symbol_of(file, id).is_none()
            }
            Expression::TemplateLiteral(t) => t.expressions.is_empty(),
            Expression::UnaryExpression(u) => {
                matches!(
                    u.operator,
                    UnaryOperator::UnaryNegation
                        | UnaryOperator::UnaryPlus
                        | UnaryOperator::LogicalNot
                        | UnaryOperator::BitwiseNot
                        | UnaryOperator::Void
                ) && self.is_plain_default_expr(file, &u.argument)
            }
            Expression::NewExpression(n) => {
                self.is_global_in(file, &n.callee, "Date")
                    && n.arguments.iter().all(|a| {
                        a.as_expression()
                            .is_some_and(|arg| self.is_plain_default_expr(file, arg))
                    })
            }
            Expression::StaticMemberExpression(s) => {
                matches!(
                    interp::strip_parens(&s.object),
                    Expression::StaticMemberExpression(inner)
                        if inner.property.name == "env"
                            && self.is_global_in(file, &inner.object, "process")
                )
            }
            _ => false,
        }
    }

    fn bind_typed_pattern(
        &mut self,
        file: FileId,
        pattern: &'a BindingPattern<'a>,
        shape: &ParamShape<'a>,
        out: &mut HashMap<SymbolId, Value<'a>>,
    ) {
        let reaching = || Value::Reaching(Rc::new(Vec::new()));
        match pattern {
            BindingPattern::BindingIdentifier(id) => {
                let Some(symbol) = id.symbol_id.get() else {
                    return;
                };
                match shape {
                    ParamShape::Plain => {}
                    ParamShape::Opaque | ParamShape::Obj(_) | ParamShape::UnionObj(_) => {
                        // Non-destructured object types may carry excess
                        // properties under structural typing or be aliased/
                        // mutated: collapse to `Value::Reaching` (havoc).
                        out.insert(symbol, reaching());
                    }
                    ParamShape::Val(v) => {
                        if self.is_mutated(file, symbol) {
                            out.insert(symbol, reaching());
                        } else {
                            out.insert(symbol, v.clone());
                        }
                    }
                }
            }
            BindingPattern::ObjectPattern(p) => match shape {
                ParamShape::Plain => {
                    for prop in &p.properties {
                        self.bind_typed_pattern(file, &prop.value, &ParamShape::Plain, out);
                    }
                    if let Some(rest) = &p.rest {
                        // Excess properties may exist at run time under
                        // structural typing even on a plain object type.
                        self.bind_typed_pattern(file, &rest.argument, &ParamShape::Opaque, out);
                    }
                }
                ParamShape::Obj(_) => {
                    for prop in &p.properties {
                        let sub = interp::key_name(&prop.key)
                            .and_then(|k| shape.prop(&k).cloned())
                            .unwrap_or(ParamShape::Opaque);
                        self.bind_typed_pattern(file, &prop.value, &sub, out);
                    }
                    if let Some(rest) = &p.rest {
                        // Excess properties may exist at run time under
                        // structural typing.
                        self.bind_typed_pattern(file, &rest.argument, &ParamShape::Opaque, out);
                    }
                }
                ParamShape::UnionObj(arms) => {
                    for prop in &p.properties {
                        let sub = match interp::key_name(&prop.key) {
                            Some(k) => {
                                let members: Vec<ParamShape<'a>> = arms
                                    .iter()
                                    .map(|arm| {
                                        arm.prop(&k)
                                            .cloned()
                                            .unwrap_or(ParamShape::Val(Value::Undefined))
                                    })
                                    .collect();
                                combine_union_shapes(members)
                            }
                            None => ParamShape::Opaque,
                        };
                        self.bind_typed_pattern(file, &prop.value, &sub, out);
                    }
                    if let Some(rest) = &p.rest {
                        self.bind_typed_pattern(file, &rest.argument, &ParamShape::Opaque, out);
                    }
                }
                ParamShape::Opaque | ParamShape::Val(_) => {
                    for id in pattern.get_binding_identifiers() {
                        if let Some(symbol) = id.symbol_id.get() {
                            out.insert(symbol, reaching());
                        }
                    }
                }
            },
            BindingPattern::ArrayPattern(p) => match shape {
                ParamShape::Plain => {
                    for elem in p.elements.iter().flatten() {
                        self.bind_typed_pattern(file, elem, &ParamShape::Plain, out);
                    }
                    if let Some(rest) = &p.rest {
                        self.bind_typed_pattern(file, &rest.argument, &ParamShape::Plain, out);
                    }
                }
                _ => {
                    for id in pattern.get_binding_identifiers() {
                        if let Some(symbol) = id.symbol_id.get() {
                            out.insert(symbol, reaching());
                        }
                    }
                }
            },
            BindingPattern::AssignmentPattern(p) => match shape {
                ParamShape::Plain => {
                    if !self.is_plain_default_expr(file, &p.right) {
                        self.bind_typed_pattern(file, &p.left, &ParamShape::Opaque, out);
                    } else {
                        self.bind_typed_pattern(file, &p.left, &ParamShape::Plain, out);
                    }
                }
                ParamShape::Val(Value::OneOf(alts))
                    if alts.iter().any(|a| matches!(a, Value::Undefined))
                        && !has_call_or_new(&p.right) =>
                {
                    let def = self.eval_pure(file, &p.right);
                    let resolved = match def {
                        Value::Instance(_) | Value::Db(_) | Value::Func(_) | Value::Class(_) => {
                            let merged: Vec<Value<'a>> = alts
                                .iter()
                                .map(|a| match a {
                                    Value::Undefined => def.clone(),
                                    other => other.clone(),
                                })
                                .collect();
                            ParamShape::Val(interp::one_of(merged))
                        }
                        _ => ParamShape::Opaque,
                    };
                    self.bind_typed_pattern(file, &p.left, &resolved, out);
                }
                _ => self.bind_typed_pattern(file, &p.left, &ParamShape::Opaque, out),
            },
        }
    }

    fn resolve_param_type(
        &mut self,
        file: FileId,
        ty: &'a TSType<'a>,
        allow_interface_struct: bool,
        depth: u32,
    ) -> ParamShape<'a> {
        if depth > 8 {
            return ParamShape::Opaque;
        }
        match strip_type_parens(ty) {
            TSType::TSStringKeyword(_)
            | TSType::TSNumberKeyword(_)
            | TSType::TSBooleanKeyword(_)
            | TSType::TSBigIntKeyword(_)
            | TSType::TSNullKeyword(_)
            | TSType::TSUndefinedKeyword(_)
            | TSType::TSVoidKeyword(_)
            | TSType::TSLiteralType(_)
            | TSType::TSTemplateLiteralType(_) => ParamShape::Plain,
            TSType::TSArrayType(a) => {
                if matches!(
                    self.resolve_param_type(file, &a.element_type, false, depth + 1),
                    ParamShape::Plain
                ) {
                    ParamShape::Plain
                } else {
                    ParamShape::Opaque
                }
            }
            TSType::TSUnionType(u) => {
                let mut shapes = Vec::with_capacity(u.types.len());
                let mut nullish_and_classes = Vec::with_capacity(u.types.len());
                for t in &u.types {
                    let s = self.resolve_param_type(file, t, allow_interface_struct, depth + 1);
                    let alt = match &s {
                        ParamShape::Plain => match strip_type_parens(t) {
                            TSType::TSNullKeyword(_) => Some(Value::Null),
                            TSType::TSUndefinedKeyword(_) | TSType::TSVoidKeyword(_) => {
                                Some(Value::Undefined)
                            }
                            _ => None,
                        },
                        ParamShape::Val(v) => Some(v.clone()),
                        _ => None,
                    };
                    shapes.push(s);
                    nullish_and_classes.push(alt);
                }
                if shapes.iter().all(|s| matches!(s, ParamShape::Plain)) {
                    return ParamShape::Plain;
                }
                if shapes.iter().any(|s| matches!(s, ParamShape::Opaque)) {
                    return ParamShape::Opaque;
                }
                // Union of object types (e.g. `{ repo: CardRepo } | { repo: BankRepo }`).
                if shapes
                    .iter()
                    .all(|s| matches!(s, ParamShape::Obj(_) | ParamShape::UnionObj(_)))
                {
                    return combine_union_shapes(shapes);
                }
                // Union of classes / DB clients / unresolved interfaces / nullish.
                if nullish_and_classes.iter().all(Option::is_some) {
                    let mut alts = Vec::new();
                    for v in nullish_and_classes.into_iter().flatten() {
                        match v {
                            Value::OneOf(inner) => alts.extend(inner.iter().cloned()),
                            other => alts.push(other),
                        }
                    }
                    let combined = interp::one_of(alts);
                    if let Value::OneOf(ref items) = combined
                        && items.len() > MAX_UNION_ALTS
                    {
                        return ParamShape::Opaque;
                    }
                    return ParamShape::Val(combined);
                }
                ParamShape::Opaque
            }
            TSType::TSTypeLiteral(l) => self.resolve_signatures(file, &l.members, depth + 1),
            TSType::TSTypeReference(r) => {
                let TSTypeName::IdentifierReference(id) = &r.type_name else {
                    return ParamShape::Opaque;
                };
                let unshadowed = self.symbol_of(file, id).is_none();
                if unshadowed
                    && id.name == "Readonly"
                    && let Some(args) = &r.type_arguments
                    && let [inner] = args.params.as_slice()
                {
                    return self.resolve_param_type(file, inner, allow_interface_struct, depth + 1);
                }
                if unshadowed
                    && id.name == "Partial"
                    && let Some(args) = &r.type_arguments
                    && let [inner] = args.params.as_slice()
                {
                    return match self.resolve_param_type(
                        file,
                        inner,
                        allow_interface_struct,
                        depth + 1,
                    ) {
                        ParamShape::Plain => ParamShape::Plain,
                        ParamShape::Obj(props) => ParamShape::Obj(
                            props
                                .into_iter()
                                .map(|(k, v)| (k, make_optional_shape(v)))
                                .collect(),
                        ),
                        _ => ParamShape::Opaque,
                    };
                }
                if unshadowed
                    && matches!(
                        id.name.as_str(),
                        "Date" | "Array" | "ReadonlyArray" | "Record"
                    )
                {
                    let plain = match &r.type_arguments {
                        None => id.name == "Date",
                        Some(args) => args.params.iter().all(|t| {
                            matches!(
                                self.resolve_param_type(file, t, false, depth + 1),
                                ParamShape::Plain
                            )
                        }),
                    };
                    return if plain {
                        ParamShape::Plain
                    } else {
                        ParamShape::Opaque
                    };
                }
                if self
                    .imported_name(file, id)
                    .is_some_and(|n| self.p.data.is_client_class(&n))
                {
                    return ParamShape::Val(Value::Db(Handle::Client));
                }
                if self
                    .p
                    .config
                    .transactions
                    .ambient
                    .iter()
                    .any(|a| a == id.name.as_str())
                {
                    return ParamShape::Val(Value::Db(Handle::Ambient));
                }
                let Some((f, symbol)) = self.declaration(file, id) else {
                    return ParamShape::Opaque;
                };
                match self.p.files[f].semantic.symbol_declaration(symbol).kind() {
                    oxc_ast::AstKind::TSEnumDeclaration(_) => ParamShape::Plain,
                    oxc_ast::AstKind::Class(_) => match self.lookup_in(file, id) {
                        Value::Class(class) => {
                            if self.extends_client(class) {
                                ParamShape::Val(Value::Db(Handle::Client))
                            } else if class.class.r#abstract {
                                let dep = value::Unresolved {
                                    name: id.name.as_str().to_owned(),
                                    file: f,
                                    symbol,
                                };
                                if !self.implementations(&dep).is_empty() {
                                    ParamShape::Val(Value::Unresolved(Rc::new(dep)))
                                } else {
                                    ParamShape::Opaque
                                }
                            } else {
                                let inst = Value::Instance(Rc::new(Instance {
                                    class,
                                    fields: None,
                                    container: false,
                                }));
                                if self.value_reaches_db(&inst) {
                                    ParamShape::Val(inst)
                                } else {
                                    // A data class is an input: its field
                                    // defaults say nothing of what a caller
                                    // passes (round-2 soundness rule).
                                    ParamShape::Plain
                                }
                            }
                        }
                        _ => ParamShape::Opaque,
                    },
                    oxc_ast::AstKind::TSTypeAliasDeclaration(alias) => {
                        let dep = value::Unresolved {
                            name: id.name.as_str().to_owned(),
                            file: f,
                            symbol,
                        };
                        if !self.implementations(&dep).is_empty() {
                            return ParamShape::Val(Value::Unresolved(Rc::new(dep)));
                        }
                        self.resolve_param_type(f, &alias.type_annotation, true, depth + 1)
                    }
                    oxc_ast::AstKind::TSInterfaceDeclaration(iface) => {
                        let dep = value::Unresolved {
                            name: id.name.as_str().to_owned(),
                            file: f,
                            symbol,
                        };
                        if !self.implementations(&dep).is_empty() {
                            return ParamShape::Val(Value::Unresolved(Rc::new(dep)));
                        }
                        if !allow_interface_struct {
                            // Preserve #136's rule for non-destructured
                            // unimplemented interfaces so existing generic
                            // corpus IRs stay unchanged.
                            return ParamShape::Plain;
                        }
                        self.resolve_interface(f, symbol, iface, depth + 1)
                    }
                    _ => ParamShape::Opaque,
                }
            }
            _ => ParamShape::Opaque,
        }
    }

    fn resolve_interface(
        &mut self,
        file: FileId,
        symbol: SymbolId,
        iface: &'a oxc_ast::ast::TSInterfaceDeclaration<'a>,
        depth: u32,
    ) -> ParamShape<'a> {
        match self.resolve_interface_props(file, symbol, iface, depth) {
            Some((props, all_plain)) => {
                if props.is_empty() {
                    ParamShape::Opaque
                } else if all_plain {
                    ParamShape::Plain
                } else {
                    ParamShape::Obj(props)
                }
            }
            None => ParamShape::Opaque,
        }
    }

    fn resolve_interface_props(
        &mut self,
        file: FileId,
        symbol: SymbolId,
        iface: &'a oxc_ast::ast::TSInterfaceDeclaration<'a>,
        depth: u32,
    ) -> Option<(Vec<(String, ParamShape<'a>)>, bool)> {
        if depth > 8 {
            return None;
        }
        // Declaration merging: another `interface` of the same name may add
        // members that reach the database.
        if !self.p.files[file]
            .semantic
            .scoping()
            .symbol_redeclarations(symbol)
            .is_empty()
        {
            return None;
        }
        let mut props = Vec::new();
        let mut all_plain = true;
        for heritage in &iface.extends {
            let TSTypeName::IdentifierReference(base_id) = &heritage.type_name else {
                return None;
            };
            let (bf, bsym) = self.declaration_through_barrels(file, base_id)?;
            let oxc_ast::AstKind::TSInterfaceDeclaration(base) =
                self.p.files[bf].semantic.symbol_declaration(bsym).kind()
            else {
                return None;
            };
            let (sub, base_plain) = self.resolve_interface_props(bf, bsym, base, depth + 1)?;
            if !base_plain {
                all_plain = false;
            }
            props.extend(sub);
        }
        let (own, own_plain) = self.collect_signature_props(file, &iface.body.body, depth + 1)?;
        if !own_plain {
            all_plain = false;
        }
        props.extend(own);
        Some((props, all_plain))
    }

    fn resolve_signatures(
        &mut self,
        file: FileId,
        members: &'a [TSSignature<'a>],
        depth: u32,
    ) -> ParamShape<'a> {
        if members.is_empty() {
            // `{}` accepts any non-nullish value in TypeScript, including a DB
            // handle or service instance.
            return ParamShape::Opaque;
        }
        match self.collect_signature_props(file, members, depth) {
            Some((props, all_plain)) => {
                if all_plain {
                    ParamShape::Plain
                } else {
                    ParamShape::Obj(props)
                }
            }
            None => ParamShape::Opaque,
        }
    }

    fn collect_signature_props(
        &mut self,
        file: FileId,
        members: &'a [TSSignature<'a>],
        depth: u32,
    ) -> Option<(Vec<(String, ParamShape<'a>)>, bool)> {
        let mut props = Vec::with_capacity(members.len());
        let mut all_plain = true;
        for m in members {
            let TSSignature::TSPropertySignature(p) = m else {
                return None;
            };
            let key = interp::key_name(&p.key)?;
            let ty = p.type_annotation.as_ref()?;
            let mut sub = self.resolve_param_type(file, &ty.type_annotation, true, depth + 1);
            if p.optional {
                sub = make_optional_shape(sub);
            }
            if !matches!(sub, ParamShape::Plain) {
                all_plain = false;
            }
            props.push((key, sub));
        }
        Some((props, all_plain))
    }

    /// Whether the code of an entry point of generic mode reaches the
    /// database, its parameters bound by their declared types.
    pub(crate) fn generic_reaches_db(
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
    /// object, wrapped by a safe call, or a function field of an exported
    /// class) as an entry point, when its code reaches the database.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn generic_entry(
        &mut self,
        file: FileId,
        home: Option<ClassRef<'a>>,
        this: Value<'a>,
        kind: FuncKind<'a>,
        id: String,
        at: Loc,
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
            env: None,
            this_bound: false,
        });
        let reaches = self.generic_reaches_db(&f, &typed);
        let entry = super::Entry {
            file,
            home,
            this,
            params,
            body,
            arrow,
            func: f.key(),
            span,
            at,
            typed,
        };
        let before = self.uncovered.len();
        let process = self.run_entry(&entry, id, trigger, &|_, _| None, &|_| None);
        keep_generic(reaches, process, before, self.uncovered.len())
    }
}

fn make_optional_shape<'a>(shape: ParamShape<'a>) -> ParamShape<'a> {
    match shape {
        ParamShape::Plain => ParamShape::Plain,
        ParamShape::Val(v) => ParamShape::Val(interp::one_of(vec![v, Value::Undefined])),
        ParamShape::Obj(_) | ParamShape::UnionObj(_) | ParamShape::Opaque => ParamShape::Opaque,
    }
}

fn combine_union_shapes<'a>(shapes: Vec<ParamShape<'a>>) -> ParamShape<'a> {
    let is_plain_or_nullish = |s: &ParamShape<'_>| {
        matches!(
            s,
            ParamShape::Plain | ParamShape::Val(Value::Undefined | Value::Null)
        )
    };
    if shapes.iter().all(is_plain_or_nullish) {
        return ParamShape::Plain;
    }
    if shapes.iter().any(|s| matches!(s, ParamShape::Opaque)) {
        return ParamShape::Opaque;
    }
    if shapes
        .iter()
        .all(|s| matches!(s, ParamShape::Obj(_) | ParamShape::UnionObj(_)))
    {
        let mut flat = Vec::new();
        for s in shapes {
            match s {
                ParamShape::UnionObj(arms) => flat.extend(arms),
                other => flat.push(other),
            }
        }
        return if flat.len() > MAX_UNION_ALTS {
            ParamShape::Opaque
        } else {
            ParamShape::UnionObj(flat)
        };
    }
    if shapes.iter().all(|s| matches!(s, ParamShape::Val(_))) {
        let mut vals = Vec::new();
        for s in shapes {
            if let ParamShape::Val(v) = s {
                match v {
                    Value::OneOf(inner) => vals.extend(inner.iter().cloned()),
                    other => vals.push(other),
                }
            }
        }
        let combined = interp::one_of(vals);
        if let Value::OneOf(ref items) = combined
            && items.len() > MAX_UNION_ALTS
        {
            return ParamShape::Opaque;
        }
        return ParamShape::Val(combined);
    }
    ParamShape::Opaque
}

fn has_call_or_new(e: &Expression<'_>) -> bool {
    #[derive(Default)]
    struct CallFinder(bool);
    impl<'a> Visit<'a> for CallFinder {
        fn visit_call_expression(&mut self, _: &oxc_ast::ast::CallExpression<'a>) {
            self.0 = true;
        }
        fn visit_new_expression(&mut self, _: &oxc_ast::ast::NewExpression<'a>) {
            self.0 = true;
        }
        fn visit_tagged_template_expression(
            &mut self,
            _: &oxc_ast::ast::TaggedTemplateExpression<'a>,
        ) {
            self.0 = true;
        }
    }
    let mut f = CallFinder::default();
    f.visit_expression(e);
    f.0
}
