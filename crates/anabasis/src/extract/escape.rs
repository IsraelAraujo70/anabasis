//! Can the object a binding holds change after the extractor read it?
//!
//! The interpreter keeps object and array literals as values (`data`,
//! `where`, a list of statuses). That is only safe while nothing writes into
//! them or hands them to code that might: `data.status = X`, `list.push(Y)`,
//! `delete where.status`, `helper(data)`, `const alias = data`. Every such
//! reference makes the binding opaque.

use std::collections::HashSet;

use oxc_ast::AstKind;
use oxc_ast::ast::{
    Argument, BindingPattern, CallExpression, Expression, FormalParameters, ObjectMethodKind,
    ObjectPropertyKind, PropertyKey, ThisExpression, UnaryOperator,
};
use oxc_ast_visit::{Visit, walk};
use oxc_semantic::{NodeId, Semantic, SymbolId};
use oxc_span::GetSpan;

use super::Extractor;
use crate::project::{Export, FileId, ImportName, Project};

/// Methods that hand the value they are called on to a callback.
const CALLBACK_METHODS: [&str; 15] = [
    "forEach",
    "map",
    "filter",
    "some",
    "every",
    "find",
    "findIndex",
    "findLast",
    "findLastIndex",
    "reduce",
    "reduceRight",
    "flatMap",
    "toSorted",
    "sort",
    "then",
];

/// Methods that change the array, map or set they are called on.
const MUTATING_METHODS: [&str; 14] = [
    "push",
    "pop",
    "shift",
    "unshift",
    "splice",
    "sort",
    "reverse",
    "fill",
    "copyWithin",
    "set",
    "delete",
    "clear",
    "add",
    "assign",
];

impl<'a> Extractor<'_, 'a> {
    /// The object or array bound to `symbol` may be changed or aliased.
    /// `nest` is how many levels of objects or arrays the value has (1 for
    /// an array of strings, 2 for an object of such arrays): each property
    /// read goes one level down, a primitive cannot be changed, and a value
    /// holding containers also escapes through any copy or element that
    /// exposes what it holds. Importers of an exported binding count as
    /// references.
    pub(crate) fn escapes(&self, file: FileId, symbol: SymbolId, nest: u32) -> bool {
        binding_escapes(
            self.p,
            file,
            symbol,
            nest,
            Some((nest, file, symbol)),
            &[],
            0,
        )
    }

    /// [`Self::escapes`] with property names known to hold `this`-free
    /// functions on the bound object at its top level (e.g. an options object
    /// `{ onRun: (tx, id) => ... }` passed to a worker helper): calling
    /// `opts.onRun(...)` does not pass `opts` as `this` to `onRun` (#66).
    pub(crate) fn escapes_with_safe_methods(
        &self,
        file: FileId,
        symbol: SymbolId,
        nest: u32,
        safe_methods: &[String],
    ) -> bool {
        binding_escapes(
            self.p,
            file,
            symbol,
            nest,
            Some((nest, file, symbol)),
            safe_methods,
            0,
        )
    }

    /// Whether `symbol` is a local or parameter binding with at most one
    /// resolved reference, in the same callable as its declaration, not
    /// written, and with no intervening loop between the reference and the
    /// declaration. Such a linear single-use binding cannot be read again
    /// after being forwarded to a call (e.g. `update(id, data)` forwarding
    /// `data` to `repo.update(id, data)`).
    pub(crate) fn is_single_use_linear(&self, file: FileId, symbol: SymbolId) -> bool {
        if calls_eval(self.p, file) {
            return false;
        }
        let sem = &self.p.files[file].semantic;
        let scoping = sem.scoping();
        if scoping.symbol_scope_id(symbol) == scoping.root_scope_id()
            || scoping.symbol_is_mutated(symbol)
            || scoping.symbol_redeclarations(symbol).len() > 1
        {
            return false;
        }
        let mut refs = scoping.get_resolved_references(symbol);
        let Some(first) = refs.next() else {
            return true;
        };
        if refs.next().is_some() || first.is_write() {
            return false;
        }
        let decl_node = scoping.symbol_declaration(symbol);
        let ref_node = first.node_id();
        same_callable_without_loop(sem, decl_node, ref_node)
    }

    /// Whether `symbol` is a local `let` variable whose every reassignment is a
    /// direct top-level `sym = rhs;` statement in the same block as its
    /// declaration, with no closure or hoisted function reading it before the
    /// last reassignment.
    pub(crate) fn is_straight_line_local(&self, file: FileId, symbol: SymbolId) -> bool {
        if calls_eval(self.p, file) {
            return false;
        }
        let sem = &self.p.files[file].semantic;
        let scoping = sem.scoping();
        if scoping.symbol_scope_id(symbol) == scoping.root_scope_id()
            || scoping.symbol_redeclarations(symbol).len() > 1
        {
            return false;
        }
        let nodes = sem.nodes();
        let decl_node = scoping.symbol_declaration(symbol);
        let mut cur = decl_node;
        let var_decl_id = loop {
            match nodes.kind(cur) {
                AstKind::VariableDeclaration(vd) => {
                    if vd.kind != oxc_ast::ast::VariableDeclarationKind::Let {
                        return false;
                    }
                    break cur;
                }
                AstKind::FormalParameter(_)
                | AstKind::Function(_)
                | AstKind::ArrowFunctionExpression(_)
                | AstKind::CatchParameter(_)
                | AstKind::Program(_) => return false,
                _ => {
                    let p = nodes.parent_id(cur);
                    if p == cur {
                        return false;
                    }
                    cur = p;
                }
            }
        };
        let decl_block = nodes.parent_id(var_decl_id);
        if !matches!(
            nodes.kind(decl_block),
            AstKind::BlockStatement(_) | AstKind::FunctionBody(_)
        ) {
            return false;
        }
        let is_callable = |id: NodeId| {
            matches!(
                nodes.kind(id),
                AstKind::Function(_)
                    | AstKind::ArrowFunctionExpression(_)
                    | AstKind::StaticBlock(_)
                    | AstKind::Program(_)
            )
        };
        let callable_of = |mut id: NodeId| -> NodeId {
            loop {
                let p = nodes.parent_id(id);
                if p == id || is_callable(p) {
                    return p;
                }
                id = p;
            }
        };
        let decl_callable = callable_of(decl_block);
        let mut max_write_end = nodes.kind(var_decl_id).span().end;
        let mut has_write = false;
        let mut reads = Vec::new();
        for r in scoping.get_resolved_references(symbol) {
            let ref_node = r.node_id();
            if r.is_write() {
                has_write = true;
                let AstKind::IdentifierReference(write_id) = nodes.kind(ref_node) else {
                    return false;
                };
                let assign_id = nodes.parent_id(ref_node);
                let AstKind::AssignmentExpression(a) = nodes.kind(assign_id) else {
                    return false;
                };
                if a.operator != oxc_ast::ast::AssignmentOperator::Assign
                    || !matches!(
                        &a.left,
                        oxc_ast::ast::AssignmentTarget::AssignmentTargetIdentifier(id)
                            if id.span == write_id.span
                    )
                {
                    return false;
                }
                let expr_stmt_id = nodes.parent_id(assign_id);
                if !matches!(nodes.kind(expr_stmt_id), AstKind::ExpressionStatement(_)) {
                    return false;
                }
                if nodes.parent_id(expr_stmt_id) != decl_block {
                    return false;
                }
                max_write_end = max_write_end.max(a.span.end);
            }
            if r.is_read() {
                reads.push(ref_node);
            }
        }
        if !has_write {
            return false;
        }
        for ref_node in reads {
            let ref_callable = callable_of(ref_node);
            if ref_callable != decl_callable {
                if nodes.kind(ref_node).span().start < max_write_end {
                    return false;
                }
                let mut c = ref_node;
                while c != decl_block {
                    if let AstKind::Function(f) = nodes.kind(c)
                        && f.is_declaration()
                    {
                        return false;
                    }
                    let p = nodes.parent_id(c);
                    if p == c {
                        return false;
                    }
                    c = p;
                }
            }
        }
        true
    }

    /// Whether `symbol` is a local array binding (`const arr = []`) that only
    /// receives direct non-loop `arr.push(...)` calls followed by read-only
    /// uses or a single final forwarding call, OR an array parameter whose uses
    /// are all provably read-only (`.length`, pure `.filter`/`.map`, `[...arr]`,
    /// read-only `for..of`, or read-only callee arguments).
    pub(crate) fn is_local_push_or_readonly_array(&self, file: FileId, symbol: SymbolId) -> bool {
        local_push_or_readonly_array_inner(self.p, file, symbol, 0)
    }

    /// Whether `symbol` is a non-exported top-level `const` lookup table whose
    /// every reference in its file is a provably read-only lookup or
    /// `Object.entries`/`keys`/`values` iteration (e.g. a status transition
    /// predecessor table).
    pub(crate) fn is_readonly_const_table(&self, file: FileId, symbol: SymbolId) -> bool {
        readonly_const_table_inner(self.p, file, symbol)
    }

    /// Something writes into the value bound to `symbol` through a property
    /// (`event.id = x`, `delete event.id`), which makes names rooted at it
    /// stop naming one value.
    pub(crate) fn written_through(&self, file: FileId, symbol: SymbolId) -> bool {
        let semantic = &self.p.files[file].semantic;
        semantic
            .scoping()
            .get_resolved_references(symbol)
            .any(|r| member_written(semantic, r.node_id(), 0))
    }
}

