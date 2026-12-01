//! Can the object a binding holds change after the extractor read it?
//!
//! The interpreter keeps object and array literals as values (`data`,
//! `where`, a list of statuses). That is only safe while nothing writes into
//! them or hands them to code that might: `data.status = X`, `list.push(Y)`,
//! `delete where.status`, `helper(data)`, `const alias = data`. Every such
//! reference makes the binding opaque.

use oxc_ast::AstKind;
use oxc_ast::ast::{
    Argument, CallExpression, ClassElement, Expression, FormalParameters, ObjectMethodKind,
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
    /// The object or array bound to `symbol` may be changed or aliased. A
    /// `deep` value (one holding objects or arrays) also escapes through any
    /// copy or element that exposes what it holds. Importers of an exported
    /// binding count as references.
    pub(crate) fn escapes(&self, file: FileId, symbol: SymbolId, deep: bool) -> bool {
        let semantic = &self.p.files[file].semantic;
        let here = semantic
            .scoping()
            .get_resolved_references(symbol)
            .any(|r| r.is_write() || value_escapes(self.p, semantic, r.node_id(), deep, 0));
        if here {
            return true;
        }
        let scoping = semantic.scoping();
        if scoping.symbol_scope_id(symbol) != scoping.root_scope_id() {
            return false;
        }
        let names: Vec<&String> = self.p.files[file]
            .exports
            .iter()
            .filter(|(_, e)| matches!(e, Export::Local(s) if *s == symbol))
            .map(|(n, _)| n)
            .collect();
        if names.is_empty() {
            return false;
        }
        for (other, source) in self.p.files.iter().enumerate() {
            for (local, import) in &source.imports {
                if self.p.resolve(other, &import.specifier) != Some(file) {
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
                let sem = &source.semantic;
                if sem
                    .scoping()
                    .get_resolved_references(*local)
                    .any(|r| r.is_write() || value_escapes(self.p, sem, r.node_id(), deep, 0))
                {
                    return true;
                }
            }
            // Re-exports hand it to modules this check does not follow.
            let reexported = source.exports.values().any(|e| {
                matches!(e, Export::From { specifier, .. } if self.p.resolve(other, specifier) == Some(file))
            }) || source
                .star_exports
                .iter()
                .any(|s| self.p.resolve(other, s) == Some(file));
            if reexported {
                return true;
            }
        }
        false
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

/// Whether the value produced at `node` can be changed or aliased by what
/// uses it.
fn value_escapes(
    p: &Project<'_>,
    sem: &Semantic<'_>,
    node: NodeId,
    deep: bool,
    depth: u32,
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
    match nodes.kind(parent) {
        AstKind::ParenthesizedExpression(_)
        | AstKind::TSAsExpression(_)
        | AstKind::TSSatisfiesExpression(_)
        | AstKind::TSNonNullExpression(_)
        | AstKind::TSTypeAssertion(_)
        | AstKind::AwaitExpression(_)
        | AstKind::ChainExpression(_)
        | AstKind::LogicalExpression(_) => value_escapes(p, sem, parent, deep, depth + 1),
        AstKind::ConditionalExpression(c) => {
            c.test.span() != span && value_escapes(p, sem, parent, deep, depth + 1)
        }
        AstKind::SequenceExpression(s) => {
            s.expressions.last().is_some_and(|e| e.span() == span)
                && value_escapes(p, sem, parent, deep, depth + 1)
        }
        AstKind::StaticMemberExpression(m) => {
            m.object.span() == span && member_escapes(p, sem, parent, deep, depth + 1)
        }
        AstKind::ComputedMemberExpression(m) => {
            m.object.span() == span && member_escapes(p, sem, parent, deep, depth + 1)
        }
        AstKind::PrivateFieldExpression(_) => member_escapes(p, sem, parent, deep, depth + 1),
        AstKind::CallExpression(c) => {
            c.callee.span() != span
                && !safe_call(p, c)
                && !kept_by_callee(p, sem, c, span, deep, depth)
        }
        AstKind::ObjectProperty(prop) => {
            prop.value.span() == span
                && container_escapes(p, sem, nodes.parent_id(parent), depth + 1)
        }
        AstKind::ArrayExpression(_) => container_escapes(p, sem, parent, depth + 1),
        AstKind::SpreadElement(_) => {
            // A spread into a literal copies the top level only; a spread into
            // a call passes the items.
            deep || matches!(
                nodes.kind(nodes.parent_id(parent)),
                AstKind::CallExpression(_) | AstKind::NewExpression(_)
            )
        }
        // Iterating hands out the elements.
        AstKind::ForOfStatement(_) | AstKind::ForInStatement(_) => deep,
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
    deep: bool,
    depth: u32,
) -> bool {
    if member_written(sem, node, depth) {
        return true;
    }
    let nodes = sem.nodes();
    let span = nodes.kind(node).span();
    let parent = nodes.parent_id(node);
    match nodes.kind(parent) {
        // Calling a method that does not change the value; on a deep value,
        // only one that hands nothing out. A method that calls back with
        // the value (`forEach((x, i, all) => ...)`) hands it to the callback,
        // and a method picked at run time may be any of them.
        AstKind::CallExpression(c) if c.callee.span() == span => {
            let hands_to_callback = match nodes.kind(node) {
                AstKind::StaticMemberExpression(m) => {
                    CALLBACK_METHODS.contains(&m.property.name.as_str())
                }
                _ => true,
            };
            hands_to_callback
                || deep
                    && !matches!(
                        nodes.kind(node),
                        AstKind::StaticMemberExpression(m)
                            if matches!(m.property.name.as_str(), "includes" | "indexOf" | "lastIndexOf" | "has" | "join")
                    )
                    && !callee_ignores_this(p, sem, c)
        }
        AstKind::StaticMemberExpression(m) if m.object.span() == span => {
            member_escapes(p, sem, parent, deep, depth + 1)
        }
        AstKind::ComputedMemberExpression(m) if m.object.span() == span => {
            member_escapes(p, sem, parent, deep, depth + 1)
        }
        // A nested object handed on can be changed through the alias.
        _ => value_escapes(p, sem, node, deep, depth + 1),
    }
}

/// Whether the member expression at `node` (or one starting with it) is
/// written: assigned, updated, deleted, or the callee of a mutating method.
fn member_written(sem: &Semantic<'_>, node: NodeId, depth: u32) -> bool {
    if depth > 32 {
        return true;
    }
    let nodes = sem.nodes();
    let span = nodes.kind(node).span();
    let parent = nodes.parent_id(node);
    if parent == node {
        return false;
    }
    let is_member = matches!(
        nodes.kind(node),
        AstKind::StaticMemberExpression(_)
            | AstKind::ComputedMemberExpression(_)
            | AstKind::PrivateFieldExpression(_)
    );
    match nodes.kind(parent) {
        AstKind::StaticMemberExpression(m) if m.object.span() == span => {
            member_written(sem, parent, depth + 1)
        }
        AstKind::ComputedMemberExpression(m) if m.object.span() == span => {
            member_written(sem, parent, depth + 1)
        }
        AstKind::ParenthesizedExpression(_)
        | AstKind::TSAsExpression(_)
        | AstKind::TSNonNullExpression(_)
        | AstKind::TSSatisfiesExpression(_)
        | AstKind::ChainExpression(_) => member_written(sem, parent, depth + 1),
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

/// An object or array literal holding the value: it escapes unless the
/// literal goes straight into a Prisma call.
fn container_escapes(p: &Project<'_>, sem: &Semantic<'_>, node: NodeId, depth: u32) -> bool {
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
            container_escapes(p, sem, nodes.parent_id(parent), depth + 1)
        }
        AstKind::ArrayExpression(_)
        | AstKind::ParenthesizedExpression(_)
        | AstKind::TSAsExpression(_)
        | AstKind::TSSatisfiesExpression(_) => container_escapes(p, sem, parent, depth + 1),
        AstKind::CallExpression(c) => c.callee.span() == span || !safe_call(p, c),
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
        AstKind::Function(f) if f.body.is_some() => Some(fn_callee(file, f)),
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
        // The first definition of the name: an overloaded method's is a
        // signature with no body, and then nothing is known.
        // A static block, or a static member that reads `this` (which is
        // the class there), may replace any static method.
        // A decorator, on the class or on any member, is handed the class
        // (or the method's descriptor) and may replace a method.
        AstKind::Class(class)
            if !class.decorators.is_empty()
                // An inherited static method reads `this` as this class.
                || class.heritage.is_some()
                // A member with a computed name may be any member.
                || class.body.body.iter().any(|el| match el {
                    ClassElement::MethodDefinition(m) => m.key.static_name().is_none(),
                    ClassElement::PropertyDefinition(d) => d.key.static_name().is_none(),
                    ClassElement::AccessorProperty(a) => a.key.static_name().is_none(),
                    _ => false,
                })
                || class.body.body.iter().any(|el| match el {
                    ClassElement::MethodDefinition(m) => !m.decorators.is_empty(),
                    ClassElement::PropertyDefinition(d) => !d.decorators.is_empty(),
                    ClassElement::AccessorProperty(a) => !a.decorators.is_empty(),
                    _ => false,
                }) =>
        {
            None
        }
        AstKind::Class(class)
            if class.body.body.iter().any(|el| match el {
                ClassElement::StaticBlock(_) => true,
                ClassElement::MethodDefinition(m) if m.r#static => {
                    reads_this_or_arguments(&m.value).0
                }
                ClassElement::PropertyDefinition(d) if d.r#static => d.value.is_some(),
                _ => false,
            }) =>
        {
            None
        }
        AstKind::Class(class) => class.body.body.iter().find_map(|el| match el {
            ClassElement::MethodDefinition(m) if m.r#static && key_is(&m.key, name) => {
                if m.kind != oxc_ast::ast::MethodDefinitionKind::Method {
                    return Some(None);
                }
                Some(m.value.body.as_ref().map(|_| fn_callee(file, &m.value)))
            }
            _ => None,
        })?,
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
/// on the safe side) reads `this`, and whether it reads `arguments`.
fn reads_this_or_arguments(f: &oxc_ast::ast::Function<'_>) -> (bool, bool) {
    struct Reads(bool, bool);
    impl<'a> Visit<'a> for Reads {
        fn visit_this_expression(&mut self, _: &ThisExpression) {
            self.0 = true;
        }
        fn visit_identifier_reference(&mut self, id: &oxc_ast::ast::IdentifierReference<'a>) {
            if id.name == "arguments" {
                self.1 = true;
            }
        }
    }
    let mut v = Reads(false, false);
    if let Some(body) = &f.body {
        walk::walk_function_body(&mut v, body);
    }
    (v.0, v.1)
}

/// The value at `span` is an argument of `call`, and the project function
/// the call runs neither changes nor hands on the parameter that receives it.
fn kept_by_callee(
    p: &Project<'_>,
    sem: &Semantic<'_>,
    call: &CallExpression<'_>,
    span: oxc_span::Span,
    deep: bool,
    depth: u32,
) -> bool {
    let Some(file) = file_of(p, sem) else {
        return false;
    };
    let Some(callee) = callee_of(p, file, &call.callee) else {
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
        .any(|r| r.is_write() || value_escapes(p, callee_sem, r.node_id(), deep, depth + 1))
}

/// A method call on the value runs a project function that never reads
/// `this`, so the value is not handed to it.
fn callee_ignores_this(p: &Project<'_>, sem: &Semantic<'_>, call: &CallExpression<'_>) -> bool {
    file_of(p, sem)
        .and_then(|file| callee_of(p, file, &call.callee))
        .is_some_and(|c| !c.uses_this)
}
