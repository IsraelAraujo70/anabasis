//! The mutation sites of a project: every place an operator applies, found
//! by syntax and the schema (`docs/stryker.md`, "Mutation operators").

use std::collections::BTreeSet;
use std::ops::Range;

use oxc_ast::AstKind;
use oxc_ast::ast::{
    CallExpression, Comment, Expression, ExpressionStatement, ObjectPropertyKind, PropertyKey,
    TemplateLiteral,
};
use oxc_span::GetSpan;

use super::{Edit, Mutant, Operator};
use crate::adapter::prisma::schema::ModelDef;
use crate::extract::interp::{lower_first, strip_parens};
use crate::project::{Project, SourceFile};

/// Longest snippet quoted in [`Mutant::what`], in characters.
const MAX_QUOTE: usize = 80;

/// Every mutant of `project`, in the order of its files, then of the code;
/// no two with the same file and edits.
pub(super) fn find(project: &Project<'_>) -> Vec<Mutant> {
    let mut out = Vec::new();
    for file in &project.files {
        let mut found = find_in_file(project, file);
        found.sort_by(|(a_off, a), (b_off, b)| {
            a_off
                .cmp(b_off)
                .then_with(|| a.operator.cmp(&b.operator))
                .then_with(|| a.edits.cmp(&b.edits))
        });
        let mut seen: BTreeSet<Vec<Edit>> = BTreeSet::new();
        for (_, mutant) in found {
            if seen.insert(mutant.edits.clone()) {
                out.push(mutant);
            }
        }
    }
    out
}

fn find_in_file(project: &Project<'_>, file: &SourceFile<'_>) -> Vec<(u32, Mutant)> {
    let mut out = Vec::new();
    let nodes = file.semantic.nodes();
    for node in nodes.iter() {
        match node.kind() {
            AstKind::CallExpression(call) => {
                find_write_mutants(project, file, call, &mut out);
                if let Some(m) = find_unwrap_transaction(project, file, call) {
                    out.push(m);
                }
            }
            AstKind::ExpressionStatement(stmt) => {
                let parent = nodes.parent_node(node.id()).kind();
                if let Some(m) = find_drop_row_lock(project, file, stmt, parent) {
                    out.push(m);
                }
            }
            _ => {}
        }
    }
    out
}