fn is_non_mutating_map_arrow(e: &Expression<'_>) -> bool {
    let Expression::ArrowFunctionExpression(a) = e.get_inner_expression() else {
        return false;
    };
    if a.r#async || a.params.rest.is_some() || a.params.items.len() > 2 {
        return false;
    }
    let Some(body_expr) = a.body.as_expression() else {
        return false;
    };
    let param_syms: Vec<SymbolId> = a
        .params
        .items
        .iter()
        .flat_map(|p| p.pattern.get_binding_identifiers())
        .filter_map(|id| id.symbol_id.get())
        .collect();
    struct Check {
        bad: bool,
        param_syms: Vec<SymbolId>,
    }
    impl<'a> Visit<'a> for Check {
        fn visit_assignment_expression(&mut self, _: &oxc_ast::ast::AssignmentExpression<'a>) {
            self.bad = true;
        }
        fn visit_update_expression(&mut self, _: &oxc_ast::ast::UpdateExpression<'a>) {
            self.bad = true;
        }
        fn visit_function(&mut self, _: &oxc_ast::ast::Function<'a>, _: oxc_semantic::ScopeFlags) {
            self.bad = true;
        }
        fn visit_arrow_function_expression(
            &mut self,
            _: &oxc_ast::ast::ArrowFunctionExpression<'a>,
        ) {
            self.bad = true;
        }
        fn visit_class(&mut self, _: &oxc_ast::ast::Class<'a>) {
            self.bad = true;
        }
        fn visit_call_expression(&mut self, c: &CallExpression<'a>) {
            if !c.arguments.is_empty() {
                self.bad = true;
                return;
            }
            match c.callee.get_inner_expression() {
                Expression::Identifier(id) => {
                    if id.reference_id.get().is_none() {
                        self.bad = true;
                    }
                    let _ = &self.param_syms;
                }
                _ => self.bad = true,
            }
        }
        fn visit_new_expression(&mut self, _: &oxc_ast::ast::NewExpression<'a>) {
            self.bad = true;
        }
        fn visit_unary_expression(&mut self, it: &oxc_ast::ast::UnaryExpression<'a>) {
            if it.operator == UnaryOperator::Delete {
                self.bad = true;
            } else {
                walk::walk_unary_expression(self, it);
            }
        }
    }
    // Reject any 0-arg call whose callee is one of the arrow's own parameters.
    let param_names: Vec<&str> = a
        .params
        .items
        .iter()
        .flat_map(|p| p.pattern.get_binding_identifiers())
        .map(|id| id.name.as_str())
        .collect();
    struct CalleeParamCheck<'n> {
        bad: bool,
        names: &'n [&'n str],
    }
    impl<'a> Visit<'a> for CalleeParamCheck<'_> {
        fn visit_call_expression(&mut self, c: &CallExpression<'a>) {
            if let Expression::Identifier(id) = c.callee.get_inner_expression()
                && self.names.contains(&id.name.as_str())
            {
                self.bad = true;
            }
            walk::walk_call_expression(self, c);
        }
    }
    let mut c = Check {
        bad: false,
        param_syms,
    };
    c.visit_expression(body_expr);
    if c.bad {
        return false;
    }
    let mut cp = CalleeParamCheck {
        bad: false,
        names: &param_names,
    };
    cp.visit_expression(body_expr);
    !cp.bad
}

fn is_pure_inline_arrow(e: &Expression<'_>) -> bool {
    let Expression::ArrowFunctionExpression(a) = e.get_inner_expression() else {
        return false;
    };
    if a.r#async || a.params.rest.is_some() || a.params.items.len() > 2 {
        return false;
    }
    let Some(body_expr) = a.body.as_expression() else {
        return false;
    };
    struct PureCheck {
        bad: bool,
    }
    impl<'a> Visit<'a> for PureCheck {
        fn visit_assignment_expression(&mut self, _: &oxc_ast::ast::AssignmentExpression<'a>) {
            self.bad = true;
        }
        fn visit_update_expression(&mut self, _: &oxc_ast::ast::UpdateExpression<'a>) {
            self.bad = true;
        }
        fn visit_call_expression(&mut self, _: &CallExpression<'a>) {
            self.bad = true;
        }
        fn visit_new_expression(&mut self, _: &oxc_ast::ast::NewExpression<'a>) {
            self.bad = true;
        }
        fn visit_unary_expression(&mut self, it: &oxc_ast::ast::UnaryExpression<'a>) {
            if it.operator == UnaryOperator::Delete {
                self.bad = true;
            } else {
                walk::walk_unary_expression(self, it);
            }
        }
    }
    let mut c = PureCheck { bad: false };
    c.visit_expression(body_expr);
    !c.bad
}

fn is_direct_push_stmt(sem: &Semantic<'_>, ref_node: NodeId) -> Option<oxc_span::Span> {
    let nodes = sem.nodes();
    let span = nodes.kind(ref_node).span();
    let parent = nodes.parent_id(ref_node);
    let AstKind::StaticMemberExpression(m) = nodes.kind(parent) else {
        return None;
    };
    if m.object.span() != span || m.property.name != "push" {
        return None;
    }
    let call_id = nodes.parent_id(parent);
    let AstKind::CallExpression(c) = nodes.kind(call_id) else {
        return None;
    };
    if c.callee.span() != m.span
        || c.optional
        || c.arguments
            .iter()
            .any(|a| matches!(a, Argument::SpreadElement(_)))
    {
        return None;
    }
    let stmt_id = nodes.parent_id(call_id);
    matches!(nodes.kind(stmt_id), AstKind::ExpressionStatement(_)).then_some(c.span)
}

fn resolve_this_field_method<'a>(
    p: &'a Project<'a>,
    file: FileId,
    call: &CallExpression<'a>,
) -> Option<(FileId, &'a oxc_ast::ast::Function<'a>)> {
    let Expression::StaticMemberExpression(outer) = call.callee.get_inner_expression() else {
        return None;
    };
    let method_name = outer.property.name.as_str();
    let sem = &p.files[file].semantic;
    let nodes = sem.nodes();
    // Find enclosing class
    let call_node = nodes
        .iter()
        .find(|n| matches!(n.kind(), AstKind::CallExpression(c) if c.span == call.span))?;
    let mut cur = call_node.id();
    let enclosing_class = loop {
        let par = nodes.parent_id(cur);
        if par == cur {
            return None;
        }
        if let AstKind::Class(c) = nodes.kind(par) {
            break c;
        }
        cur = par;
    };
    let (is_self_call, target_file, target_class, target_sym) =
        match outer.object.get_inner_expression() {
            Expression::ThisExpression(_) => {
                let sym = enclosing_class
                    .id
                    .as_ref()
                    .and_then(|id| id.symbol_id.get());
                (true, file, enclosing_class, sym)
            }
            Expression::StaticMemberExpression(inner)
                if matches!(
                    inner.object.get_inner_expression(),
                    Expression::ThisExpression(_)
                ) =>
            {
                let field_name = inner.property.name.as_str();
                let mut ty_ident: Option<&oxc_ast::ast::IdentifierReference<'a>> = None;
                for el in &enclosing_class.body.body {
                    match el {
                        oxc_ast::ast::ClassElement::MethodDefinition(m)
                            if m.kind == oxc_ast::ast::MethodDefinitionKind::Constructor =>
                        {
                            for param in &m.value.params.items {
                                if param
                                    .pattern
                                    .get_binding_identifier()
                                    .is_some_and(|id| id.name == field_name)
                                {
                                    // Only TypeScript parameter properties (`private`/`public`/
                                    // `protected`/`readonly`) become class fields directly from DI;
                                    // plain constructor params (e.g. `constructor(x: Foo)`) can
                                    // shadow a separately declared field and must fail closed.
                                    if param.accessibility.is_none() && !param.readonly {
                                        return None;
                                    }
                                    if !param.decorators.is_empty() {
                                        return None;
                                    }
                                    if let Some(ta) = &param.type_annotation
                                        && let oxc_ast::ast::TSType::TSTypeReference(tr) =
                                            &ta.type_annotation
                                        && let oxc_ast::ast::TSTypeName::IdentifierReference(id) =
                                            &tr.type_name
                                    {
                                        ty_ident = Some(id);
                                    }
                                }
                            }
                        }
                        // A PropertyDefinition (with or without initializer) may be assigned in
                        // the constructor or methods to any compatible subtype/implementation:
                        // fail closed instead of trusting its declared type.
                        oxc_ast::ast::ClassElement::PropertyDefinition(prop)
                            if prop.key.is_specific_static_name(field_name) =>
                        {
                            return None;
                        }
                        _ => {}
                    }
                }
                let id = ty_ident?;
                let sym = sem
                    .scoping()
                    .get_reference(id.reference_id.get()?)
                    .symbol_id()?;
                let (tf, tsym) = resolve_local_or_imported_decl(p, file, sym, 0)?;
                let AstKind::Class(tc) = p.files[tf].semantic.symbol_declaration(tsym).kind()
                else {
                    return None;
                };
                if tc.r#abstract
                    || class_has_subclass_or_impl(p, tf, tsym, tc)
                    || class_has_di_override(p, tf, tsym)
                {
                    return None;
                }
                (false, tf, tc, Some(tsym))
            }
            _ => return None,
        };
    for el in &target_class.body.body {
        if let oxc_ast::ast::ClassElement::MethodDefinition(m) = el
            && !m.r#static
            && m.kind == oxc_ast::ast::MethodDefinitionKind::Method
            && m.key.is_specific_static_name(method_name)
            && m.value.body.is_some()
        {
            if is_self_call {
                let is_private = matches!(
                    m.accessibility,
                    Some(oxc_ast::ast::TSAccessibility::Private)
                );
                if !is_private
                    && (target_class.r#abstract
                        || target_sym.is_none_or(|tsym| {
                            class_has_subclass_or_impl(p, target_file, tsym, target_class)
                                || class_has_di_override(p, target_file, tsym)
                        }))
                {
                    return None;
                }
            }
            return Some((target_file, &m.value));
        }
    }
    None
}

fn resolve_local_or_imported_decl(
    p: &Project<'_>,
    file: FileId,
    symbol: SymbolId,
    depth: u32,
) -> Option<(FileId, SymbolId)> {
    if depth > 12 {
        return None;
    }
    if let Some(imp) = p.files[file].imports.get(&symbol) {
        let target = p.resolve(file, &imp.specifier)?;
        let key = match &imp.name {
            ImportName::Named(n) => n.as_str(),
            ImportName::Default => "default",
            ImportName::Namespace => return None,
        };
        return resolve_export_decl(p, target, key, depth + 1);
    }
    Some((file, symbol))
}

