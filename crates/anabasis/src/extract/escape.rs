//! Can the object a binding holds change after the extractor read it?
//!
//! The interpreter keeps object and array literals as values (`data`,
//! `where`, a list of statuses). That is only safe while nothing writes into
//! them or hands them to code that might: `data.status = X`, `list.push(Y)`,
//! `delete where.status`, `helper(data)`, `const alias = data`. Every such
//! reference makes the binding opaque.

use oxc_ast::AstKind;
use oxc_ast::ast::{BindingPattern, CallExpression, Expression, UnaryOperator};
use oxc_semantic::{NodeId, Semantic, SymbolId};
use oxc_span::GetSpan;

use super::Extractor;
use crate::project::{Export, FileId, ImportName, Project};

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
        let semantic = &self.p.files[file].semantic;
        let here = semantic
            .scoping()
            .get_resolved_references(symbol)
            .any(|r| r.is_write() || value_escapes(self.p, semantic, r.node_id(), nest, 0));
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
                    .any(|r| r.is_write() || value_escapes(self.p, sem, r.node_id(), nest, 0))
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
fn value_escapes(p: &Project<'_>, sem: &Semantic<'_>, node: NodeId, nest: u32, depth: u32) -> bool {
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
        | AstKind::LogicalExpression(_) => value_escapes(p, sem, parent, nest, depth + 1),
        AstKind::ConditionalExpression(c) => {
            c.test.span() != span && value_escapes(p, sem, parent, nest, depth + 1)
        }
        AstKind::SequenceExpression(s) => {
            s.expressions.last().is_some_and(|e| e.span() == span)
                && value_escapes(p, sem, parent, nest, depth + 1)
        }
        AstKind::StaticMemberExpression(m) => {
            m.object.span() == span && member_escapes(p, sem, parent, nest, depth + 1)
        }
        AstKind::ComputedMemberExpression(m) => {
            m.object.span() == span && member_escapes(p, sem, parent, nest, depth + 1)
        }
        AstKind::PrivateFieldExpression(_) => member_escapes(p, sem, parent, nest, depth + 1),
        AstKind::CallExpression(c) => c.callee.span() != span && !safe_call(p, c),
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
        // `const next = TABLE[key]`: an alias, as safe as what its own
        // references do with it.
        AstKind::VariableDeclarator(d) if d.init.as_ref().is_some_and(|i| i.span() == span) => {
            // `const next = T[k]` is an alias of the value; `const { a } =
            // T[k]` and `const [a] = T[k]` copy its properties, one level
            // down. Each is as safe as what its own references do with it.
            let (symbols, nest) = match &d.id {
                BindingPattern::BindingIdentifier(id) => (vec![id.symbol_id.get()], nest),
                BindingPattern::ObjectPattern(o) if o.rest.is_none() => (
                    o.properties
                        .iter()
                        .map(|prop| pattern_symbol(&prop.value))
                        .collect(),
                    nest.saturating_sub(1),
                ),
                BindingPattern::ArrayPattern(a) if a.rest.is_none() => (
                    // A hole binds nothing.
                    a.elements.iter().flatten().map(pattern_symbol).collect(),
                    nest.saturating_sub(1),
                ),
                _ => return true,
            };
            let scoping = sem.scoping();
            symbols.into_iter().any(|symbol| match symbol {
                // A nested pattern, or a module-level alias, which may be
                // exported: importers are not followed from here.
                None => true,
                Some(alias) if scoping.symbol_scope_id(alias) == scoping.root_scope_id() => true,
                Some(alias) => scoping
                    .get_resolved_references(alias)
                    .any(|r| r.is_write() || value_escapes(p, sem, r.node_id(), nest, depth + 1)),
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
        // Calling a method that does not change the value; on a deep value,
        // only one that hands nothing out.
        // `forEach`, `map`, `reduce` and the like hand the array itself to
        // their callback, which may change it: only these read it and hand
        // nothing out (on a deep value, not even a copy).
        AstKind::CallExpression(c) if c.callee.span() == span => !matches!(
            nodes.kind(node),
            AstKind::StaticMemberExpression(m)
                if matches!(m.property.name.as_str(), "includes" | "indexOf" | "lastIndexOf" | "has" | "join")
                    || (!deep && matches!(m.property.name.as_str(), "at" | "slice" | "toString"))
        ),
        AstKind::StaticMemberExpression(m) if m.object.span() == span => {
            member_escapes(p, sem, parent, nest.saturating_sub(1), depth + 1)
        }
        AstKind::ComputedMemberExpression(m) if m.object.span() == span => {
            member_escapes(p, sem, parent, nest.saturating_sub(1), depth + 1)
        }
        // A nested object handed on can be changed through the alias; the
        // property read is one level down.
        _ => value_escapes(p, sem, node, nest.saturating_sub(1), depth + 1),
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

/// The symbol a pattern binds, when it is a plain name (with or without a
/// default); `None` for a nested pattern.
fn pattern_symbol(pattern: &BindingPattern<'_>) -> Option<SymbolId> {
    match pattern {
        BindingPattern::BindingIdentifier(id) => id.symbol_id.get(),
        BindingPattern::AssignmentPattern(a) => pattern_symbol(&a.left),
        _ => None,
    }
}