/// `drop-status-guard` and `relax-conditional-update` on `x.<model>.update`
/// and `updateMany`.
fn find_write_mutants(
    project: &Project<'_>,
    file: &SourceFile<'_>,
    call: &CallExpression<'_>,
    out: &mut Vec<(u32, Mutant)>,
) {
    let Expression::StaticMemberExpression(outer) = strip_parens(&call.callee) else {
        return;
    };
    let method = outer.property.name.as_str();
    if !matches!(method, "update" | "updateMany") {
        return;
    }
    let Expression::StaticMemberExpression(inner) = strip_parens(&outer.object) else {
        return;
    };
    let model_accessor = inner.property.name.as_str();
    let Some(model) = project
        .schema
        .models
        .iter()
        .find(|m| lower_first(&m.name) == model_accessor)
    else {
        return;
    };

    let Some(arg0) = call.arguments.first().and_then(|a| a.as_expression()) else {
        return;
    };
    let Expression::ObjectExpression(arg_obj) = strip_parens(arg0) else {
        return;
    };

    let mut has_data = false;
    let mut where_obj = None;
    for prop in &arg_obj.properties {
        let ObjectPropertyKind::ObjectProperty(p) = prop else {
            continue;
        };
        let PropertyKey::StaticIdentifier(id) = &p.key else {
            continue;
        };
        match id.name.as_str() {
            "data" => has_data = true,
            "where" if !p.shorthand => {
                if let Expression::ObjectExpression(obj) = strip_parens(&p.value) {
                    where_obj = Some(obj);
                }
            }
            _ => {}
        }
    }
    let (true, Some(where_obj)) = (has_data, where_obj) else {
        return;
    };

    // A `where` with a spread cannot be safely narrowed by syntax alone, and
    // removing the only property would leave `where: {}`.
    if where_obj
        .properties
        .iter()
        .any(|p| matches!(p, ObjectPropertyKind::SpreadProperty(_)))
        || where_obj.properties.len() < 2
    {
        return;
    }

    let names: Vec<Option<&str>> = where_obj.properties.iter().map(plain_prop_name).collect();
    for (i, prop) in where_obj.properties.iter().enumerate() {
        let Some(name) = names[i] else {
            continue;
        };
        if matches!(name, "AND" | "OR" | "NOT") || model.field(name).is_none() {
            continue;
        }
        let operator = if name == "status" {
            Operator::DropStatusGuard
        } else if is_unique_field(model, name) {
            continue;
        } else {
            Operator::RelaxConditionalUpdate
        };

        // `update` requires a unique key in its `where`: only remove a property
        // if an `@id` or `@unique` field of the model remains.
        if method == "update" {
            let keeps_unique = names
                .iter()
                .enumerate()
                .any(|(j, other)| j != i && other.is_some_and(|n| is_unique_field(model, n)));
            if !keeps_unique {
                continue;
            }
        }

        let prop_span = prop.span();
        let prop_start = prop_span.start as usize;
        let prop_end = prop_span.end as usize;
        let comma = if i > 0 {
            let prev_end = where_obj.properties[i - 1].span().end as usize;
            find_uncommented_byte(
                file.text,
                prev_end..prop_start,
                b',',
                &file.program.comments,
            )
        } else {
            let next_start = where_obj.properties[1].span().start as usize;
            find_uncommented_byte(
                file.text,
                prop_end..next_start,
                b',',
                &file.program.comments,
            )
        };
        let Some(comma) = comma else {
            continue;
        };

        let edits = if i > 0 {
            if comma + 1 == prop_start {
                vec![blank_edit(file.text, comma, prop_end)]
            } else {
                vec![
                    blank_edit(file.text, comma, comma + 1),
                    blank_edit(file.text, prop_start, prop_end),
                ]
            }
        } else if prop_end == comma {
            vec![blank_edit(file.text, prop_start, comma + 1)]
        } else {
            vec![
                blank_edit(file.text, prop_start, prop_end),
                blank_edit(file.text, comma, comma + 1),
            ]
        };

        let quote = one_line_quote(&file.text[prop_start..prop_end], MAX_QUOTE);
        out.push((
            prop_span.start,
            Mutant {
                operator,
                at: project.loc_in(file, prop_span.start),
                what: format!("removes `{quote}` from the `where` of {model_accessor}.{method}"),
                edits,
            },
        ));
    }
}

/// `drop-row-lock` on a standalone `await x.$queryRaw\`...\`` or
/// `await x.$executeRaw\`...\`` statement taking a row or advisory lock.
fn find_drop_row_lock(
    project: &Project<'_>,
    file: &SourceFile<'_>,
    stmt: &ExpressionStatement<'_>,
    parent: AstKind<'_>,
) -> Option<(u32, Mutant)> {
    // Blanking a single-statement body (`if (c) await tx.$queryRaw...`) would
    // either fail to parse or swallow the statement that follows.
    if !matches!(
        parent,
        AstKind::BlockStatement(_)
            | AstKind::FunctionBody(_)
            | AstKind::Program(_)
            | AstKind::SwitchCase(_)
            | AstKind::StaticBlock(_)
    ) {
        return None;
    }
    let Expression::AwaitExpression(awaited) = strip_parens(&stmt.expression) else {
        return None;
    };
    let Expression::TaggedTemplateExpression(tagged) = strip_parens(&awaited.argument) else {
        return None;
    };
    let Expression::StaticMemberExpression(member) = strip_parens(&tagged.tag) else {
        return None;
    };
    if !matches!(member.property.name.as_str(), "$queryRaw" | "$executeRaw") {
        return None;
    }
    if !is_lock_template(&tagged.quasi) {
        return None;
    }
    // In code written without semicolons the statement may be all that
    // keeps its neighbours apart.
    let (start, end) = (stmt.span.start as usize, stmt.span.end as usize);
    if !neighbours_stay_apart(file.text, start, end, &file.program.comments) {
        return None;
    }

    let tpl_span = tagged.quasi.span;
    let inner = file
        .text
        .get(tpl_span.start as usize + 1..tpl_span.end as usize - 1)
        .unwrap_or("");
    let quote = one_line_quote(inner, MAX_QUOTE);
    Some((
        stmt.span.start,
        Mutant {
            operator: Operator::DropRowLock,
            at: project.loc_in(file, stmt.span.start),
            what: format!("removes the lock `{quote}`"),
            edits: vec![blank_edit(
                file.text,
                stmt.span.start as usize,
                stmt.span.end as usize,
            )],
        },
    ))
}