fn resolve_export_decl(
    p: &Project<'_>,
    file: FileId,
    key: &str,
    depth: u32,
) -> Option<(FileId, SymbolId)> {
    if depth > 12 {
        return None;
    }
    if let Some(exp) = p.files[file].exports.get(key) {
        return match exp {
            Export::Local(s) => resolve_local_or_imported_decl(p, file, *s, depth + 1),
            Export::From { specifier, name } => {
                let next = p.resolve(file, specifier)?;
                let nkey = match name {
                    ImportName::Named(n) => n.as_str(),
                    ImportName::Default => "default",
                    ImportName::Namespace => return None,
                };
                resolve_export_decl(p, next, nkey, depth + 1)
            }
        };
    }
    for star in &p.files[file].star_exports {
        if let Some(next) = p.resolve(file, star)
            && let Some(found) = resolve_export_decl(p, next, key, depth + 1)
        {
            return Some(found);
        }
    }
    None
}

fn is_readonly_array_ref(p: &Project<'_>, file: FileId, ref_node: NodeId, depth: u32) -> bool {
    let sem = &p.files[file].semantic;
    let nodes = sem.nodes();
    let span = nodes.kind(ref_node).span();
    let parent = nodes.parent_id(ref_node);
    match nodes.kind(parent) {
        AstKind::StaticMemberExpression(m) if m.object.span() == span => {
            let prop = m.property.name.as_str();
            if prop == "length" {
                return !member_written(sem, parent, 0);
            }
            let call_id = nodes.parent_id(parent);
            if let AstKind::CallExpression(c) = nodes.kind(call_id)
                && c.callee.span() == m.span
            {
                if matches!(prop, "includes" | "indexOf") {
                    return true;
                }
                if matches!(prop, "filter" | "map" | "some" | "every" | "find")
                    && c.arguments.len() == 1
                    && c.arguments[0].as_expression().is_some_and(|e| {
                        is_pure_inline_arrow(e)
                            || (matches!(prop, "some" | "every")
                                && matches!(
                                    e.get_inner_expression(),
                                    Expression::ArrowFunctionExpression(a)
                                        if a.params.rest.is_none() && a.params.items.len() <= 2
                                ))
                    })
                {
                    return true;
                }
            }
            false
        }
        AstKind::SpreadElement(_) => {
            // `[...arr].sort(pureArrow)` or `[...arr]` used read-only.
            let arr_id = nodes.parent_id(parent);
            if !matches!(nodes.kind(arr_id), AstKind::ArrayExpression(_)) {
                return false;
            }
            let arr_parent = nodes.parent_id(arr_id);
            if let AstKind::StaticMemberExpression(m) = nodes.kind(arr_parent)
                && m.property.name == "sort"
            {
                let call_id = nodes.parent_id(arr_parent);
                if let AstKind::CallExpression(c) = nodes.kind(call_id)
                    && c.callee.span() == m.span
                    && c.arguments.len() == 1
                    && c.arguments[0]
                        .as_expression()
                        .is_some_and(is_pure_inline_arrow)
                {
                    return true;
                }
            }
            false
        }
        AstKind::ForOfStatement(fo) if fo.right.span() == span => {
            if let oxc_ast::ast::ForStatementLeft::VariableDeclaration(vd) = &fo.left
                && let Some(d) = vd.declarations.first()
                && let Some(id) = d.id.get_binding_identifier()
                && let Some(esym) = id.symbol_id.get()
            {
                return !sem
                    .scoping()
                    .get_resolved_references(esym)
                    .any(|r| r.is_write() || member_written(sem, r.node_id(), 0));
            }
            false
        }
        AstKind::ObjectProperty(_) => {
            let obj = nodes.parent_id(parent);
            let call_id = nodes.parent_id(obj);
            matches!(nodes.kind(call_id), AstKind::CallExpression(pc) if safe_call(p, pc))
        }
        AstKind::CallExpression(c) if c.callee.span() != span => {
            if safe_call(p, c) {
                return true;
            }
            if depth >= 4 {
                return false;
            }
            let Some(idx) = c.arguments.iter().position(|a| a.span() == span) else {
                return false;
            };
            if c.arguments[..=idx]
                .iter()
                .any(|a| matches!(a, Argument::SpreadElement(_)))
            {
                return false;
            }
            let Some((tf, f)) = resolve_this_field_method(p, file, c) else {
                return false;
            };
            let Some(param_sym) = f
                .params
                .items
                .get(idx)
                .and_then(|param| param.pattern.get_binding_identifier())
                .and_then(|id| id.symbol_id.get())
            else {
                return false;
            };
            // Check callee's parameter is either read-only array or forwarded directly
            // into a safe ORM call (e.g. `client.entry.createMany({ data })`).
            let tsem = &p.files[tf].semantic;
            if tsem.scoping().symbol_is_mutated(param_sym) {
                return false;
            }
            let trefs: Vec<_> = tsem.scoping().get_resolved_references(param_sym).collect();
            if trefs.len() == 1 && !trefs[0].is_write() {
                let rnode = trefs[0].node_id();
                let tnodes = tsem.nodes();
                let rpar = tnodes.parent_id(rnode);
                if matches!(tnodes.kind(rpar), AstKind::ObjectProperty(_)) {
                    let obj = tnodes.parent_id(rpar);
                    let call_id = tnodes.parent_id(obj);
                    if let AstKind::CallExpression(pc) = tnodes.kind(call_id)
                        && safe_call(p, pc)
                    {
                        return true;
                    }
                }
            }
            local_push_or_readonly_array_inner(p, tf, param_sym, depth + 1)
        }
        _ => false,
    }
}

fn local_push_or_readonly_array_inner(
    p: &Project<'_>,
    file: FileId,
    symbol: SymbolId,
    depth: u32,
) -> bool {
    if depth > 4 || calls_eval(p, file) {
        return false;
    }
    let sem = &p.files[file].semantic;
    let scoping = sem.scoping();
    if scoping.symbol_scope_id(symbol) == scoping.root_scope_id()
        || scoping.symbol_is_mutated(symbol)
        || scoping.symbol_redeclarations(symbol).len() > 1
    {
        return false;
    }
    let decl_node = scoping.symbol_declaration(symbol);
    let allow_push = depth == 0
        && matches!(
            sem.nodes().kind(decl_node),
            AstKind::VariableDeclarator(v)
                if v.init.as_ref().is_some_and(|e| matches!(
                    e.get_inner_expression(),
                    Expression::ArrayExpression(arr) if arr.elements.is_empty()
                ))
        );
    let mut max_push_end: u32 = 0;
    let mut non_push_refs: Vec<(NodeId, oxc_span::Span)> = Vec::new();
    for r in scoping.get_resolved_references(symbol) {
        if r.is_write() {
            return false;
        }
        let rnode = r.node_id();
        if !same_callable_without_loop(sem, decl_node, rnode) {
            return false;
        }
        if allow_push && let Some(pspan) = is_direct_push_stmt(sem, rnode) {
            max_push_end = max_push_end.max(pspan.end);
            continue;
        }
        let rspan = sem.nodes().kind(rnode).span();
        non_push_refs.push((rnode, rspan));
    }
    for (rnode, rspan) in &non_push_refs {
        if max_push_end > 0 && rspan.start < max_push_end {
            return false;
        }
        if !is_readonly_array_ref(p, file, *rnode, depth) {
            return false;
        }
    }
    true
}

fn same_callable_without_loop(sem: &Semantic<'_>, decl_node: NodeId, ref_node: NodeId) -> bool {
    let nodes = sem.nodes();
    let is_callable = |id: NodeId| {
        matches!(
            nodes.kind(id),
            AstKind::Function(_)
                | AstKind::ArrowFunctionExpression(_)
                | AstKind::StaticBlock(_)
                | AstKind::Program(_)
        )
    };
    let callable_of = |mut id: NodeId| -> NodeId {
        loop {
            let p = nodes.parent_id(id);
            if p == id || is_callable(p) {
                return p;
            }
            id = p;
        }
    };
    let decl_callable = callable_of(decl_node);
    // Walk up from `ref_node` to `decl_callable`: reject if we hit another
    // callable (closure capture) or any loop not also enclosing `decl_node`.
    let mut decl_loops = std::collections::HashSet::new();
    let mut cur = decl_node;
    while cur != decl_callable {
        let p = nodes.parent_id(cur);
        if p == cur {
            break;
        }
        if matches!(
            nodes.kind(p),
            AstKind::ForStatement(_)
                | AstKind::ForInStatement(_)
                | AstKind::ForOfStatement(_)
                | AstKind::WhileStatement(_)
                | AstKind::DoWhileStatement(_)
        ) {
            decl_loops.insert(p);
        }
        cur = p;
    }
    let mut cur = ref_node;
    loop {
        let p = nodes.parent_id(cur);
        if p == decl_callable {
            return true;
        }
        if p == cur || is_callable(p) {
            return false;
        }
        let cur_span = nodes.kind(cur).span();
        let enters_loop = match nodes.kind(p) {
            AstKind::ForOfStatement(fo) => fo.right.span() != cur_span,
            AstKind::ForInStatement(fi) => fi.right.span() != cur_span,
            AstKind::ForStatement(fs) => !fs.init.as_ref().is_some_and(|i| i.span() == cur_span),
            AstKind::WhileStatement(_) | AstKind::DoWhileStatement(_) => true,
            _ => false,
        };
        if enters_loop && !decl_loops.contains(&p) {
            return false;
        }
        cur = p;
    }
}

