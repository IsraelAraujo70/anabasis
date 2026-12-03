//! Can the object a binding holds change after the extractor read it?
//!
//! The interpreter keeps object and array literals as values (`data`,
//! `where`, a list of statuses). That is only safe while nothing writes into
//! them or hands them to code that might: `data.status = X`, `list.push(Y)`,
//! `delete where.status`, `helper(data)`, `const alias = data`. Every such
//! reference makes the binding opaque.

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
    let here = semantic.scoping().get_resolved_references(symbol).any(|r| {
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
            let (hands_to_callback, reads_only, known_this_free) = match nodes.kind(node) {
                AstKind::StaticMemberExpression(m) => {
                    let name = m.property.name.as_str();
                    (
                        CALLBACK_METHODS.contains(&name),
                        matches!(
                            name,
                            "includes" | "indexOf" | "lastIndexOf" | "has" | "join"
                        ) || (!deep && matches!(name, "at" | "slice" | "toString")),
                        own.is_some_and(|(level, _, _)| level == nest)
                            && safe_methods.iter().any(|s| s == name),
                    )
                }
                _ => (true, false, false),
            };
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
fn calls_eval(p: &Project<'_>, file: FileId) -> bool {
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

/// A method call on the value runs a project function that never reads
/// `this`, so the value is not handed to it.
fn callee_ignores_this(p: &Project<'_>, sem: &Semantic<'_>, call: &CallExpression<'_>) -> bool {
    file_of(p, sem)
        .and_then(|file| callee_of(p, file, &call.callee))
        .is_some_and(|c| !c.uses_this)
}