/// `unwrap-transaction` on `client.$transaction(callback[, options])`.
fn find_unwrap_transaction(
    project: &Project<'_>,
    file: &SourceFile<'_>,
    call: &CallExpression<'_>,
) -> Option<(u32, Mutant)> {
    if call.optional || !matches!(call.arguments.len(), 1 | 2) {
        return None;
    }
    let Expression::StaticMemberExpression(member) = &call.callee else {
        return None;
    };
    if member.optional || member.property.name != "$transaction" {
        return None;
    }

    let arg0 = call.arguments[0].as_expression()?;
    let params = match strip_parens(arg0) {
        Expression::ArrowFunctionExpression(arrow) => &arrow.params,
        Expression::FunctionExpression(func) => &func.params,
        _ => return None,
    };
    if params.items.len() > 1 || params.rest.is_some() {
        return None;
    }

    let callee_span = call.callee.span();
    let callee_start = callee_span.start as usize;
    let after_callee = call
        .type_arguments
        .as_ref()
        .map_or(callee_span.end, |t| t.span.end) as usize;
    let arg0_span = arg0.span();
    let open_paren = find_uncommented_byte(
        file.text,
        after_callee..arg0_span.start as usize,
        b'(',
        &file.program.comments,
    )?;

    // A line break in the callee (or before `(`) would leave `return` followed
    // by a line break once the callee is blanked.
    let prefix = &file.text[callee_start..open_paren];
    if prefix.contains('\n') || prefix.contains('\r') {
        return None;
    }
    // The mutant starts with `(` where the callee was: after a line with no
    // semicolon that would call what the line ends with.
    if !parenthesis_starts_an_expression(file.text, callee_start, &file.program.comments) {
        return None;
    }

    let call_end = call.span.end as usize;
    let close_paren = call_end.checked_sub(1)?;
    if file.text.as_bytes().get(close_paren) != Some(&b')') {
        return None;
    }
    let callback_end = arg0_span.end as usize;
    if callback_end > close_paren {
        return None;
    }

    let client_span = member.object.span();
    let client = &file.text[client_span.start as usize..client_span.end as usize];
    let callee_text = &file.text[callee_start..callee_span.end as usize];
    let tail = format!(
        "{})({client})",
        blank_text(&file.text[callback_end..close_paren])
    );
    Some((
        callee_span.start,
        Mutant {
            operator: Operator::UnwrapTransaction,
            at: project.loc_in(file, callee_span.start),
            what: format!(
                "runs the callback of {} on the plain client",
                one_line_quote(callee_text, MAX_QUOTE)
            ),
            edits: vec![
                blank_edit(file.text, callee_start, open_paren),
                Edit {
                    start: callback_end,
                    end: call_end,
                    text: tail,
                },
            ],
        },
    ))
}

fn plain_prop_name<'a>(prop: &'a ObjectPropertyKind<'a>) -> Option<&'a str> {
    let ObjectPropertyKind::ObjectProperty(p) = prop else {
        return None;
    };
    let PropertyKey::StaticIdentifier(id) = &p.key else {
        return None;
    };
    Some(id.name.as_str())
}