/// [`Extractor::escapes`]: the object or array bound to `symbol` in `file`
/// may be changed or aliased, importers included.
fn binding_escapes(
    p: &Project<'_>,
    file: FileId,
    symbol: SymbolId,
    nest: u32,
    own: Own,
    safe_methods: &[String],
    depth: u32,
) -> bool {
    // A direct `eval` reaches every binding in scope without naming it.
    if calls_eval(p, file) {
        return true;
    }
    let semantic = &p.files[file].semantic;
    let scoping = semantic.scoping();
    let is_local = scoping.symbol_scope_id(symbol) != scoping.root_scope_id();
    let decl_node = scoping.symbol_declaration(symbol);
    let refs: Vec<_> = scoping.get_resolved_references(symbol).collect();
    // A trailing `return sym` on a non-mutated local strictly after every other
    // reference in the same callable (outside loops) cannot mutate `sym` before
    // the earlier reads run; the caller's binding independently checks escape.
    let trailing_return_node = if depth == 0 && is_local && !scoping.symbol_is_mutated(symbol) {
        let mut ret_node = None;
        let mut max_other_end: u32 = 0;
        let mut ret_count = 0usize;
        let nodes = semantic.nodes();
        for r in &refs {
            let rn = r.node_id();
            let rspan = nodes.kind(rn).span();
            let par = nodes.parent_id(rn);
            if !r.is_write()
                && matches!(nodes.kind(par), AstKind::ReturnStatement(rs) if rs.argument.as_ref().is_some_and(|a| a.span() == rspan))
                && same_callable_without_loop(semantic, decl_node, rn)
            {
                ret_node = Some((rn, rspan));
                ret_count += 1;
            } else {
                max_other_end = max_other_end.max(rspan.end);
            }
        }
        match ret_node {
            Some((rn, rspan)) if ret_count == 1 && rspan.start >= max_other_end => Some(rn),
            _ => None,
        }
    } else {
        None
    };
    let here = refs.iter().any(|r| {
        if Some(r.node_id()) == trailing_return_node {
            return false;
        }
        r.is_write() || value_escapes(p, semantic, r.node_id(), nest, own, safe_methods, depth)
    });
    if here {
        return true;
    }
    let scoping = semantic.scoping();
    if scoping.symbol_scope_id(symbol) != scoping.root_scope_id() {
        return false;
    }
    let names: Vec<&String> = p.files[file]
        .exports
        .iter()
        .filter(|(_, e)| matches!(e, Export::Local(s) if *s == symbol))
        .map(|(n, _)| n)
        .collect();
    if names.is_empty() {
        return false;
    }
    for (other, source) in p.files.iter().enumerate() {
        for (local, import) in &source.imports {
            if p.resolve(other, &import.specifier) != Some(file) {
                continue;
            }
            let imported = match &import.name {
                ImportName::Named(n) => n.as_str(),
                ImportName::Default => "default",
                // `import * as m` exposes everything.
                ImportName::Namespace => return true,
            };
            if !names.iter().any(|n| n.as_str() == imported) {
                continue;
            }
            // A direct `eval` in the importer reaches the import too.
            if calls_eval(p, other) {
                return true;
            }
            let sem = &source.semantic;
            if sem.scoping().get_resolved_references(*local).any(|r| {
                r.is_write() || value_escapes(p, sem, r.node_id(), nest, own, safe_methods, depth)
            }) {
                return true;
            }
        }
        // Re-exports hand it to modules this check does not follow.
        let reexported = source.exports.values().any(|e| {
            matches!(e, Export::From { specifier, .. } if p.resolve(other, specifier) == Some(file))
        }) || source
            .star_exports
            .iter()
            .any(|s| p.resolve(other, s) == Some(file));
        if reexported {
            return true;
        }
    }
    false
}

/// Whether the value produced at `node` can be changed or aliased by what
/// uses it.
fn value_escapes(
    p: &Project<'_>,
    sem: &Semantic<'_>,
    node: NodeId,
    nest: u32,
    own: Own,
    safe_methods: &[String],
    depth: u32,
) -> bool {
    if depth > 32 {
        return true;
    }
    // A primitive handed on cannot be changed through the copy.
    if nest == 0 {
        return false;
    }
    let deep = nest >= 2;
    let nodes = sem.nodes();
    let span = nodes.kind(node).span();
    let parent = nodes.parent_id(node);
    if parent == node {
        return false;
    }
    match nodes.kind(parent) {
        AstKind::ParenthesizedExpression(_)
        | AstKind::TSAsExpression(_)
        | AstKind::TSSatisfiesExpression(_)
        | AstKind::TSNonNullExpression(_)
        | AstKind::TSTypeAssertion(_)
        | AstKind::AwaitExpression(_)
        | AstKind::ChainExpression(_)
        | AstKind::LogicalExpression(_) => {
            value_escapes(p, sem, parent, nest, own, safe_methods, depth + 1)
        }
        AstKind::ConditionalExpression(c) => {
            c.test.span() != span
                && value_escapes(p, sem, parent, nest, own, safe_methods, depth + 1)
        }
        AstKind::SequenceExpression(s) => {
            s.expressions.last().is_some_and(|e| e.span() == span)
                && value_escapes(p, sem, parent, nest, own, safe_methods, depth + 1)
        }
        AstKind::StaticMemberExpression(m) => {
            m.object.span() == span
                && member_escapes(p, sem, parent, nest, own, safe_methods, depth + 1)
        }
        AstKind::ComputedMemberExpression(m) => {
            m.object.span() == span
                && member_escapes(p, sem, parent, nest, own, safe_methods, depth + 1)
        }
        AstKind::PrivateFieldExpression(_) => {
            member_escapes(p, sem, parent, nest, own, safe_methods, depth + 1)
        }
        AstKind::CallExpression(c) => {
            c.callee.span() != span
                && !safe_call(p, c)
                && !kept_by_callee(p, sem, c, span, nest, own, safe_methods, depth)
        }
        AstKind::ObjectProperty(prop) => {
            prop.value.span() == span
                && container_escapes(p, sem, nodes.parent_id(parent), nest + 1, own, depth + 1)
        }
        AstKind::ArrayExpression(_) => container_escapes(p, sem, parent, nest + 1, own, depth + 1),
        AstKind::SpreadElement(_) => {
            // A spread copies the top level only: a flat array/object (`!deep`)
            // cannot be mutated through its copied elements; nested containers
            // (`deep`) may be.
            deep
        }
        // Iterating hands out the elements.
        AstKind::ForOfStatement(_) | AstKind::ForInStatement(_) => deep,
        // `const next = TABLE[key]`: an alias, as safe as what its own
        // references do with it.
        AstKind::VariableDeclarator(d) if d.init.as_ref().is_some_and(|i| i.span() == span) => {
            // `const next = T[k]` is an alias of the value; `const { a } =
            // T[k]` and `const [a] = T[k]` copy its properties, one level
            // down. Each is as safe as what its own references do with it.
            // `const { a, ...rest } = T[k]` also copies the other
            // properties into a new object: `rest` holds what `T[k]` holds,
            // so it is checked at the same level (#122).
            let below = nest.saturating_sub(1);
            let symbols: Vec<(Option<SymbolId>, u32)> = match &d.id {
                BindingPattern::BindingIdentifier(id) => vec![(id.symbol_id.get(), nest)],
                BindingPattern::ObjectPattern(o) => o
                    .properties
                    .iter()
                    .map(|prop| (pattern_symbol(&prop.value), below))
                    .chain(o.rest.iter().map(|r| (pattern_symbol(&r.argument), nest)))
                    .collect(),
                BindingPattern::ArrayPattern(a) if a.rest.is_none() => {
                    // A hole binds nothing.
                    a.elements
                        .iter()
                        .flatten()
                        .map(|e| (pattern_symbol(e), below))
                        .collect()
                }
                _ => return true,
            };
            let scoping = sem.scoping();
            symbols.into_iter().any(|(symbol, sub_nest)| match symbol {
                // A nested pattern, or a module-level alias, which may be
                // exported: importers are not followed from here.
                None => true,
                Some(alias) if scoping.symbol_scope_id(alias) == scoping.root_scope_id() => true,
                Some(alias) => {
                    let sub_safe = if sub_nest == nest { safe_methods } else { &[] };
                    scoping.get_resolved_references(alias).any(|r| {
                        r.is_write()
                            || value_escapes(
                                p,
                                sem,
                                r.node_id(),
                                sub_nest,
                                own,
                                sub_safe,
                                depth + 1,
                            )
                    })
                }
            })
        }
        AstKind::TemplateLiteral(_) => matches!(
            nodes.kind(nodes.parent_id(parent)),
            AstKind::TaggedTemplateExpression(_)
        ),
        AstKind::BinaryExpression(_)
        | AstKind::UnaryExpression(_)
        | AstKind::IfStatement(_)
        | AstKind::SwitchStatement(_)
        | AstKind::SwitchCase(_)
        | AstKind::ExpressionStatement(_)
        | AstKind::ThrowStatement(_)
        | AstKind::WhileStatement(_)
        | AstKind::DoWhileStatement(_)
        | AstKind::ForStatement(_) => false,
        // An alias, a return value, an argument of `new`, an export: it
        // leaves the extractor's sight.
        _ => true,
    }
}

/// `node` is a member expression reading a property of the tracked value.
fn member_escapes(
    p: &Project<'_>,
    sem: &Semantic<'_>,
    node: NodeId,
    nest: u32,
    own: Own,
    safe_methods: &[String],
    depth: u32,
) -> bool {
    if nest == 0 {
        return false;
    }
    if member_written(sem, node, depth) {
        return true;
    }
    let deep = nest >= 2;
    let nodes = sem.nodes();
    let span = nodes.kind(node).span();
    let parent = nodes.parent_id(node);
    match nodes.kind(parent) {
        // A method that calls back with the value (`forEach((x, i, all) =>
        // ...)`) hands it to the callback, and a method picked at run time
        // may be any of them. Any other method may change the value or hand
        // it out (`valueOf()` returns it, `__defineGetter__` changes a
        // property) unless it is one that only reads it (on a deep value,
        // and hands out no copy of what it holds), or a project function
        // that never reads `this`.
        AstKind::CallExpression(c) if c.callee.span() == span => {
            let (hands_to_callback, reads_only, known_this_free, pure_map_or_filter) =
                match nodes.kind(node) {
                    AstKind::StaticMemberExpression(m) => {
                        let name = m.property.name.as_str();
                        let pure_cb = matches!(name, "map" | "filter" | "some" | "every" | "find")
                            && c.arguments.len() == 1
                            && c.arguments[0]
                                .as_expression()
                                .is_some_and(is_non_mutating_map_arrow);
                        (
                            CALLBACK_METHODS.contains(&name),
                            matches!(
                                name,
                                "includes" | "indexOf" | "lastIndexOf" | "has" | "join"
                            ) || (!deep && matches!(name, "at" | "slice" | "toString")),
                            own.is_some_and(|(level, _, _)| level == nest)
                                && safe_methods.iter().any(|s| s == name),
                            pure_cb,
                        )
                    }
                    _ => (true, false, false, false),
                };
            if pure_map_or_filter
                && !value_escapes(p, sem, parent, nest.saturating_sub(1), own, &[], depth + 1)
            {
                return false;
            }
            hands_to_callback
                || !reads_only
                    && !known_this_free
                    && !callee_ignores_this(p, sem, c)
                    && !own_method_ignores_this(p, sem, node, nest, own)
        }
        AstKind::StaticMemberExpression(m) if m.object.span() == span => {
            member_escapes(p, sem, parent, nest.saturating_sub(1), own, &[], depth + 1)
        }
        AstKind::ComputedMemberExpression(m) if m.object.span() == span => {
            member_escapes(p, sem, parent, nest.saturating_sub(1), own, &[], depth + 1)
        }
        // A nested object handed on can be changed through the alias; the
        // property read is one level down.
        _ => value_escapes(p, sem, node, nest.saturating_sub(1), own, &[], depth + 1),
    }
}

