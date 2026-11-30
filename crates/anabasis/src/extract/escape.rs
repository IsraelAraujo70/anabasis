//! Can the object a binding holds change after the extractor read it?
//!
//! The interpreter keeps object and array literals as values (`data`,
//! `where`, a list of statuses). That is only safe while nothing writes into
//! them or hands them to code that might: `data.status = X`, `list.push(Y)`,
//! `delete where.status`, `helper(data)`, `const alias = data`. Every such
//! reference makes the binding opaque.

use oxc_ast::AstKind;
use oxc_ast::ast::{CallExpression, Expression, UnaryOperator};
use oxc_semantic::{NodeId, Semantic, SymbolId};
use oxc_span::GetSpan;

use super::Extractor;
use crate::project::{FileId, Project};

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
    pub(crate) fn escapes(&self, file: FileId, symbol: SymbolId) -> bool {
        let semantic = &self.p.files[file].semantic;
        semantic
            .scoping()
            .get_resolved_references(symbol)
            .any(|r| r.is_write() || value_escapes(self.p, semantic, r.node_id(), 0))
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
fn value_escapes(p: &Project<'_>, sem: &Semantic<'_>, node: NodeId, depth: u32) -> bool {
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
        | AstKind::LogicalExpression(_) => value_escapes(p, sem, parent, depth + 1),
        AstKind::ConditionalExpression(c) => {
            c.test.span() != span && value_escapes(p, sem, parent, depth + 1)
        }
        AstKind::SequenceExpression(s) => {
            s.expressions.last().is_some_and(|e| e.span() == span)
                && value_escapes(p, sem, parent, depth + 1)
        }
        AstKind::StaticMemberExpression(m) => {
            m.object.span() == span && member_escapes(p, sem, parent, depth + 1)
        }
        AstKind::ComputedMemberExpression(m) => {
            m.object.span() == span && member_escapes(p, sem, parent, depth + 1)
        }
        AstKind::PrivateFieldExpression(_) => member_escapes(p, sem, parent, depth + 1),
        AstKind::CallExpression(c) => c.callee.span() != span && !safe_call(p, c),
        AstKind::ObjectProperty(prop) => {
            prop.value.span() == span
                && container_escapes(p, sem, nodes.parent_id(parent), depth + 1)
        }
        AstKind::ArrayExpression(_) => container_escapes(p, sem, parent, depth + 1),
        AstKind::SpreadElement(_) => {
            // A spread into a literal copies; a spread into a call passes the items.
            matches!(
                nodes.kind(nodes.parent_id(parent)),
                AstKind::CallExpression(_) | AstKind::NewExpression(_)
            )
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
        | AstKind::ForOfStatement(_)
        | AstKind::ForInStatement(_)
        | AstKind::WhileStatement(_)
        | AstKind::DoWhileStatement(_)
        | AstKind::ForStatement(_) => false,
        // An alias, a return value, an argument of `new`, an export: it
        // leaves the extractor's sight.
        _ => true,
    }
}

/// `node` is a member expression reading a property of the tracked value.
fn member_escapes(p: &Project<'_>, sem: &Semantic<'_>, node: NodeId, depth: u32) -> bool {
    if member_written(sem, node, depth) {
        return true;
    }
    let nodes = sem.nodes();
    let span = nodes.kind(node).span();
    let parent = nodes.parent_id(node);
    match nodes.kind(parent) {
        // Calling a method that does not change the value.
        AstKind::CallExpression(c) if c.callee.span() == span => false,
        AstKind::StaticMemberExpression(m) if m.object.span() == span => {
            member_escapes(p, sem, parent, depth + 1)
        }
        AstKind::ComputedMemberExpression(m) if m.object.span() == span => {
            member_escapes(p, sem, parent, depth + 1)
        }
        // A nested object handed on can be changed through the alias.
        _ => value_escapes(p, sem, node, depth + 1),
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