fn is_unique_field(model: &ModelDef, name: &str) -> bool {
    model.unique_fields().any(|f| f.name == name)
}

/// A statement that only takes a lock: a `SELECT` with `FOR UPDATE` or an
/// advisory lock. A lock taken inside a statement that also writes (a CTE
/// before an `UPDATE`) is not one: removing it would remove the write.
fn is_lock_template(tpl: &TemplateLiteral<'_>) -> bool {
    let selects = tpl.quasis.first().is_some_and(|q| {
        let head = q.value.raw.trim_start().as_bytes();
        head.len() >= 6
            && head[..6].eq_ignore_ascii_case(b"select")
            && head.get(6).is_none_or(|b| !is_ident_byte(*b))
    });
    selects
        && tpl.quasis.iter().any(|q| {
            let raw = q.value.raw.as_str();
            has_word_phrase(raw, &["FOR", "UPDATE"])
                || has_word_phrase(raw, &["PG_ADVISORY_XACT_LOCK"])
        })
}

/// Whether `text` contains the ASCII identifier sequence `phrase` (case
/// insensitive), separated only by whitespace, with non-identifier boundaries.
fn has_word_phrase(text: &str, phrase: &[&str]) -> bool {
    let normalized = collapse_ascii_ws(text).to_ascii_uppercase();
    let needle = phrase.join(" ");
    let bytes = normalized.as_bytes();
    let mut from = 0;
    while let Some(pos) = normalized[from..].find(&needle) {
        let start = from + pos;
        let end = start + needle.len();
        let left_ok = start == 0 || !is_ident_byte(bytes[start - 1]);
        let right_ok = end == bytes.len() || !is_ident_byte(bytes[end]);
        if left_ok && right_ok {
            return true;
        }
        from = start + 1;
    }
    false
}

fn is_ident_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

fn collapse_ascii_ws(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut space = false;
    for c in text.chars() {
        if c.is_whitespace() {
            space = true;
        } else {
            if space && !out.is_empty() {
                out.push(' ');
            }
            space = false;
            out.push(c);
        }
    }
    out
}

/// The last byte before `at` that is neither whitespace nor in a comment.
fn significant_before(source: &str, at: usize, comments: &[Comment]) -> Option<usize> {
    let bytes = source.as_bytes();
    let mut i = at;
    while i > 0 {
        let idx = comments.partition_point(|c| (c.span.end as usize) < i);
        if let Some(c) = comments.get(idx)
            && (c.span.start as usize) < i
            && i <= c.span.end as usize
        {
            i = c.span.start as usize;
            continue;
        }
        if !bytes[i - 1].is_ascii_whitespace() {
            return Some(i - 1);
        }
        i -= 1;
    }
    None
}

/// The first byte at or after `at` that is neither whitespace nor in a
/// comment.
fn significant_after(source: &str, at: usize, comments: &[Comment]) -> Option<usize> {
    let bytes = source.as_bytes();
    let mut i = at;
    while i < bytes.len() {
        let idx = comments.partition_point(|c| (c.span.end as usize) <= i);
        if let Some(c) = comments.get(idx)
            && (c.span.start as usize) <= i
        {
            i = c.span.end as usize;
            continue;
        }
        if !bytes[i].is_ascii_whitespace() {
            return Some(i);
        }
        i += 1;
    }
    None
}

/// The identifier or keyword that ends at byte `last`, inclusive.
fn word_ending_at(source: &str, last: usize) -> &str {
    let bytes = source.as_bytes();
    let mut start = last + 1;
    while start > 0 && (is_ident_byte(bytes[start - 1]) || bytes[start - 1] == b'$') {
        start -= 1;
    }
    &source[start..=last]
}