/// Whether the member expression at `node` (or one starting with it) is
/// written: assigned, updated, deleted, or the callee of a mutating method.
fn member_written(sem: &Semantic<'_>, node: NodeId, depth: u32) -> bool {
    member_written_inner(sem, node, depth, false)
}

fn member_written_inner(
    sem: &Semantic<'_>,
    node: NodeId,
    depth: u32,
    is_member_below: bool,
) -> bool {
    if depth > 32 {
        return true;
    }
    let nodes = sem.nodes();
    let span = nodes.kind(node).span();
    let parent = nodes.parent_id(node);
    if parent == node {
        return false;
    }
    let is_member = is_member_below
        || matches!(
            nodes.kind(node),
            AstKind::StaticMemberExpression(_)
                | AstKind::ComputedMemberExpression(_)
                | AstKind::PrivateFieldExpression(_)
        );
    match nodes.kind(parent) {
        AstKind::StaticMemberExpression(m) if m.object.span() == span => {
            member_written_inner(sem, parent, depth + 1, false)
        }
        AstKind::ComputedMemberExpression(m) if m.object.span() == span => {
            member_written_inner(sem, parent, depth + 1, false)
        }
        AstKind::ParenthesizedExpression(_)
        | AstKind::TSAsExpression(_)
        | AstKind::TSNonNullExpression(_)
        | AstKind::TSSatisfiesExpression(_)
        | AstKind::TSTypeAssertion(_)
        | AstKind::ChainExpression(_) => member_written_inner(sem, parent, depth + 1, is_member),
        AstKind::AssignmentExpression(a) => is_member && a.left.span() == span,
        AstKind::UpdateExpression(_) => is_member,
        AstKind::UnaryExpression(u) => is_member && u.operator == UnaryOperator::Delete,
        AstKind::CallExpression(c) if c.callee.span() == span => match nodes.kind(node) {
            AstKind::StaticMemberExpression(m) => {
                MUTATING_METHODS.contains(&m.property.name.as_str())
            }
            AstKind::ComputedMemberExpression(_) => true,
            _ => false,
        },
        AstKind::ArrayAssignmentTarget(_)
        | AstKind::ObjectAssignmentTarget(_)
        | AstKind::AssignmentTargetWithDefault(_)
        | AstKind::AssignmentTargetPropertyProperty(_)
        | AstKind::AssignmentTargetRest(_) => is_member,
        AstKind::ForOfStatement(f) => is_member && f.left.span() == span,
        AstKind::ForInStatement(f) => is_member && f.left.span() == span,
        _ => false,
    }
}

/// An object or array literal holding the value (`nest` levels deep, the
/// value's levels included): it escapes unless the literal goes straight
/// into a call of the data-access library, or is the value of a binding
/// whose own references keep it (`const STRATEGIES = { CARD: card }`, #66).
fn container_escapes(
    p: &Project<'_>,
    sem: &Semantic<'_>,
    node: NodeId,
    nest: u32,
    own: Own,
    depth: u32,
) -> bool {
    if depth > 32 {
        return true;
    }
    let nodes = sem.nodes();
    let span = nodes.kind(node).span();
    let parent = nodes.parent_id(node);
    if parent == node {
        return true;
    }
    match nodes.kind(parent) {
        AstKind::ObjectProperty(prop) if prop.value.span() == span => {
            container_escapes(p, sem, nodes.parent_id(parent), nest + 1, own, depth + 1)
        }
        AstKind::ArrayExpression(_) => container_escapes(p, sem, parent, nest + 1, own, depth + 1),
        AstKind::ParenthesizedExpression(_)
        | AstKind::TSAsExpression(_)
        | AstKind::TSSatisfiesExpression(_)
        | AstKind::TSNonNullExpression(_)
        | AstKind::TSTypeAssertion(_)
        | AstKind::LogicalExpression(_) => container_escapes(p, sem, parent, nest, own, depth + 1),
        AstKind::ConditionalExpression(c) if c.test.span() != span => {
            container_escapes(p, sem, parent, nest, own, depth + 1)
        }
        AstKind::SpreadElement(_) => {
            let outer = nodes.parent_id(parent);
            if outer == parent {
                true
            } else {
                match nodes.kind(outer) {
                    AstKind::ObjectExpression(_) | AstKind::ArrayExpression(_) => {
                        container_escapes(p, sem, outer, nest, own, depth + 1)
                    }
                    _ => true,
                }
            }
        }
        AstKind::CallExpression(c) => c.callee.span() == span || !safe_call(p, c),
        AstKind::VariableDeclarator(d) if d.init.as_ref().is_some_and(|i| i.span() == span) => {
            let alias = match &d.id {
                BindingPattern::BindingIdentifier(id) => id.symbol_id.get(),
                _ => None,
            };
            let file = p.files.iter().position(|f| std::ptr::eq(&f.semantic, sem));
            match (alias, file) {
                (Some(alias), Some(file)) => {
                    binding_escapes(p, file, alias, nest, own, &[], depth + 1)
                }
                _ => true,
            }
        }
        _ => true,
    }
}

/// Calls that read their arguments without keeping or changing them.
fn safe_call(p: &Project<'_>, call: &CallExpression<'_>) -> bool {
    if super::taint::is_db_call(p, call) {
        return true;
    }
    match super::interp::strip_parens(&call.callee) {
        Expression::StaticMemberExpression(m) => {
            let name = m.property.name.as_str();
            matches!(name, "includes" | "indexOf" | "has")
                || (m.object.is_specific_id("Object") && name == "freeze")
                || (m.object.is_specific_id("JSON") && name == "stringify")
        }
        _ => false,
    }
}

/// The symbol a pattern binds, when it is a plain name (with or without a
/// default); `None` for a nested pattern.
fn pattern_symbol(pattern: &BindingPattern<'_>) -> Option<SymbolId> {
    match pattern {
        BindingPattern::BindingIdentifier(id) => id.symbol_id.get(),
        BindingPattern::AssignmentPattern(a) => pattern_symbol(&a.left),
        _ => None,
    }
}

/// A function of the project, found from a call without running anything:
/// its parameters and body.
struct Callee<'a> {
    file: FileId,
    params: &'a FormalParameters<'a>,
    /// Whether its body reads `this` (an arrow's is the outer one).
    uses_this: bool,
    /// Whether its body reads `arguments`, which reaches every parameter
    /// without naming it.
    uses_arguments: bool,
}

fn file_of(p: &Project<'_>, sem: &Semantic<'_>) -> Option<FileId> {
    p.files.iter().position(|f| std::ptr::eq(&f.semantic, sem))
}

/// The project function `callee` names: a function or a `const` bound to
/// one, a method of an object literal bound to a `const`, or a static method
/// of a class, through imports. `None` for anything else.
fn callee_of<'a>(p: &Project<'a>, file: FileId, callee: &Expression<'_>) -> Option<Callee<'a>> {
    match super::interp::strip_parens(callee) {
        Expression::Identifier(id) => {
            let symbol = symbol_of(p, file, id.reference_id.get()?)?;
            let (file, symbol) = declared(p, file, symbol, 0)?;
            function_at(p, file, symbol)
        }
        Expression::StaticMemberExpression(m) => {
            let Expression::Identifier(id) = super::interp::strip_parens(&m.object) else {
                return None;
            };
            let symbol = symbol_of(p, file, id.reference_id.get()?)?;
            let (file, symbol) = declared(p, file, symbol, 0)?;
            // `Lists.widen = ...` anywhere replaces what the declaration says.
            if !only_member_reads(p, file, symbol) {
                return None;
            }
            member_function(p, file, symbol, m.property.name.as_str())
        }
        _ => None,
    }
}

fn symbol_of(
    p: &Project<'_>,
    file: FileId,
    reference: oxc_semantic::ReferenceId,
) -> Option<SymbolId> {
    p.files[file]
        .semantic
        .scoping()
        .get_reference(reference)
        .symbol_id()
}

/// Follows imports to the file and symbol that declare a binding.
fn declared(
    p: &Project<'_>,
    file: FileId,
    symbol: SymbolId,
    depth: u32,
) -> Option<(FileId, SymbolId)> {
    if depth > 16 {
        return None;
    }
    let Some(import) = p.files[file].imports.get(&symbol) else {
        return Some((file, symbol));
    };
    let target = p.resolve(file, &import.specifier)?;
    let name = match &import.name {
        ImportName::Named(n) => n.as_str(),
        ImportName::Default => "default",
        ImportName::Namespace => return None,
    };
    match p.files[target].exports.get(name)? {
        Export::Local(s) => declared(p, target, *s, depth + 1),
        Export::From { .. } => None,
    }
}

fn function_at<'a>(p: &Project<'a>, file: FileId, symbol: SymbolId) -> Option<Callee<'a>> {
    let sem = &p.files[file].semantic;
    match sem.symbol_declaration(symbol).kind() {
        // An overloaded function is declared first by a signature with no
        // body (TypeScript puts the implementation last): nothing is known.
        // A name declared twice (the last declaration wins) or reassigned
        // is not what its first declaration says.
        AstKind::Function(f)
            if f.body.is_some()
                && !sem.scoping().symbol_is_mutated(symbol)
                && sem.scoping().symbol_redeclarations(symbol).len() <= 1 =>
        {
            Some(fn_callee(file, f))
        }
        AstKind::VariableDeclarator(d) if !sem.scoping().symbol_is_mutated(symbol) => {
            function_expr(file, d.init.as_ref()?)
        }
        _ => None,
    }
}

fn function_expr<'a>(file: FileId, e: &'a Expression<'a>) -> Option<Callee<'a>> {
    match super::interp::strip_parens(e) {
        Expression::FunctionExpression(f) if f.body.is_some() => Some(fn_callee(file, f)),
        Expression::ArrowFunctionExpression(a) => Some(Callee {
            file,
            params: &a.params,
            uses_this: false,
            // An arrow's `arguments` is the enclosing function's.
            uses_arguments: false,
        }),
        _ => None,
    }
}

fn member_function<'a>(
    p: &Project<'a>,
    file: FileId,
    symbol: SymbolId,
    name: &str,
) -> Option<Callee<'a>> {
    let sem = &p.files[file].semantic;
    match sem.symbol_declaration(symbol).kind() {
        AstKind::VariableDeclarator(d) if !sem.scoping().symbol_is_mutated(symbol) => {
            let Expression::ObjectExpression(o) = super::interp::strip_parens(d.init.as_ref()?)
            else {
                return None;
            };
            // A sibling method that reads `this` (the object) may replace
            // any method, and so may a getter or setter.
            // A property with a computed name may be any property.
            let shared = o.properties.iter().any(|prop| match prop {
                ObjectPropertyKind::MethodProperty(m) => {
                    m.kind != ObjectMethodKind::Method
                        || m.key.static_name().is_none()
                        || reads_this_or_arguments(&m.value).0
                }
                ObjectPropertyKind::ObjectProperty(prop) if prop.key.static_name().is_none() => {
                    true
                }
                ObjectPropertyKind::ObjectProperty(prop) => matches!(
                    super::interp::strip_parens(&prop.value),
                    Expression::FunctionExpression(f) if reads_this_or_arguments(f).0
                ),
                ObjectPropertyKind::SpreadProperty(_) => false,
            });
            if shared {
                return None;
            }
            // The last property of that name wins, and a spread may override it.
            let mut found = None;
            for prop in &o.properties {
                match prop {
                    ObjectPropertyKind::ObjectProperty(prop) => {
                        if key_is(&prop.key, name) {
                            found = function_expr(file, &prop.value);
                        }
                    }
                    ObjectPropertyKind::MethodProperty(m) => {
                        if key_is(&m.key, name) {
                            found = (m.kind == ObjectMethodKind::Method && m.value.body.is_some())
                                .then(|| fn_callee(file, &m.value));
                        }
                    }
                    ObjectPropertyKind::SpreadProperty(_) => found = None,
                }
            }
            found
        }
        // A class is never trusted: its static methods can be replaced in
        // more ways than this check follows (accessors, decorators,
        // inheritance, a later member of the same name, a merged namespace).
        _ => None,
    }
}

/// Whether every reference to `symbol`, in the file that declares it and in
/// the files that import it, reads one of its members (`Lists.m`,
/// `Lists.m(...)`) without writing it. Anything else (an alias, an argument,
/// `x.m = ...`, `x["m"]`, `delete x.m`, a cast) may replace a member.
fn only_member_reads(p: &Project<'_>, file: FileId, symbol: SymbolId) -> bool {
    let reads = |sem: &Semantic<'_>, s: SymbolId| {
        sem.scoping().get_resolved_references(s).all(|r| {
            let nodes = sem.nodes();
            let span = nodes.kind(r.node_id()).span();
            matches!(
                nodes.kind(nodes.parent_id(r.node_id())),
                AstKind::StaticMemberExpression(m) if m.object.span() == span
            ) && !member_written(sem, r.node_id(), 0)
        })
    };
    if !reads(&p.files[file].semantic, symbol) || imported_at_run_time(p, file) {
        return false;
    }
    let names: Vec<&String> = p.files[file]
        .exports
        .iter()
        .filter(|(_, e)| matches!(e, Export::Local(s) if *s == symbol))
        .map(|(n, _)| n)
        .collect();
    for (other, source) in p.files.iter().enumerate() {
        for (local, import) in &source.imports {
            if p.resolve(other, &import.specifier) != Some(file) {
                continue;
            }
            let imported = match &import.name {
                ImportName::Named(n) => n.as_str(),
                ImportName::Default => "default",
                ImportName::Namespace => return false,
            };
            if names.iter().any(|n| n.as_str() == imported) && !reads(&source.semantic, *local) {
                return false;
            }
        }
    }
    true
}

/// Whether some code may reach the bindings of `file` without naming them
/// where the extractor looks: a load by `import(...)`, or a direct `eval` in
/// it or in a file that imports it.
pub(crate) fn loads_unseen(p: &Project<'_>, file: FileId) -> bool {
    imported_at_run_time(p, file)
        || calls_eval(p, file)
        || p.files.iter().enumerate().any(|(other, source)| {
            source
                .imports
                .values()
                .any(|i| p.resolve(other, &i.specifier) == Some(file))
                && calls_eval(p, other)
        })
}

/// Whether some file loads `file` with `import(...)` (whose module object
/// hands out every export), or loads something it cannot name.
fn imported_at_run_time(p: &Project<'_>, file: FileId) -> bool {
    struct Dynamic<'p, 'a> {
        p: &'p Project<'a>,
        from: FileId,
        target: FileId,
        hit: bool,
    }
    impl<'a> Visit<'a> for Dynamic<'_, '_> {
        fn visit_import_expression(&mut self, e: &oxc_ast::ast::ImportExpression<'a>) {
            match &e.source {
                Expression::StringLiteral(s) => {
                    if s.value
                        .as_str()
                        .is_none_or(|v| self.p.resolve(self.from, v) == Some(self.target))
                    {
                        self.hit = true;
                    }
                }
                _ => self.hit = true,
            }
            walk::walk_import_expression(self, e);
        }
    }
    (0..p.files.len()).any(|from| {
        let mut v = Dynamic {
            p,
            from,
            target: file,
            hit: false,
        };
        v.visit_program(p.files[from].program);
        v.hit
    })
}

/// Whether `file` calls `eval` (directly, so it sees the local scope).
pub(crate) fn calls_eval(p: &Project<'_>, file: FileId) -> bool {
    struct Eval(bool);
    impl<'a> Visit<'a> for Eval {
        fn visit_call_expression(&mut self, c: &CallExpression<'a>) {
            if c.callee.is_specific_id("eval") {
                self.0 = true;
            }
            walk::walk_call_expression(self, c);
        }
    }
    let mut v = Eval(false);
    v.visit_program(p.files[file].program);
    v.0
}

fn key_is(key: &PropertyKey<'_>, name: &str) -> bool {
    key.static_name().is_some_and(|k| k == name)
}

fn fn_callee<'a>(file: FileId, f: &'a oxc_ast::ast::Function<'a>) -> Callee<'a> {
    let (uses_this, uses_arguments) = reads_this_or_arguments(f);
    Callee {
        file,
        params: &f.params,
        uses_this,
        uses_arguments,
    }
}

/// Whether a function's body (nested functions included, which only errs
/// on the safe side) reads `this`, and whether it reads `arguments` or `eval`.
pub(crate) fn reads_this_or_arguments(f: &oxc_ast::ast::Function<'_>) -> (bool, bool) {
    struct Reads(bool, bool);
    impl<'a> Visit<'a> for Reads {
        fn visit_this_expression(&mut self, _: &ThisExpression) {
            self.0 = true;
        }
        fn visit_identifier_reference(&mut self, id: &oxc_ast::ast::IdentifierReference<'a>) {
            // `eval` reaches every parameter without naming it, too.
            if id.name == "arguments" || id.name == "eval" {
                self.1 = true;
            }
        }
    }
    let mut v = Reads(false, false);
    // Default values of parameters run in the function too.
    walk::walk_formal_parameters(&mut v, &f.params);
    if let Some(body) = &f.body {
        walk::walk_function_body(&mut v, body);
    }
    (v.0, v.1)
}

/// The value at `span` is an argument of `call`, and the project function
/// the call runs neither changes nor hands on the parameter that receives it.
#[allow(clippy::too_many_arguments)]
fn kept_by_callee(
    p: &Project<'_>,
    sem: &Semantic<'_>,
    call: &CallExpression<'_>,
    span: oxc_span::Span,
    nest: u32,
    own: Own,
    safe_methods: &[String],
    depth: u32,
) -> bool {
    let Some(file) = file_of(p, sem) else {
        return false;
    };
    let Some(callee) =
        callee_of(p, file, &call.callee).or_else(|| this_or_field_callee_of(p, file, call))
    else {
        return false;
    };
    if callee.uses_arguments {
        return false;
    }
    let Some(index) = call.arguments.iter().position(|a| a.span() == span) else {
        return false;
    };
    if call.arguments[..=index]
        .iter()
        .any(|a| matches!(a, Argument::SpreadElement(_)))
        || callee.params.items.len() <= index
    {
        return false;
    }
    let Some(param) = callee.params.items[index]
        .pattern
        .get_binding_identifier()
        .and_then(|id| id.symbol_id.get())
    else {
        return false;
    };
    let callee_sem = &p.files[callee.file].semantic;
    !callee_sem
        .scoping()
        .get_resolved_references(param)
        .any(|r| {
            r.is_write()
                || value_escapes(
                    p,
                    callee_sem,
                    r.node_id(),
                    nest,
                    own,
                    safe_methods,
                    depth + 1,
                )
        })
}

/// The binding an escape check started from, with its level of nesting: a
/// value met at that level along its references is that object (or one
/// beside it in a container, which the check is not about).
type Own = Option<(u32, FileId, SymbolId)>;

/// `<value>.m()` where the value, at the level the check started from, is
/// the object literal the checked binding holds and `m` one of its own
/// methods that never reads `this` (a strategy, #66): the call runs that
/// method, which is not handed the object.
fn own_method_ignores_this(
    p: &Project<'_>,
    sem: &Semantic<'_>,
    member: NodeId,
    nest: u32,
    own: Own,
) -> bool {
    let Some((level, file, symbol)) = own else {
        return false;
    };
    let AstKind::StaticMemberExpression(m) = sem.nodes().kind(member) else {
        return false;
    };
    let Some(below) = level.checked_sub(nest) else {
        return false;
    };
    let mut receivers = Vec::new();
    receivers_at(p, file, symbol, below, &mut receivers)
        && receivers.into_iter().all(|(file, symbol)| {
            member_function(p, file, symbol, m.property.name.as_str()).is_some_and(|c| !c.uses_this)
        })
}