/// Whether a `(` written at `at` opens an expression of its own, whatever
/// the line breaks: what comes before it is an operator, an opening bracket,
/// a `;`, or a keyword that takes an expression. After anything else (a
/// name, a `)`, a `}`, a literal) it would be read as a call of it.
fn parenthesis_starts_an_expression(source: &str, at: usize, comments: &[Comment]) -> bool {
    let Some(last) = significant_before(source, at, comments) else {
        return true;
    };
    let bytes = source.as_bytes();
    match bytes[last] {
        b';' | b'{' | b'(' | b'[' | b',' | b'=' | b':' | b'?' | b'&' | b'|' => true,
        b'>' => last > 0 && bytes[last - 1] == b'=',
        b if is_ident_byte(b) => {
            let word = word_ending_at(source, last);
            // `step.return`, `step?.case` and `this.#do` are names, not
            // keywords: a `(` after them is a call.
            let named = last + 1 - word.len();
            let is_member = significant_before(source, named, comments)
                .is_some_and(|i| matches!(bytes[i], b'.' | b'#'));
            !is_member
                && matches!(
                    word,
                    "return"
                        | "await"
                        | "yield"
                        | "void"
                        | "throw"
                        | "case"
                        | "else"
                        | "do"
                        | "typeof"
                )
        }
        _ => false,
    }
}

/// Whether the statements around `start..end` stay two statements once it
/// is blank: the one before ends with `;` (or a block opens there), or what
/// follows cannot go on with the expression before it.
fn neighbours_stay_apart(source: &str, start: usize, end: usize, comments: &[Comment]) -> bool {
    let bytes = source.as_bytes();
    let closed_before =
        significant_before(source, start, comments).is_none_or(|i| matches!(bytes[i], b';' | b'{'));
    if closed_before {
        return true;
    }
    let Some(next) = significant_after(source, end, comments) else {
        return true;
    };
    match bytes[next] {
        b'}' | b';' | b'\'' | b'"' | b'@' => true,
        b if b.is_ascii_digit() => true,
        b if is_ident_byte(b) || b == b'$' => {
            let mut stop = next;
            while stop < bytes.len() && (is_ident_byte(bytes[stop]) || bytes[stop] == b'$') {
                stop += 1;
            }
            !matches!(
                &source[next..stop],
                "in" | "instanceof" | "as" | "satisfies"
            )
        }
        _ => false,
    }
}

/// First occurrence of ASCII byte `needle` in `source[range]` outside any
/// comment in `comments` (sorted, non-overlapping spans).
fn find_uncommented_byte(
    source: &str,
    range: Range<usize>,
    needle: u8,
    comments: &[Comment],
) -> Option<usize> {
    let bytes = source.as_bytes();
    let mut i = range.start;
    while i < range.end {
        let idx = comments.partition_point(|c| (c.span.end as usize) <= i);
        if let Some(c) = comments.get(idx)
            && (c.span.start as usize) <= i
        {
            i = c.span.end as usize;
            continue;
        }
        if bytes[i] == needle {
            return Some(i);
        }
        i += 1;
    }
    None
}

/// Replaces `source[start..end]` with spaces while preserving line breaks and
/// exact UTF-8 byte length.
fn blank_edit(source: &str, start: usize, end: usize) -> Edit {
    Edit {
        start,
        end,
        text: blank_text(&source[start..end]),
    }
}

fn blank_text(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        if c == '\n' || c == '\r' {
            out.push(c);
        } else {
            for _ in 0..c.len_utf8() {
                out.push(' ');
            }
        }
    }
    out
}

/// Collapses whitespace to single spaces on one line and truncates long quotes.
fn one_line_quote(text: &str, max_chars: usize) -> String {
    let collapsed = collapse_ascii_ws(text);
    if collapsed.chars().count() <= max_chars {
        return collapsed;
    }
    let mut cut: String = collapsed
        .chars()
        .take(max_chars.saturating_sub(3))
        .collect();
    cut.push_str("...");
    cut
}