/// The bindings the object literal bound to `symbol` holds `below` levels
/// down (itself at 0), when every value on the way is a name (`{ CARD:
/// card }`); for `const s = TABLE[key]`, what `TABLE` holds one level
/// further. False for anything else.
fn receivers_at(
    p: &Project<'_>,
    file: FileId,
    symbol: SymbolId,
    below: u32,
    out: &mut Vec<(FileId, SymbolId)>,
) -> bool {
    let sem = &p.files[file].semantic;
    let AstKind::VariableDeclarator(d) = sem.symbol_declaration(symbol).kind() else {
        return false;
    };
    let init = d.init.as_ref().map(super::interp::strip_parens);
    // `const strategy = TABLE[key]`: one of the table's entries.
    if let Some(Expression::ComputedMemberExpression(m)) = init
        && let Expression::Identifier(table) = super::interp::strip_parens(&m.object)
    {
        return table
            .reference_id
            .get()
            .and_then(|r| symbol_of(p, file, r))
            .and_then(|s| declared(p, file, s, 0))
            .is_some_and(|(file, table)| receivers_at(p, file, table, below + 1, out));
    }
    if below == 0 {
        out.push((file, symbol));
        return true;
    }
    let Some(Expression::ObjectExpression(o)) = init else {
        return false;
    };
    o.properties.iter().all(|prop| {
        let ObjectPropertyKind::ObjectProperty(prop) = prop else {
            return false;
        };
        let Expression::Identifier(id) = super::interp::strip_parens(&prop.value) else {
            return false;
        };
        id.reference_id
            .get()
            .and_then(|r| symbol_of(p, file, r))
            .and_then(|s| declared(p, file, s, 0))
            .is_some_and(|(file, symbol)| receivers_at(p, file, symbol, below - 1, out))
    })
}

fn this_or_field_callee_of<'a>(
    p: &'a Project<'a>,
    file: FileId,
    call: &CallExpression<'a>,
) -> Option<Callee<'a>> {
    let Expression::StaticMemberExpression(outer) = call.callee.get_inner_expression() else {
        return None;
    };
    let method_name = outer.property.name.as_str();
    if matches!(
        outer.object.get_inner_expression(),
        Expression::ThisExpression(_)
    ) {
        let sem = &p.files[file].semantic;
        let nodes = sem.nodes();
        let call_node = nodes
            .iter()
            .find(|n| matches!(n.kind(), AstKind::CallExpression(c) if c.span == call.span))?;
        let mut cur = call_node.id();
        let mut in_static = false;
        let mut saw_method = false;
        let enclosing_class = loop {
            let par = nodes.parent_id(cur);
            if par == cur {
                return None;
            }
            match nodes.kind(par) {
                AstKind::MethodDefinition(m) if !saw_method => {
                    in_static = m.r#static;
                    saw_method = true;
                }
                AstKind::Class(c) => break c,
                _ => {}
            }
            cur = par;
        };
        for el in &enclosing_class.body.body {
            if let oxc_ast::ast::ClassElement::MethodDefinition(m) = el
                && m.r#static == in_static
                && m.kind == oxc_ast::ast::MethodDefinitionKind::Method
                && m.key.is_specific_static_name(method_name)
                && m.value.body.is_some()
            {
                let is_private = matches!(
                    m.accessibility,
                    Some(oxc_ast::ast::TSAccessibility::Private)
                );
                if !is_private && !in_static {
                    let esym = enclosing_class
                        .id
                        .as_ref()
                        .and_then(|id| id.symbol_id.get());
                    if enclosing_class.r#abstract
                        || esym.is_none_or(|sym| {
                            class_has_subclass_or_impl(p, file, sym, enclosing_class)
                                || class_has_di_override(p, file, sym)
                        })
                    {
                        return None;
                    }
                }
                let (uses_this, uses_arguments) = reads_this_or_arguments(&m.value);
                return Some(Callee {
                    file,
                    params: &m.value.params,
                    uses_this,
                    uses_arguments,
                });
            }
        }
        return None;
    }
    let (tf, f) = resolve_this_field_method(p, file, call)?;
    // Verify the resolved target class has no subclasses that could override
    // `method_name`.
    let tnodes = p.files[tf].semantic.nodes();
    let fn_node = tnodes
        .iter()
        .find(|n| matches!(n.kind(), AstKind::Function(ff) if ff.span == f.span))?;
    let mut cur = fn_node.id();
    while let par = tnodes.parent_id(cur)
        && par != cur
    {
        if let AstKind::Class(tc) = tnodes.kind(par) {
            let tsym = tc.id.as_ref().and_then(|id| id.symbol_id.get());
            if tc.r#abstract
                || tsym.is_none_or(|sym| {
                    class_has_subclass_or_impl(p, tf, sym, tc) || class_has_di_override(p, tf, sym)
                })
            {
                return None;
            }
            break;
        }
        cur = par;
    }
    let (uses_this, uses_arguments) = reads_this_or_arguments(f);
    Some(Callee {
        file: tf,
        params: &f.params,
        uses_this,
        uses_arguments,
    })
}

/// Precomputed whole-project index of subclassed/implemented classes and
/// NestJS DI provider overrides, so `class_has_subclass_or_impl` and
/// `class_has_di_override` are O(1) instead of scanning every AST node on
/// every local binding.
pub(crate) struct ClassDispatchIndex {
    subclassed_syms: HashSet<(FileId, SymbolId)>,
    subclassed_names: HashSet<String>,
    di_override_syms: HashSet<(FileId, SymbolId)>,
    di_override_any: bool,
}

impl ClassDispatchIndex {
    fn build(p: &Project<'_>) -> Self {
        let mut idx = Self {
            subclassed_syms: HashSet::new(),
            subclassed_names: HashSet::new(),
            di_override_syms: HashSet::new(),
            di_override_any: false,
        };
        let record_ident =
            |idx: &mut Self, f: FileId, id: &oxc_ast::ast::IdentifierReference<'_>| {
                let sem = &p.files[f].semantic;
                if let Some(ref_id) = id.reference_id.get()
                    && let Some(sym) = sem.scoping().get_reference(ref_id).symbol_id()
                    && let Some((df, dsym)) = resolve_local_or_imported_decl(p, f, sym, 0)
                {
                    idx.subclassed_syms.insert((df, dsym));
                } else {
                    idx.subclassed_names.insert(id.name.as_str().to_owned());
                }
            };
        for (f, src) in p.files.iter().enumerate() {
            let sem = &src.semantic;
            for n in sem.nodes().iter() {
                match n.kind() {
                    AstKind::Class(c) => {
                        if let Some(sc) = &c.heritage {
                            match sc.expression.get_inner_expression() {
                                Expression::Identifier(id) => record_ident(&mut idx, f, id),
                                Expression::StaticMemberExpression(m) => {
                                    idx.subclassed_names
                                        .insert(m.property.name.as_str().to_owned());
                                }
                                _ => {}
                            }
                        }
                        for imp in &c.implements {
                            match &imp.expression {
                                oxc_ast::ast::TSTypeName::IdentifierReference(id) => {
                                    record_ident(&mut idx, f, id);
                                }
                                oxc_ast::ast::TSTypeName::QualifiedName(q) => {
                                    idx.subclassed_names
                                        .insert(q.right.name.as_str().to_owned());
                                }
                                oxc_ast::ast::TSTypeName::ThisExpression(_) => {}
                            }
                        }
                    }
                    AstKind::ObjectExpression(obj) => {
                        let has_override_key = obj.properties.iter().any(|prop| match prop {
                            ObjectPropertyKind::ObjectProperty(prop) => {
                                prop.key.is_specific_static_name("useClass")
                                    || prop.key.is_specific_static_name("useFactory")
                                    || prop.key.is_specific_static_name("useValue")
                                    || prop.key.is_specific_static_name("useExisting")
                            }
                            _ => false,
                        });
                        if !has_override_key {
                            continue;
                        }
                        for prop in &obj.properties {
                            let ObjectPropertyKind::ObjectProperty(prop) = prop else {
                                continue;
                            };
                            if !prop.key.is_specific_static_name("provide") {
                                continue;
                            }
                            match prop.value.get_inner_expression() {
                                Expression::StringLiteral(_) | Expression::NumericLiteral(_) => {}
                                Expression::Identifier(id) => {
                                    let Some(sym) = id
                                        .reference_id
                                        .get()
                                        .and_then(|r| sem.scoping().get_reference(r).symbol_id())
                                    else {
                                        idx.di_override_any = true;
                                        continue;
                                    };
                                    if let Some(imp) = p.files[f].imports.get(&sym)
                                        && p.resolve(f, &imp.specifier).is_none()
                                    {
                                        continue;
                                    }
                                    match resolve_local_or_imported_decl(p, f, sym, 0) {
                                        Some((df, dsym)) => {
                                            idx.di_override_syms.insert((df, dsym));
                                        }
                                        None => {
                                            idx.di_override_any = true;
                                        }
                                    }
                                }
                                Expression::StaticMemberExpression(m) => {
                                    if let Expression::Identifier(obj_id) =
                                        m.object.get_inner_expression()
                                        && let Some(sym) = obj_id.reference_id.get().and_then(|r| {
                                            sem.scoping().get_reference(r).symbol_id()
                                        })
                                    {
                                        if let Some(imp) = p.files[f].imports.get(&sym) {
                                            if matches!(imp.name, ImportName::Namespace) {
                                                let Some(ns_file) = p.resolve(f, &imp.specifier)
                                                else {
                                                    continue;
                                                };
                                                match resolve_export_decl(
                                                    p,
                                                    ns_file,
                                                    m.property.name.as_str(),
                                                    0,
                                                ) {
                                                    Some((df, dsym)) => {
                                                        idx.di_override_syms.insert((df, dsym));
                                                    }
                                                    None => {
                                                        idx.di_override_any = true;
                                                    }
                                                }
                                                continue;
                                            }
                                            if p.resolve(f, &imp.specifier).is_none() {
                                                continue;
                                            }
                                        }
                                        if let Some((df, dsym)) =
                                            resolve_local_or_imported_decl(p, f, sym, 0)
                                            && matches!(
                                                p.files[df]
                                                    .semantic
                                                    .symbol_declaration(dsym)
                                                    .kind(),
                                                AstKind::TSEnumDeclaration(_)
                                            )
                                        {
                                            continue;
                                        }
                                    }
                                    idx.di_override_any = true;
                                }
                                Expression::CallExpression(c)
                                    if matches!(
                                        c.callee.get_inner_expression(),
                                        Expression::Identifier(id) if id.name == "Symbol"
                                    ) => {}
                                _ => {
                                    idx.di_override_any = true;
                                }
                            }
                        }
                    }
                    _ => {}
                }
            }
        }
        idx
    }
}

fn class_dispatch_index<'p>(p: &'p Project<'_>) -> &'p ClassDispatchIndex {
    p.class_dispatch
        .get_or_init(|| ClassDispatchIndex::build(p))
}

pub(crate) fn class_has_subclass_or_impl(
    p: &Project<'_>,
    target_file: FileId,
    target_sym: SymbolId,
    target: &oxc_ast::ast::Class<'_>,
) -> bool {
    let Some(name) = target.id.as_ref().map(|id| id.name.as_str()) else {
        return true;
    };
    let idx = class_dispatch_index(p);
    idx.subclassed_syms.contains(&(target_file, target_sym)) || idx.subclassed_names.contains(name)
}

/// Conservative check for NestJS custom provider overrides
/// (`{ provide: TargetClass, useClass / useFactory / useValue / useExisting: ... }`),
/// resolving imported aliases back to their declaring `(FileId, SymbolId)` and
/// failing closed on unresolvable non-literal `provide:` tokens.
pub(crate) fn class_has_di_override(
    p: &Project<'_>,
    target_file: FileId,
    target_sym: SymbolId,
) -> bool {
    let idx = class_dispatch_index(p);
    idx.di_override_any || idx.di_override_syms.contains(&(target_file, target_sym))
}

/// A method call on the value runs a project function that never reads
/// `this`, so the value is not handed to it.
fn callee_ignores_this(p: &Project<'_>, sem: &Semantic<'_>, call: &CallExpression<'_>) -> bool {
    file_of(p, sem)
        .and_then(|file| callee_of(p, file, &call.callee))
        .is_some_and(|c| !c.uses_this)
}

/// Checks whether a non-exported top-level `const` lookup table is never
/// mutated or escaped anywhere in `file`: every reference is either a
/// read-only element lookup (`TABLE[k]` / `TABLE.k`, optionally with `?? []`)
/// whose result is only read with `.includes`/`.some`/`.every`/`.length`, or
/// an `Object.entries`/`keys`/`values` iteration in a `for..of` whose value
/// binding is only used read-only.
fn readonly_const_table_inner(p: &Project<'_>, file: FileId, symbol: SymbolId) -> bool {
    if calls_eval(p, file) {
        return false;
    }
    let f = &p.files[file];
    if f.exports
        .values()
        .any(|e| matches!(e, crate::project::Export::Local(s) if *s == symbol))
    {
        return false;
    }
    let sem = &f.semantic;
    let scoping = sem.scoping();
    if scoping.symbol_scope_id(symbol) != scoping.root_scope_id()
        || scoping.symbol_is_mutated(symbol)
        || scoping.symbol_redeclarations(symbol).len() > 1
    {
        return false;
    }
    let decl_node = scoping.symbol_declaration(symbol);
    let is_const = matches!(sem.nodes().kind(decl_node), AstKind::VariableDeclarator(_))
        && matches!(
            sem.nodes().parent_kind(decl_node),
            AstKind::VariableDeclaration(vd) if vd.kind == oxc_ast::ast::VariableDeclarationKind::Const
        );
    if !is_const {
        return false;
    }

    /// Walks up through parentheses and compile-time TS wrappers.
    fn climb_wrappers(sem: &Semantic<'_>, mut node: NodeId) -> NodeId {
        loop {
            let parent = sem.nodes().parent_id(node);
            if matches!(
                sem.nodes().kind(parent),
                AstKind::ParenthesizedExpression(_)
                    | AstKind::TSAsExpression(_)
                    | AstKind::TSSatisfiesExpression(_)
                    | AstKind::TSNonNullExpression(_)
                    | AstKind::TSTypeAssertion(_)
            ) {
                node = parent;
            } else {
                return node;
            }
        }
    }

    /// Checks whether a binding `sym` holding an array/primitive entry from
    /// the table is only used in read-only array/primitive operations.
    fn entry_binding_readonly(sem: &Semantic<'_>, sym: SymbolId) -> bool {
        let scoping = sem.scoping();
        if scoping.symbol_is_mutated(sym) || scoping.symbol_redeclarations(sym).len() > 1 {
            return false;
        }
        scoping
            .get_resolved_references(sym)
            .all(|r| !r.is_write() && entry_node_readonly(sem, r.node_id()))
    }

    /// Checks whether a node evaluating to a table entry (array of primitives
    /// or primitive) is consumed solely by read-only operations.
    fn entry_node_readonly(sem: &Semantic<'_>, node: NodeId) -> bool {
        let mut cur = climb_wrappers(sem, node);
        // Allow `TABLE[k] ?? []` (empty fallback array).
        let parent = sem.nodes().parent_id(cur);
        if let AstKind::LogicalExpression(l) = sem.nodes().kind(parent)
            && l.operator == oxc_ast::ast::LogicalOperator::Coalesce
            && l.left.span() == sem.nodes().kind(cur).span()
            && matches!(
                l.right.get_inner_expression(),
                Expression::ArrayExpression(arr) if arr.elements.is_empty()
            )
        {
            cur = climb_wrappers(sem, parent);
        }
        let parent = sem.nodes().parent_id(cur);
        match sem.nodes().kind(parent) {
            AstKind::VariableDeclarator(vd) => {
                if vd.init.as_ref().map(|e| e.span()) != Some(sem.nodes().kind(cur).span()) {
                    return false;
                }
                let Some(id) = vd.id.get_binding_identifier() else {
                    return false;
                };
                let Some(sym) = id.symbol_id.get() else {
                    return false;
                };
                entry_binding_readonly(sem, sym)
            }
            AstKind::StaticMemberExpression(s)
                if s.object.span() == sem.nodes().kind(cur).span() =>
            {
                let prop = s.property.name.as_str();
                if prop == "length" {
                    return true;
                }
                if matches!(prop, "includes" | "indexOf") {
                    let gp = sem.nodes().parent_id(parent);
                    return matches!(sem.nodes().kind(gp), AstKind::CallExpression(c) if c.callee.span() == s.span);
                }
                if matches!(prop, "some" | "every") {
                    let gp = sem.nodes().parent_id(parent);
                    if let AstKind::CallExpression(c) = sem.nodes().kind(gp)
                        && c.callee.span() == s.span
                        && c.arguments.len() == 1
                        && let Some(arg) = c.arguments[0].as_expression()
                    {
                        // An arrow callback with <= 2 parameters (no rest, no
                        // `arguments` object) receives only `(element, index)`
                        // — both primitive strings/numbers — never the 3rd
                        // `array` parameter; any lexical capture of the table
                        // or entry binding is checked by the enclosing loops.
                        return matches!(
                            arg.get_inner_expression(),
                            Expression::ArrowFunctionExpression(a)
                                if a.params.rest.is_none() && a.params.items.len() <= 2
                        );
                    }
                }
                false
            }
            _ => false,
        }
    }

    for r in scoping.get_resolved_references(symbol) {
        if r.is_write() {
            return false;
        }
        let cur = climb_wrappers(sem, r.node_id());
        let parent = sem.nodes().parent_id(cur);
        match sem.nodes().kind(parent) {
            // Form A: `TABLE[k]` or `TABLE.k`
            AstKind::ComputedMemberExpression(c)
                if c.object.span() == sem.nodes().kind(cur).span() =>
            {
                if member_written(sem, r.node_id(), 0) || !entry_node_readonly(sem, parent) {
                    return false;
                }
            }
            AstKind::StaticMemberExpression(s)
                if s.object.span() == sem.nodes().kind(cur).span() =>
            {
                if member_written(sem, r.node_id(), 0) || !entry_node_readonly(sem, parent) {
                    return false;
                }
            }
            // Form B: `for (const [k, v] of Object.entries(TABLE))` / `keys` / `values`
            AstKind::CallExpression(c)
                if c.arguments.len() == 1
                    && c.arguments[0].as_expression().map(|e| e.span())
                        == Some(sem.nodes().kind(cur).span()) =>
            {
                let Some(Expression::StaticMemberExpression(m)) =
                    Some(c.callee.get_inner_expression())
                else {
                    return false;
                };
                let method = m.property.name.as_str();
                if !matches!(method, "entries" | "keys" | "values") {
                    return false;
                }
                let Expression::Identifier(obj_id) = m.object.get_inner_expression() else {
                    return false;
                };
                if obj_id.name != "Object"
                    || obj_id
                        .reference_id
                        .get()
                        .and_then(|rid| scoping.get_reference(rid).symbol_id())
                        .is_some()
                {
                    return false;
                }
                let call_cur = climb_wrappers(sem, parent);
                let call_parent = sem.nodes().parent_id(call_cur);
                let AstKind::ForOfStatement(fo) = sem.nodes().kind(call_parent) else {
                    return false;
                };
                if fo.right.span() != sem.nodes().kind(call_cur).span() {
                    return false;
                }
                if method == "keys" {
                    continue;
                }
                let oxc_ast::ast::ForStatementLeft::VariableDeclaration(vd) = &fo.left else {
                    return false;
                };
                let [decl] = vd.declarations.as_slice() else {
                    return false;
                };
                match method {
                    "values" => {
                        let Some(id) = decl.id.get_binding_identifier() else {
                            return false;
                        };
                        let Some(sym) = id.symbol_id.get() else {
                            return false;
                        };
                        if !entry_binding_readonly(sem, sym) {
                            return false;
                        }
                    }
                    "entries" => {
                        let oxc_ast::ast::BindingPattern::ArrayPattern(arr) = &decl.id else {
                            return false;
                        };
                        if arr.rest.is_some() || arr.elements.len() > 2 {
                            return false;
                        }
                        if let Some(Some(val_pat)) = arr.elements.get(1) {
                            let Some(id) = val_pat.get_binding_identifier() else {
                                return false;
                            };
                            let Some(sym) = id.symbol_id.get() else {
                                return false;
                            };
                            if !entry_binding_readonly(sem, sym) {
                                return false;
                            }
                        }
                    }
                    _ => return false,
                }
            }
            _ => return false,
        }
    }
    true
}
