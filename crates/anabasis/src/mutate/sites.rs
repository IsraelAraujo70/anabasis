//! The mutation sites of a project: every place an operator applies, found
//! by syntax, `anabasis.toml`, and the schema (`docs/stryker.md`, "Mutation
//! operators").

use std::collections::{BTreeMap, BTreeSet};
use std::ops::Range;

use oxc_ast::AstKind;
use oxc_ast::ast::{
    ArrayExpression, ArrayExpressionElement, ArrowFunctionBody, ArrowFunctionExpression,
    BinaryOperator, BindingPattern, CallExpression, Class, ClassElement, Comment, Expression,
    ExpressionStatement, FormalParameters, FunctionBody, IfStatement, LogicalOperator,
    MethodDefinitionKind, ObjectExpression, ObjectPropertyKind, PropertyKey, Statement, TSType,
    TSTypeAnnotation, TSTypeName, TemplateLiteral, UnaryOperator, VariableDeclaration,
};
use oxc_semantic::{NodeId, SymbolId};
use oxc_span::GetSpan;

use super::{Edit, Mutant, Operator};
use crate::adapter::prisma::schema::ModelDef;
use crate::adapter::table::Effect;
use crate::extract::interp::strip_parens;
use crate::project::{Export, FileId, ImportName, Project, SourceFile};

/// Longest snippet quoted in [`Mutant::what`], in characters.
const MAX_QUOTE: usize = 80;

/// Every mutant of `project`, in the order of its files, then of the code;
/// no two with the same file and edits.
pub(super) fn find(project: &Project<'_>) -> Vec<Mutant> {
    let helpers = collect_advisory_helpers(project);
    let called_helpers = find_called_advisory_helpers(project, &helpers);
    let client_classes = collect_client_classes(project);
    let mut out = Vec::new();
    for (file_id, file) in project.files.iter().enumerate() {
        let mut found = find_in_file(
            project,
            file_id,
            file,
            &helpers,
            &called_helpers,
            &client_classes,
        );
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

/// Bindings in a file initialized directly from a count-returning bulk write
/// method (per the project's data-access table).
struct CountBindings {
    /// Whole result object (`const moved = await ...<bulk_write>(...)`).
    objects: BTreeSet<SymbolId>,
    /// Destructured result count (`const { <count> } = await ...<bulk_write>(...)`).
    counts: BTreeSet<SymbolId>,
}

/// A 1-statement helper `fn(tx, key)` that acquires `pg_advisory_xact_lock`.
struct AdvisoryHelper {
    /// Span start of the lock statement inside the helper.
    stmt_start: u32,
    kind: AdvisoryHelperKind,
    /// Whether the JS expression wrapped `key` in a static template prefix/suffix.
    js_prefixed: bool,
}

enum AdvisoryHelperKind {
    RawTemplate {
        /// Raw template method name from `[client.methods]` (`raw_template`).
        method: String,
        /// SQL text before `${...}`.
        sql_before: String,
        /// SQL text after `${...}`.
        sql_after: String,
    },
    RawText {
        /// Raw text method name from `[client.methods]` (`raw_text`).
        method: String,
        /// Original SQL string/template literal source including delimiters.
        sql_lit: String,
        /// Opening delimiter (`'`, `"`, or `` ` ``).
        sql_quote: char,
        /// Raw SQL text before `$1`.
        sql_before_p1: String,
        /// Raw SQL text after `$1`.
        sql_after_p1: String,
    },
}

fn find_in_file(
    project: &Project<'_>,
    file_id: FileId,
    file: &SourceFile<'_>,
    helpers: &BTreeMap<(FileId, SymbolId), AdvisoryHelper>,
    called_helpers: &BTreeSet<(FileId, u32)>,
    client_classes: &BTreeSet<String>,
) -> Vec<(u32, Mutant)> {
    let mut out = Vec::new();
    let count_bindings = collect_count_bindings(project, file);
    let status_info = SchemaStatusInfo::from_project(project);
    let nodes = file.semantic.nodes();
    for node in nodes.iter() {
        match node.kind() {
            AstKind::CallExpression(call) => {
                find_write_mutants(project, file, call, &mut out);
                if let Some(m) =
                    find_unwrap_transaction(project, file, node.id(), call, client_classes)
                {
                    out.push(m);
                }
                find_move_write_after_commit(project, file, node.id(), call, &mut out);
            }
            AstKind::ExpressionStatement(stmt) => {
                let parent = nodes.parent_node(node.id()).kind();
                if let Some(m) = find_drop_row_lock(project, file, stmt, parent) {
                    out.push(m);
                }
                if let Some(m) = find_change_lock_key_direct(
                    project,
                    file_id,
                    file,
                    stmt,
                    parent,
                    called_helpers,
                ) {
                    out.push(m);
                }
                if let Some(m) =
                    find_change_lock_key_helper_call(project, file_id, file, stmt, parent, helpers)
                {
                    out.push(m);
                }
            }
            AstKind::IfStatement(stmt) => {
                let parent = nodes.parent_node(node.id()).kind();
                if classify_count_test(file, &stmt.test, &count_bindings, project.data.count_key())
                    .is_none()
                    && let Some(m) =
                        find_drop_status_check(project, file_id, file, stmt, parent, &status_info)
                {
                    out.push(m);
                }
            }
            AstKind::BlockStatement(block) => {
                find_stmt_list_mutants(project, file, &block.body, &count_bindings, &mut out);
            }
            AstKind::FunctionBody(body) => {
                find_stmt_list_mutants(project, file, &body.statements, &count_bindings, &mut out);
            }
            AstKind::Program(prog) => {
                find_stmt_list_mutants(project, file, &prog.body, &count_bindings, &mut out);
            }
            AstKind::SwitchCase(case) => {
                find_stmt_list_mutants(project, file, &case.consequent, &count_bindings, &mut out);
            }
            AstKind::StaticBlock(block) => {
                find_stmt_list_mutants(project, file, &block.body, &count_bindings, &mut out);
            }
            _ => {}
        }
    }
    out
}

/// `drop-status-guard`, `relax-conditional-update`, and `widen-status-list` on
/// `x.<model>.<update_method>` calls described by the project's data-access table.
fn find_write_mutants(
    project: &Project<'_>,
    file: &SourceFile<'_>,
    call: &CallExpression<'_>,
    out: &mut Vec<(u32, Mutant)>,
) {
    let table = &project.data.table;
    let Expression::StaticMemberExpression(outer) = strip_parens(&call.callee) else {
        return;
    };
    let method = outer.property.name.as_str();
    let Some(model_method) = table.model.get(method) else {
        return;
    };
    if model_method.effect != Effect::Update {
        return;
    }
    let Expression::StaticMemberExpression(inner) = strip_parens(&outer.object) else {
        return;
    };
    let model_accessor = inner.property.name.as_str();
    let Some(model_idx) = project.data.model_accessor(&project.schema, model_accessor) else {
        return;
    };
    let model = &project.schema.models[model_idx];

    let Some(arg0) = call.arguments.first().and_then(|a| a.as_expression()) else {
        return;
    };
    let Expression::ObjectExpression(arg_obj) = strip_parens(arg0) else {
        return;
    };

    let data_key = table.args.data.as_str();
    let where_key = table.args.r#where.as_str();
    let mut has_data = false;
    let mut data_obj = None;
    let mut where_obj = None;
    for prop in &arg_obj.properties {
        let ObjectPropertyKind::ObjectProperty(p) = prop else {
            continue;
        };
        let PropertyKey::StaticIdentifier(id) = &p.key else {
            continue;
        };
        let key = id.name.as_str();
        if key == data_key {
            has_data = true;
            if !p.shorthand
                && let Expression::ObjectExpression(obj) = strip_parens(&p.value)
            {
                data_obj = Some(obj);
            }
        } else if key == where_key
            && !p.shorthand
            && let Expression::ObjectExpression(obj) = strip_parens(&p.value)
        {
            where_obj = Some(obj);
        }
    }
    let (true, Some(where_obj)) = (has_data, where_obj) else {
        return;
    };

    // `widen-status-list` works even when `status` is the only property of the
    // filter, because it adds an element to `status: { <in>: [...] }` rather
    // than removing the property.
    if let Some(m) = find_widen_status_list(
        project,
        file,
        model,
        model_accessor,
        method,
        where_obj,
        data_obj.map(|v| &**v),
    ) {
        out.push(m);
    }

    // A filter with a spread cannot be safely narrowed by syntax alone, and
    // removing the only property would leave an empty filter `{}`.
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
        if table.is_logical_filter_key(name) || model.field(name).is_none() {
            continue;
        }
        let operator = if name == "status" {
            Operator::DropStatusGuard
        } else if is_unique_field(model, name) {
            continue;
        } else {
            Operator::RelaxConditionalUpdate
        };

        // Methods with `unique_where = true` require a unique key in their
        // filter: only remove a property if an `@id` or `@unique` field of the
        // model remains.
        if model_method.unique_where {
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
                what: format!(
                    "removes `{quote}` from the `{where_key}` of {model_accessor}.{method}"
                ),
                edits,
            },
        ));
    }
}

/// `widen-status-list` on `status: { <in>: [...] }` in a write's filter.
fn find_widen_status_list(
    project: &Project<'_>,
    file: &SourceFile<'_>,
    model: &ModelDef,
    model_accessor: &str,
    method: &str,
    where_obj: &ObjectExpression<'_>,
    data_obj: Option<&ObjectExpression<'_>>,
) -> Option<(u32, Mutant)> {
    let table = &project.data.table;
    let status_field = model.field("status")?;
    let enum_def = project.schema.enum_def(&status_field.ty)?;
    let enum_values: Vec<&str> = enum_def.values.iter().map(|(v, _)| v.as_str()).collect();
    if enum_values.len() < 2 {
        return None;
    }

    let status_val = find_object_prop(where_obj, "status")?;
    let Expression::ObjectExpression(status_filter) = strip_parens(status_val) else {
        return None;
    };
    let in_key = table.filter.r#in.as_str();
    let in_val = find_object_prop(status_filter, in_key)?;
    let Expression::ArrayExpression(arr) = strip_parens(in_val) else {
        return None;
    };

    let (style, present) = parse_status_array(file.text, arr, &enum_values)?;
    let set_key = table.write.set.as_str();
    let target_status = data_obj
        .and_then(|d| find_object_prop(d, "status"))
        .and_then(|e| status_value_of(e, &enum_values, set_key));
    let terminals: &[String] = project
        .config
        .entities
        .get(&model.name)
        .map(|e| e.terminal.as_slice())
        .unwrap_or(&[]);

    let is_terminal = |v: &str| terminals.iter().any(|t| t == v);
    let add_value = target_status
        .filter(|to| !is_terminal(to) && !present.contains(to))
        .or_else(|| {
            terminals.iter().map(String::as_str).find(|t| {
                enum_values.contains(t) && Some(*t) != target_status && !present.contains(t)
            })
        })
        .or_else(|| {
            enum_values
                .iter()
                .copied()
                .find(|v| Some(*v) != target_status && !present.contains(v))
        })
        .or_else(|| enum_values.iter().copied().find(|v| !present.contains(v)))?;

    let new_elem = match style {
        StatusElemStyle::Quote(q) => format!("{q}{add_value}{q}"),
        StatusElemStyle::EnumMember(enum_ident) => format!("{enum_ident}.{add_value}"),
    };

    let last_end = arr.elements.last()?.span().end as usize;
    let arr_end = arr.span.end as usize;
    let close_bracket = arr_end.checked_sub(1)?;
    if file.text.as_bytes().get(close_bracket) != Some(&b']') {
        return None;
    }
    let edit = if let Some(comma) = find_uncommented_byte(
        file.text,
        last_end..close_bracket,
        b',',
        &file.program.comments,
    ) {
        Edit {
            start: comma + 1,
            end: comma + 1,
            text: format!(" {new_elem},"),
        }
    } else {
        Edit {
            start: last_end,
            end: last_end,
            text: format!(", {new_elem}"),
        }
    };

    Some((
        arr.span.start,
        Mutant {
            operator: Operator::WidenStatusList,
            at: project.loc_in(file, arr.span.start),
            what: format!("adds `{new_elem}` to `status.{in_key}` of {model_accessor}.{method}"),
            edits: vec![edit],
        },
    ))
}

#[derive(Clone, Copy)]
enum StatusElemStyle<'a> {
    Quote(char),
    EnumMember(&'a str),
}

fn parse_status_array<'a>(
    source: &str,
    arr: &'a ArrayExpression<'a>,
    enum_values: &[&str],
) -> Option<(StatusElemStyle<'a>, BTreeSet<&'a str>)> {
    if arr.elements.is_empty() {
        return None;
    }
    let mut style: Option<StatusElemStyle<'a>> = None;
    let mut present = BTreeSet::new();
    for elem in &arr.elements {
        if matches!(
            elem,
            ArrayExpressionElement::SpreadElement(_) | ArrayExpressionElement::Elision(_)
        ) {
            return None;
        }
        let expr = strip_parens(elem.as_expression()?);
        match expr {
            Expression::StringLiteral(s) => {
                let val = s.value.as_str()?;
                if !enum_values.contains(&val) {
                    return None;
                }
                let quote = match source.as_bytes().get(s.span.start as usize) {
                    Some(b'"') => '"',
                    _ => '\'',
                };
                match style {
                    None => style = Some(StatusElemStyle::Quote(quote)),
                    Some(StatusElemStyle::Quote(_)) => {}
                    Some(StatusElemStyle::EnumMember(_)) => return None,
                }
                present.insert(val);
            }
            Expression::StaticMemberExpression(m) => {
                let Expression::Identifier(id) = strip_parens(&m.object) else {
                    return None;
                };
                let val = m.property.name.as_str();
                if !enum_values.contains(&val) {
                    return None;
                }
                let enum_name = id.name.as_str();
                match style {
                    None => style = Some(StatusElemStyle::EnumMember(enum_name)),
                    Some(StatusElemStyle::EnumMember(prev)) if prev == enum_name => {}
                    _ => return None,
                }
                present.insert(val);
            }
            _ => return None,
        }
    }
    Some((style?, present))
}

fn status_value_of<'a>(
    expr: &'a Expression<'a>,
    enum_values: &[&str],
    set_key: &str,
) -> Option<&'a str> {
    fn plain<'a>(expr: &'a Expression<'a>, enum_values: &[&str]) -> Option<&'a str> {
        match strip_parens(expr) {
            Expression::StringLiteral(s) => s.value.as_str().filter(|v| enum_values.contains(v)),
            Expression::StaticMemberExpression(m)
                if matches!(strip_parens(&m.object), Expression::Identifier(_))
                    && enum_values.contains(&m.property.name.as_str()) =>
            {
                Some(m.property.name.as_str())
            }
            _ => None,
        }
    }
    match strip_parens(expr) {
        Expression::ObjectExpression(obj) => {
            let set_val = find_object_prop(obj, set_key)?;
            plain(set_val, enum_values)
        }
        other => plain(other, enum_values),
    }
}

/// `drop-row-lock` on a standalone `await x.<raw_template>\`...\`` or
/// `await x.<raw_text>('...', ...)` statement taking a row or advisory lock.
fn find_drop_row_lock(
    project: &Project<'_>,
    file: &SourceFile<'_>,
    stmt: &ExpressionStatement<'_>,
    parent: AstKind<'_>,
) -> Option<(u32, Mutant)> {
    if !is_statement_list_parent(parent) {
        return None;
    }
    let Expression::AwaitExpression(awaited) = strip_parens(&stmt.expression) else {
        return None;
    };
    let inner = match strip_parens(&awaited.argument) {
        Expression::TaggedTemplateExpression(tagged) => {
            let Expression::StaticMemberExpression(member) = strip_parens(&tagged.tag) else {
                return None;
            };
            if !project
                .data
                .is_raw_template_method(member.property.name.as_str())
            {
                return None;
            }
            if !is_lock_template(&tagged.quasi) {
                return None;
            }
            let tpl_span = tagged.quasi.span;
            file.text
                .get(tpl_span.start as usize + 1..tpl_span.end as usize - 1)
                .unwrap_or("")
        }
        Expression::CallExpression(call) if !call.optional => {
            let Expression::StaticMemberExpression(member) = strip_parens(&call.callee) else {
                return None;
            };
            if member.optional
                || !project
                    .data
                    .is_raw_text_method(member.property.name.as_str())
            {
                return None;
            }
            let lit = static_sql_arg(file.text, call.arguments.first())?;
            if !is_lock_sql(lit.sql) {
                return None;
            }
            lit.raw_inner
        }
        _ => return None,
    };
    // In code written without semicolons the statement may be all that
    // keeps its neighbours apart.
    let (start, end) = (stmt.span.start as usize, stmt.span.end as usize);
    if !neighbours_stay_apart(file.text, start, end, &file.program.comments) {
        return None;
    }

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

/// `unwrap-transaction` on a client transaction method (`[client.methods]`
/// `"transaction"`) and on configured/ambient wrappers in `[transactions] wrappers`.
fn find_unwrap_transaction(
    project: &Project<'_>,
    file: &SourceFile<'_>,
    node_id: NodeId,
    call: &CallExpression<'_>,
    client_classes: &BTreeSet<String>,
) -> Option<(u32, Mutant)> {
    if call.optional {
        return None;
    }
    if let Expression::StaticMemberExpression(member) = &call.callee
        && !member.optional
        && project
            .data
            .opens_transaction(member.property.name.as_str())
    {
        return unwrap_direct_tx(project, file, call, member.object.span());
    }
    if project.config.transactions.wrappers.is_empty() {
        return None;
    }
    let wrappers = &project.config.transactions.wrappers;
    if !matches_configured_wrapper(file, node_id, &call.callee, wrappers) {
        return None;
    }
    let receiver = match &call.callee {
        Expression::StaticMemberExpression(member) if !member.optional => Some(&member.object),
        _ => None,
    };

    // Form 1: ambient wrapper taking a 0-param callback as argument 0,
    // e.g. `this.transactions.runInTx(async () => { ... })`.
    if !project.config.transactions.ambient.is_empty()
        && matches!(call.arguments.len(), 1 | 2)
        && let Some(arg0) = call.arguments[0].as_expression()
        && let Some(params) = inline_callback_params(arg0)
        && params.items.is_empty()
        && params.rest.is_none()
    {
        return unwrap_callback_call(project, file, call, arg0, None, "without its transaction");
    }

    // Form 2: explicit-client wrapper `runTransaction(client, callback[, opts])`.
    if matches!(call.arguments.len(), 2 | 3)
        && let Some(arg0) = call.arguments[0].as_expression()
        && let Some(arg1) = call.arguments[1].as_expression()
        && is_simple_client_expr(file.text, arg0)
        && let Some(params) = inline_callback_params(arg1)
        && params.items.len() <= 1
        && params.rest.is_none()
    {
        let client_span = arg0.span();
        return unwrap_two_arg_wrapper(project, file, call, client_span, arg1);
    }

    // Form 3: member wrapper `client.runTransaction(callback[, opts])`.
    // Only unwrap by passing `receiver` as `tx` when `receiver` resolves to a
    // known database client class (otherwise `tx` would bind to a non-client
    // service wrapper and turn writes into unresolved/not-modeled calls).
    if let Some(obj) = receiver
        && matches!(call.arguments.len(), 1 | 2)
        && resolve_receiver_class(file, node_id, obj)
            .as_deref()
            .is_some_and(|cls| project.data.is_client_class(cls) || client_classes.contains(cls))
    {
        return unwrap_direct_tx(project, file, call, obj.span());
    }

    None
}

/// Every class in `project` that transitively extends a data-access client
/// class (such as `PrismaClient`).
fn collect_client_classes(project: &Project<'_>) -> BTreeSet<String> {
    let mut edges: Vec<(String, String)> = Vec::new();
    let mut clients = BTreeSet::new();
    for file in &project.files {
        for node in file.semantic.nodes().iter() {
            let AstKind::Class(cls) = node.kind() else {
                continue;
            };
            let Some(id) = &cls.id else {
                continue;
            };
            let name = id.name.as_str();
            if project.data.is_client_class(name) {
                clients.insert(name.to_owned());
            }
            if let Some(heritage) = &cls.heritage
                && let Expression::Identifier(sup) = strip_parens(&heritage.expression)
            {
                let sup_name = imported_or_local_name(file, sup);
                if project.data.is_client_class(&sup_name) {
                    clients.insert(name.to_owned());
                } else {
                    edges.push((name.to_owned(), sup_name));
                }
            }
        }
    }
    let mut changed = true;
    while changed {
        changed = false;
        for (child, parent) in &edges {
            if clients.contains(parent) && clients.insert(child.clone()) {
                changed = true;
            }
        }
    }
    clients
}

fn imported_or_local_name(
    file: &SourceFile<'_>,
    id: &oxc_ast::ast::IdentifierReference<'_>,
) -> String {
    if let Some(sym) = ident_symbol(file, id)
        && let Some(imp) = file.imports.get(&sym)
        && let ImportName::Named(orig) = &imp.name
    {
        return orig.clone();
    }
    id.name.as_str().to_owned()
}

fn type_annotation_class_name(file: &SourceFile<'_>, ty: &TSTypeAnnotation<'_>) -> Option<String> {
    let TSType::TSTypeReference(r) = &ty.type_annotation else {
        return None;
    };
    match &r.type_name {
        TSTypeName::IdentifierReference(id) => Some(imported_or_local_name(file, id)),
        TSTypeName::QualifiedName(q) => Some(q.right.name.as_str().to_owned()),
        TSTypeName::ThisExpression(_) => None,
    }
}

fn new_expr_class_name(file: &SourceFile<'_>, expr: &Expression<'_>) -> Option<String> {
    let Expression::NewExpression(n) = strip_parens(expr) else {
        return None;
    };
    let Expression::Identifier(id) = strip_parens(&n.callee) else {
        return None;
    };
    Some(imported_or_local_name(file, id))
}

fn enclosing_class<'a>(file: &'a SourceFile<'a>, node_id: NodeId) -> Option<&'a Class<'a>> {
    for anc in file.semantic.nodes().ancestor_ids(node_id) {
        if let AstKind::Class(cls) = file.semantic.nodes().kind(anc) {
            return Some(cls);
        }
    }
    None
}

fn resolve_receiver_class(
    file: &SourceFile<'_>,
    node_id: NodeId,
    expr: &Expression<'_>,
) -> Option<String> {
    match strip_parens(expr) {
        Expression::ThisExpression(_) => enclosing_class(file, node_id)?
            .id
            .as_ref()
            .map(|id| id.name.as_str().to_owned()),
        Expression::StaticMemberExpression(m)
            if !m.optional && matches!(strip_parens(&m.object), Expression::ThisExpression(_)) =>
        {
            let cls = enclosing_class(file, node_id)?;
            let key = m.property.name.as_str();
            for el in &cls.body.body {
                match el {
                    ClassElement::PropertyDefinition(prop)
                        if !prop.r#static && prop.key.is_specific_static_name(key) =>
                    {
                        if let Some(ty) = &prop.type_annotation
                            && let Some(name) = type_annotation_class_name(file, ty)
                        {
                            return Some(name);
                        }
                        if let Some(init) = &prop.value
                            && let Some(name) = new_expr_class_name(file, init)
                        {
                            return Some(name);
                        }
                    }
                    ClassElement::MethodDefinition(ctor)
                        if ctor.kind == MethodDefinitionKind::Constructor =>
                    {
                        for param in &ctor.value.params.items {
                            let is_prop = param.accessibility.is_some() || param.readonly;
                            let named = param
                                .pattern
                                .get_binding_identifier()
                                .is_some_and(|id| id.name == key);
                            if is_prop
                                && named
                                && let Some(ty) = param.type_annotation.as_deref()
                                && let Some(name) = type_annotation_class_name(file, ty)
                            {
                                return Some(name);
                            }
                        }
                    }
                    _ => {}
                }
            }
            None
        }
        Expression::Identifier(id) => {
            let sym = ident_symbol(file, id)?;
            if let Some(imp) = file.imports.get(&sym)
                && let ImportName::Named(orig) = &imp.name
            {
                return Some(orig.clone());
            }
            let decl_id = file.semantic.scoping().symbol_declaration(sym);
            match file.semantic.nodes().kind(decl_id) {
                AstKind::Class(cls) => cls.id.as_ref().map(|i| i.name.as_str().to_owned()),
                AstKind::FormalParameter(param) => param
                    .type_annotation
                    .as_deref()
                    .and_then(|ty| type_annotation_class_name(file, ty)),
                AstKind::VariableDeclarator(decl) => decl
                    .type_annotation
                    .as_deref()
                    .and_then(|ty| type_annotation_class_name(file, ty))
                    .or_else(|| {
                        decl.init
                            .as_ref()
                            .and_then(|init| new_expr_class_name(file, init))
                    }),
                _ => None,
            }
        }
        _ => None,
    }
}

/// Matches `call.callee` against `[transactions] wrappers` with the same
/// qualifier semantics as `extract/interp/ambient.rs`: an unqualified entry
/// matches any `*.<name>` or `<name>`, while a qualified `Class.method` entry
/// only matches receivers resolving to `Class`.
fn matches_configured_wrapper(
    file: &SourceFile<'_>,
    node_id: NodeId,
    callee: &Expression<'_>,
    wrappers: &[String],
) -> bool {
    match callee {
        Expression::Identifier(id) => wrappers.iter().any(|w| w == id.name.as_str()),
        Expression::StaticMemberExpression(member) if !member.optional => {
            let prop = member.property.name.as_str();
            if wrappers.iter().any(|w| !w.contains('.') && w == prop) {
                return true;
            }
            let has_qualified = wrappers
                .iter()
                .any(|w| w.rsplit_once('.').is_some_and(|(_, m)| m == prop));
            if !has_qualified {
                return false;
            }
            let Some(recv_class) = resolve_receiver_class(file, node_id, &member.object) else {
                return false;
            };
            wrappers.iter().any(|w| {
                w.rsplit_once('.')
                    .is_some_and(|(cls, m)| cls == recv_class && m == prop)
            })
        }
        _ => false,
    }
}

fn unwrap_direct_tx(
    project: &Project<'_>,
    file: &SourceFile<'_>,
    call: &CallExpression<'_>,
    client_span: oxc_span::Span,
) -> Option<(u32, Mutant)> {
    if !matches!(call.arguments.len(), 1 | 2) {
        return None;
    }
    let arg0 = call.arguments[0].as_expression()?;
    let params = inline_callback_params(arg0)?;
    if params.items.len() > 1 || params.rest.is_some() {
        return None;
    }
    let client = &file.text[client_span.start as usize..client_span.end as usize];
    unwrap_callback_call(
        project,
        file,
        call,
        arg0,
        Some(client),
        "on the plain client",
    )
}

fn unwrap_callback_call(
    project: &Project<'_>,
    file: &SourceFile<'_>,
    call: &CallExpression<'_>,
    callback: &Expression<'_>,
    client: Option<&str>,
    what_suffix: &str,
) -> Option<(u32, Mutant)> {
    let callee_span = call.callee.span();
    let callee_start = callee_span.start as usize;
    let after_callee = call
        .type_arguments
        .as_ref()
        .map_or(callee_span.end, |t| t.span.end) as usize;
    let cb_span = callback.span();
    let open_paren = find_uncommented_byte(
        file.text,
        after_callee..cb_span.start as usize,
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
    let callback_end = cb_span.end as usize;
    if callback_end > close_paren {
        return None;
    }

    let callee_text = &file.text[callee_start..callee_span.end as usize];
    let invoke = client.unwrap_or("");
    let tail = format!(
        "{})({invoke})",
        blank_text(&file.text[callback_end..close_paren])
    );
    Some((
        callee_span.start,
        Mutant {
            operator: Operator::UnwrapTransaction,
            at: project.loc_in(file, callee_span.start),
            what: format!(
                "runs the callback of {} {what_suffix}",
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

fn unwrap_two_arg_wrapper(
    project: &Project<'_>,
    file: &SourceFile<'_>,
    call: &CallExpression<'_>,
    client_span: oxc_span::Span,
    callback: &Expression<'_>,
) -> Option<(u32, Mutant)> {
    let callee_span = call.callee.span();
    let callee_start = callee_span.start as usize;
    let cb_span = callback.span();
    let comma = find_uncommented_byte(
        file.text,
        client_span.end as usize..cb_span.start as usize,
        b',',
        &file.program.comments,
    )?;
    let prefix = &file.text[callee_start..=comma];
    if prefix.contains('\n') || prefix.contains('\r') {
        return None;
    }
    if !parenthesis_starts_an_expression(file.text, callee_start, &file.program.comments) {
        return None;
    }

    let call_end = call.span.end as usize;
    let close_paren = call_end.checked_sub(1)?;
    if file.text.as_bytes().get(close_paren) != Some(&b')') {
        return None;
    }
    let callback_end = cb_span.end as usize;
    if callback_end > close_paren {
        return None;
    }

    let client = &file.text[client_span.start as usize..client_span.end as usize];
    let callee_text = &file.text[callee_start..callee_span.end as usize];
    let head = format!("{}(", blank_text(&file.text[callee_start..comma]));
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
                Edit {
                    start: callee_start,
                    end: comma + 1,
                    text: head,
                },
                Edit {
                    start: callback_end,
                    end: call_end,
                    text: tail,
                },
            ],
        },
    ))
}

fn inline_callback_params<'a>(expr: &'a Expression<'a>) -> Option<&'a FormalParameters<'a>> {
    match strip_parens(expr) {
        Expression::ArrowFunctionExpression(arrow) => Some(&arrow.params),
        Expression::FunctionExpression(func) => Some(&func.params),
        _ => None,
    }
}

fn is_simple_client_expr(source: &str, expr: &Expression<'_>) -> bool {
    let span = expr.span();
    let text = &source[span.start as usize..span.end as usize];
    if text.contains('\n') || text.contains('\r') {
        return false;
    }
    fn chain_ok(expr: &Expression<'_>) -> bool {
        match strip_parens(expr) {
            Expression::Identifier(_) | Expression::ThisExpression(_) => true,
            Expression::StaticMemberExpression(m) if !m.optional => chain_ok(&m.object),
            _ => false,
        }
    }
    chain_ok(expr)
}

/// Status enum values declared across models in the project schema.
struct SchemaStatusInfo {
    has_status_enum: bool,
    enum_values: BTreeSet<String>,
}

impl SchemaStatusInfo {
    fn from_project(project: &Project<'_>) -> Self {
        let mut enum_values = BTreeSet::new();
        let mut has_status_enum = false;
        for model in &project.schema.models {
            if let Some(field) = model.field("status")
                && let Some(edef) = project.schema.enum_def(&field.ty)
            {
                has_status_enum = true;
                for (val, _) in &edef.values {
                    enum_values.insert(val.clone());
                }
            }
        }
        Self {
            has_status_enum,
            enum_values,
        }
    }
}

/// `drop-status-check` on an `if` that tests a row's `.status` and throws or
/// returns early.
fn find_drop_status_check(
    project: &Project<'_>,
    file_id: FileId,
    file: &SourceFile<'_>,
    stmt: &IfStatement<'_>,
    parent: AstKind<'_>,
    status_info: &SchemaStatusInfo,
) -> Option<(u32, Mutant)> {
    if !status_info.has_status_enum
        || stmt.alternate.is_some()
        || !is_statement_list_parent(parent)
        || !is_pure_early_exit(&stmt.consequent)
    {
        return None;
    }

    let test = strip_parens(&stmt.test);

    // Case 1: entire condition is a pure status test (e.g.
    // `order.status !== OrderStatus.PAID`,
    // `order.status !== PENDING && order.status !== PAID`,
    // `!isPaid(order)`, `!PREDECESSORS[to].includes(current.status)`).
    if is_pure_status_expr(project, file_id, test, status_info, 0) {
        let (start, end) = (stmt.span.start as usize, stmt.span.end as usize);
        if !neighbours_stay_apart(file.text, start, end, &file.program.comments) {
            return None;
        }
        let test_span = stmt.test.span();
        let test_text = &file.text[test_span.start as usize..test_span.end as usize];
        return Some((
            stmt.span.start,
            Mutant {
                operator: Operator::DropStatusCheck,
                at: project.loc_in(file, stmt.span.start),
                what: format!(
                    "removes status check `if ({})`",
                    one_line_quote(test_text, MAX_QUOTE)
                ),
                edits: vec![blank_edit(file.text, start, end)],
            },
        ));
    }

    // Case 2: a `||` chain mixing a status arm with other guards (e.g.
    // `account.status !== LOCKED || !account.lockedUntil || ...`). Drop only
    // the status arm and its `||` so sibling guards and TypeScript
    // null-narrowing stay intact.
    if let Expression::LogicalExpression(log) = test
        && log.operator == LogicalOperator::Or
    {
        let mut arms = Vec::new();
        collect_or_arms(test, &mut arms);
        let status_indices: Vec<usize> = arms
            .iter()
            .enumerate()
            .filter(|(_, arm)| is_pure_status_expr(project, file_id, arm, status_info, 0))
            .map(|(i, _)| i)
            .collect();
        if status_indices.len() == 1 && arms.len() >= 2 {
            let idx = status_indices[0];
            let arm = arms[idx];
            let arm_span = arm.span();
            let (edit_start, edit_end) = if idx + 1 < arms.len() {
                let next_start = arms[idx + 1].span().start as usize;
                let op = find_uncommented_pair(
                    file.text,
                    arm_span.end as usize..next_start,
                    b'|',
                    b'|',
                    &file.program.comments,
                )?;
                (arm_span.start as usize, op + 2)
            } else {
                let prev_end = arms[idx - 1].span().end as usize;
                let op = find_uncommented_pair(
                    file.text,
                    prev_end..arm_span.start as usize,
                    b'|',
                    b'|',
                    &file.program.comments,
                )?;
                (op, arm_span.end as usize)
            };
            let arm_text = &file.text[arm_span.start as usize..arm_span.end as usize];
            return Some((
                arm_span.start,
                Mutant {
                    operator: Operator::DropStatusCheck,
                    at: project.loc_in(file, arm_span.start),
                    what: format!(
                        "removes status check `{}` from `if`",
                        one_line_quote(arm_text, MAX_QUOTE)
                    ),
                    edits: vec![blank_edit(file.text, edit_start, edit_end)],
                },
            ));
        }
    }

    None
}

fn collect_or_arms<'a>(expr: &'a Expression<'a>, out: &mut Vec<&'a Expression<'a>>) {
    // Do not strip parentheses here: keeping `ParenthesizedExpression` spans
    // intact ensures blanking an arm + `||` never leaves a dangling `(` or `)`.
    if let Expression::LogicalExpression(log) = expr
        && log.operator == LogicalOperator::Or
    {
        collect_or_arms(&log.left, out);
        collect_or_arms(&log.right, out);
    } else {
        out.push(expr);
    }
}

/// Whether `expr` is made purely of row `.status` tests (directly, through
/// `&&`/`||`/`!`, `.includes(x.status)`, or a 1-hop pure status predicate
/// helper like `isPaid(order)`).
fn is_pure_status_expr(
    project: &Project<'_>,
    file_id: FileId,
    expr: &Expression<'_>,
    status_info: &SchemaStatusInfo,
    depth: u8,
) -> bool {
    match strip_parens(expr) {
        Expression::LogicalExpression(log) => {
            matches!(log.operator, LogicalOperator::And | LogicalOperator::Or)
                && is_pure_status_expr(project, file_id, &log.left, status_info, depth)
                && is_pure_status_expr(project, file_id, &log.right, status_info, depth)
        }
        Expression::UnaryExpression(u) if u.operator == UnaryOperator::LogicalNot => {
            is_pure_status_expr(project, file_id, &u.argument, status_info, depth)
        }
        Expression::BinaryExpression(bin)
            if matches!(
                bin.operator,
                BinaryOperator::StrictEquality
                    | BinaryOperator::StrictInequality
                    | BinaryOperator::Equality
                    | BinaryOperator::Inequality
            ) =>
        {
            (is_entity_status_access(&bin.left) && is_status_rhs(&bin.right, status_info))
                || (is_entity_status_access(&bin.right) && is_status_rhs(&bin.left, status_info))
        }
        Expression::CallExpression(call) if !call.optional => {
            // `ALLOWED.includes(row.status)` or `ALLOWED.has(row.status)`.
            if let Expression::StaticMemberExpression(m) = strip_parens(&call.callee)
                && matches!(m.property.name.as_str(), "includes" | "has")
                && call.arguments.len() == 1
                && let Some(arg0) = call.arguments[0].as_expression()
                && is_entity_status_access(arg0)
            {
                return true;
            }
            // 1-hop pure status predicate helper such as `isPaid(order)`.
            if depth == 0
                && let Expression::Identifier(id) = strip_parens(&call.callee)
                && let Some((target_file, target_sym)) = resolve_symbol(project, file_id, id)
                && let Some(ret_expr) =
                    single_return_expr_of_symbol(&project.files[target_file], target_sym)
            {
                return is_pure_status_expr(project, target_file, ret_expr, status_info, depth + 1);
            }
            false
        }
        _ => false,
    }
}

fn is_entity_status_access(expr: &Expression<'_>) -> bool {
    let Expression::StaticMemberExpression(m) = strip_parens(expr) else {
        return false;
    };
    if m.optional || m.property.name != "status" {
        return false;
    }
    // Exclude HTTP/network response status checks such as `response.status`.
    if let Expression::Identifier(id) = strip_parens(&m.object) {
        let name = id.name.as_str();
        if matches!(
            name,
            "res" | "response" | "resp" | "req" | "request" | "err" | "error" | "http"
        ) {
            return false;
        }
    }
    true
}

fn is_status_rhs(expr: &Expression<'_>, status_info: &SchemaStatusInfo) -> bool {
    match strip_parens(expr) {
        // Never treat HTTP numeric status codes (`response.status !== 200`) or
        // null/boolean checks as entity status tests.
        Expression::NumericLiteral(_)
        | Expression::NullLiteral(_)
        | Expression::BooleanLiteral(_) => false,
        Expression::StringLiteral(s) => s
            .value
            .as_str()
            .is_some_and(|v| status_info.enum_values.contains(v)),
        Expression::StaticMemberExpression(m) => {
            if matches!(strip_parens(&m.object), Expression::Identifier(_))
                && status_info.enum_values.contains(m.property.name.as_str())
            {
                return true;
            }
            m.property.name == "status"
        }
        Expression::Identifier(id) => id.name != "undefined",
        _ => false,
    }
}

/// Collects every local binding initialized directly from a count-returning
/// bulk model write (`[model]` `create_many`, or non-throwing non-unique `update`).
fn collect_count_bindings(project: &Project<'_>, file: &SourceFile<'_>) -> CountBindings {
    let count_key = project.data.count_key();
    let mut objects = BTreeSet::new();
    let mut counts = BTreeSet::new();
    for node in file.semantic.nodes().iter() {
        let AstKind::VariableDeclarator(decl) = node.kind() else {
            continue;
        };
        let Some(init) = &decl.init else {
            continue;
        };
        if !is_count_returning_db_call(project, init) {
            continue;
        }
        match &decl.id {
            BindingPattern::BindingIdentifier(id) => {
                if let Some(sym) = id.symbol_id.get() {
                    objects.insert(sym);
                }
            }
            BindingPattern::ObjectPattern(obj) => {
                for prop in &obj.properties {
                    if let PropertyKey::StaticIdentifier(key) = &prop.key
                        && key.name == count_key
                        && let BindingPattern::BindingIdentifier(val) = &prop.value
                        && let Some(sym) = val.symbol_id.get()
                    {
                        counts.insert(sym);
                    }
                }
            }
            _ => {}
        }
    }
    CountBindings { objects, counts }
}

fn is_count_returning_db_call(project: &Project<'_>, expr: &Expression<'_>) -> bool {
    let inner = match strip_parens(expr) {
        Expression::AwaitExpression(a) => strip_parens(&a.argument),
        other => other,
    };
    let Expression::CallExpression(call) = inner else {
        return false;
    };
    let Expression::StaticMemberExpression(outer) = strip_parens(&call.callee) else {
        return false;
    };
    if !project
        .data
        .table
        .is_count_returning_method(outer.property.name.as_str())
    {
        return false;
    }
    let Expression::StaticMemberExpression(model_mem) = strip_parens(&outer.object) else {
        return false;
    };
    let accessor = model_mem.property.name.as_str();
    project
        .data
        .model_accessor(&project.schema, accessor)
        .is_some()
}

/// Statement-list operators: `drop-count-check` (which inspects whether a
/// zero-count bail-out actually guards later work) and
/// `drop-idempotency-marker` (adjacent `create_many` + count check pairs).
fn find_stmt_list_mutants(
    project: &Project<'_>,
    file: &SourceFile<'_>,
    stmts: &[Statement<'_>],
    bindings: &CountBindings,
    out: &mut Vec<(u32, Mutant)>,
) {
    for (i, stmt) in stmts.iter().enumerate() {
        if let Statement::IfStatement(if_stmt) = stmt
            && let Some(m) = find_drop_count_check(
                project,
                file,
                if_stmt,
                &stmts[..i],
                &stmts[i + 1..],
                bindings,
            )
        {
            out.push(m);
        }
    }
    find_drop_idempotency_marker_in_stmts(project, file, stmts, out);
}

/// `drop-count-check` on `if (x.count === 0) throw/return` (when it guards
/// subsequent work in the same block, or throws to roll back an earlier write),
/// or positive `if (x.count === 1 / > 0) { ... }`.
fn find_drop_count_check(
    project: &Project<'_>,
    file: &SourceFile<'_>,
    stmt: &IfStatement<'_>,
    before: &[Statement<'_>],
    after: &[Statement<'_>],
    bindings: &CountBindings,
) -> Option<(u32, Mutant)> {
    if stmt.alternate.is_some() {
        return None;
    }
    let count_key = project.data.count_key();
    let (kind, count_sym) = classify_count_test_with_sym(file, &stmt.test, bindings, count_key)?;
    let stmt_start = stmt.span.start as usize;
    let stmt_end = stmt.span.end as usize;
    let test_span = stmt.test.span();
    let test_text = &file.text[test_span.start as usize..test_span.end as usize];

    match kind {
        CountTestKind::Zero => {
            let guards_work = has_guarded_work(project, after)
                || (is_throw_exit(&stmt.consequent) && has_prior_write(project, before, count_sym));
            if !guards_work
                || !is_pure_early_exit(&stmt.consequent)
                || !neighbours_stay_apart(file.text, stmt_start, stmt_end, &file.program.comments)
            {
                return None;
            }
            Some((
                stmt.span.start,
                Mutant {
                    operator: Operator::DropCountCheck,
                    at: project.loc_in(file, stmt.span.start),
                    what: format!(
                        "removes count check `if ({})`",
                        one_line_quote(test_text, MAX_QUOTE)
                    ),
                    edits: vec![blank_edit(file.text, stmt_start, stmt_end)],
                },
            ))
        }
        CountTestKind::Positive => {
            let Statement::BlockStatement(block) = &stmt.consequent else {
                return None;
            };
            if block.body.is_empty() {
                return None;
            }
            Some((
                stmt.span.start,
                Mutant {
                    operator: Operator::DropCountCheck,
                    at: project.loc_in(file, stmt.span.start),
                    what: format!(
                        "removes count guard `if ({})`",
                        one_line_quote(test_text, MAX_QUOTE)
                    ),
                    edits: vec![blank_edit(file.text, stmt_start, block.span.start as usize)],
                },
            ))
        }
    }
}

/// Whether `after` contains work that a zero-count bail-out guards:
/// anything other than an empty tail, a pure `return`, or a trailing
/// read-only model lookup (per the project's data-access table).
fn has_guarded_work(project: &Project<'_>, after: &[Statement<'_>]) -> bool {
    after.iter().any(|stmt| match stmt {
        Statement::ReturnStatement(ret) => ret
            .argument
            .as_ref()
            .is_some_and(|e| expr_has_call_or_await(e) && !is_readonly_find_expr(project, e)),
        Statement::VariableDeclaration(vd) => vd.declarations.iter().any(|d| {
            d.init
                .as_ref()
                .is_some_and(|e| expr_has_call_or_await(e) && !is_readonly_find_expr(project, e))
        }),
        Statement::EmptyStatement(_) => false,
        _ => true,
    })
}

fn is_readonly_find_expr(project: &Project<'_>, expr: &Expression<'_>) -> bool {
    let inner = match strip_parens(expr) {
        Expression::AwaitExpression(a) => strip_parens(&a.argument),
        other => other,
    };
    let Expression::CallExpression(call) = inner else {
        return false;
    };
    project
        .data
        .model_call_effect(&project.schema, call)
        .is_some_and(Effect::reads)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum CountTestKind {
    Zero,
    Positive,
}

fn is_throw_exit(stmt: &Statement<'_>) -> bool {
    let inner = match stmt {
        Statement::BlockStatement(b) if b.body.len() == 1 => &b.body[0],
        Statement::BlockStatement(_) => return false,
        other => other,
    };
    matches!(inner, Statement::ThrowStatement(t) if !expr_has_await(&t.argument))
}

/// Whether `before` has a write statement before the `VariableDeclaration`
/// defining `count_sym`, so throwing on zero count rolls back prior work.
fn has_prior_write(project: &Project<'_>, before: &[Statement<'_>], count_sym: SymbolId) -> bool {
    before.iter().any(|stmt| {
        if let Statement::VariableDeclaration(vd) = stmt
            && vd.declarations.iter().any(|d| match &d.id {
                BindingPattern::BindingIdentifier(id) => id.symbol_id.get() == Some(count_sym),
                BindingPattern::ObjectPattern(obj) => obj.properties.iter().any(|p| {
                    matches!(
                        &p.value,
                        BindingPattern::BindingIdentifier(id) if id.symbol_id.get() == Some(count_sym)
                    )
                }),
                _ => false,
            })
        {
            return false;
        }
        stmt_has_db_write(project, stmt)
    })
}

fn stmt_has_db_write(project: &Project<'_>, stmt: &Statement<'_>) -> bool {
    let expr = match stmt {
        Statement::ExpressionStatement(e) => &e.expression,
        Statement::VariableDeclaration(vd) => {
            return vd
                .declarations
                .iter()
                .filter_map(|d| d.init.as_ref())
                .any(|e| expr_is_db_write(project, e));
        }
        _ => return false,
    };
    expr_is_db_write(project, expr)
}

fn expr_is_db_write(project: &Project<'_>, expr: &Expression<'_>) -> bool {
    let inner = match strip_parens(expr) {
        Expression::AwaitExpression(a) => strip_parens(&a.argument),
        other => other,
    };
    let Expression::CallExpression(call) = inner else {
        return false;
    };
    project
        .data
        .model_call_effect(&project.schema, call)
        .is_some_and(|e| !e.reads())
}

fn classify_count_test(
    file: &SourceFile<'_>,
    expr: &Expression<'_>,
    bindings: &CountBindings,
    count_key: &str,
) -> Option<CountTestKind> {
    classify_count_test_with_sym(file, expr, bindings, count_key).map(|(k, _)| k)
}

fn classify_count_test_with_sym(
    file: &SourceFile<'_>,
    expr: &Expression<'_>,
    bindings: &CountBindings,
    count_key: &str,
) -> Option<(CountTestKind, SymbolId)> {
    let expr = strip_parens(expr);
    if let Some(sym) = count_expr_symbol(file, expr, bindings, count_key) {
        return Some((CountTestKind::Positive, sym));
    }
    if let Expression::UnaryExpression(u) = expr
        && u.operator == UnaryOperator::LogicalNot
        && let Some(sym) = count_expr_symbol(file, &u.argument, bindings, count_key)
    {
        return Some((CountTestKind::Zero, sym));
    }
    let Expression::BinaryExpression(bin) = expr else {
        return None;
    };
    let (op, num, sym) = if let Some(sym) = count_expr_symbol(file, &bin.left, bindings, count_key)
    {
        (bin.operator, numeric_literal(&bin.right)?, sym)
    } else {
        let sym = count_expr_symbol(file, &bin.right, bindings, count_key)?;
        (
            flip_comparison(bin.operator)?,
            numeric_literal(&bin.left)?,
            sym,
        )
    };
    let kind = match (op, num) {
        (BinaryOperator::StrictEquality | BinaryOperator::Equality, 0)
        | (BinaryOperator::LessThan, 1)
        | (BinaryOperator::LessEqualThan, 0) => CountTestKind::Zero,
        (BinaryOperator::StrictEquality | BinaryOperator::Equality, 1)
        | (BinaryOperator::StrictInequality | BinaryOperator::Inequality, 0)
        | (BinaryOperator::GreaterThan, 0)
        | (BinaryOperator::GreaterEqualThan, 1) => CountTestKind::Positive,
        _ => return None,
    };
    Some((kind, sym))
}

fn count_expr_symbol(
    file: &SourceFile<'_>,
    expr: &Expression<'_>,
    bindings: &CountBindings,
    count_key: &str,
) -> Option<SymbolId> {
    match strip_parens(expr) {
        Expression::StaticMemberExpression(m) if !m.optional && m.property.name == count_key => {
            let Expression::Identifier(id) = strip_parens(&m.object) else {
                return None;
            };
            ident_symbol(file, id).filter(|s| bindings.objects.contains(s))
        }
        Expression::Identifier(id) => {
            ident_symbol(file, id).filter(|s| bindings.counts.contains(s))
        }
        _ => None,
    }
}

fn numeric_literal(expr: &Expression<'_>) -> Option<i64> {
    let Expression::NumericLiteral(n) = strip_parens(expr) else {
        return None;
    };
    if n.value.fract() == 0.0 && n.value >= 0.0 && n.value <= 1.0 {
        Some(n.value as i64)
    } else {
        None
    }
}

fn flip_comparison(op: BinaryOperator) -> Option<BinaryOperator> {
    Some(match op {
        BinaryOperator::StrictEquality => BinaryOperator::StrictEquality,
        BinaryOperator::StrictInequality => BinaryOperator::StrictInequality,
        BinaryOperator::Equality => BinaryOperator::Equality,
        BinaryOperator::Inequality => BinaryOperator::Inequality,
        BinaryOperator::LessThan => BinaryOperator::GreaterThan,
        BinaryOperator::LessEqualThan => BinaryOperator::GreaterEqualThan,
        BinaryOperator::GreaterThan => BinaryOperator::LessThan,
        BinaryOperator::GreaterEqualThan => BinaryOperator::LessEqualThan,
        _ => return None,
    })
}

/// Collects 1-statement advisory-lock helper functions across the project.
fn collect_advisory_helpers(project: &Project<'_>) -> BTreeMap<(FileId, SymbolId), AdvisoryHelper> {
    let mut helpers = BTreeMap::new();
    for (file_id, file) in project.files.iter().enumerate() {
        for node in file.semantic.nodes().iter() {
            match node.kind() {
                AstKind::Function(f) => {
                    if let Some(id) = &f.id
                        && let Some(sym) = id.symbol_id.get()
                        && let Some(body) = &f.body
                        && let Some(h) = parse_advisory_helper(project, file, &f.params, body)
                    {
                        helpers.insert((file_id, sym), h);
                    }
                }
                AstKind::VariableDeclarator(d) => {
                    if let BindingPattern::BindingIdentifier(id) = &d.id
                        && let Some(sym) = id.symbol_id.get()
                        && let Some(init) = &d.init
                        && let Expression::ArrowFunctionExpression(arrow) = strip_parens(init)
                        && let ArrowFunctionBody::FunctionBody(body) = &arrow.body
                        && let Some(h) = parse_advisory_helper(project, file, &arrow.params, body)
                    {
                        helpers.insert((file_id, sym), h);
                    }
                }
                _ => {}
            }
        }
    }
    helpers
}

fn parse_advisory_helper(
    project: &Project<'_>,
    file: &SourceFile<'_>,
    params: &FormalParameters<'_>,
    body: &FunctionBody<'_>,
) -> Option<AdvisoryHelper> {
    if params.items.len() != 2 || params.rest.is_some() || body.statements.len() != 1 {
        return None;
    }
    let BindingPattern::BindingIdentifier(tx_id) = &params.items[0].pattern else {
        return None;
    };
    let BindingPattern::BindingIdentifier(key_id) = &params.items[1].pattern else {
        return None;
    };
    let tx_sym = tx_id.symbol_id.get()?;
    let key_sym = key_id.symbol_id.get()?;

    let Statement::ExpressionStatement(stmt) = &body.statements[0] else {
        return None;
    };
    let Expression::AwaitExpression(awaited) = strip_parens(&stmt.expression) else {
        return None;
    };
    match strip_parens(&awaited.argument) {
        Expression::TaggedTemplateExpression(tagged) => {
            let Expression::StaticMemberExpression(member) = strip_parens(&tagged.tag) else {
                return None;
            };
            let method = member.property.name.as_str();
            if !project.data.is_raw_template_method(method) {
                return None;
            }
            let Expression::Identifier(obj) = strip_parens(&member.object) else {
                return None;
            };
            if ident_symbol(file, obj) != Some(tx_sym) {
                return None;
            }
            if !is_advisory_lock_template(&tagged.quasi) || tagged.quasi.expressions.len() != 1 {
                return None;
            }
            let js_prefixed =
                advisory_key_is_prefixed(file, &tagged.quasi.expressions[0], key_sym)?;
            Some(AdvisoryHelper {
                stmt_start: stmt.span.start,
                kind: AdvisoryHelperKind::RawTemplate {
                    method: method.to_owned(),
                    sql_before: tagged.quasi.quasis[0].value.raw.as_str().to_owned(),
                    sql_after: tagged.quasi.quasis[1].value.raw.as_str().to_owned(),
                },
                js_prefixed,
            })
        }
        Expression::CallExpression(call) if !call.optional && call.arguments.len() == 2 => {
            let Expression::StaticMemberExpression(member) = strip_parens(&call.callee) else {
                return None;
            };
            let method = member.property.name.as_str();
            if member.optional || !project.data.is_raw_text_method(method) {
                return None;
            }
            let Expression::Identifier(obj) = strip_parens(&member.object) else {
                return None;
            };
            if ident_symbol(file, obj) != Some(tx_sym) {
                return None;
            }
            let lit = static_sql_arg(file.text, call.arguments.first())?;
            if !is_advisory_lock_sql(lit.sql) {
                return None;
            }
            let (before_p1, after_p1) = split_single_param1(lit.raw_inner)?;
            let arg1 = call.arguments[1].as_expression()?;
            let js_prefixed = advisory_key_is_prefixed(file, arg1, key_sym)?;
            Some(AdvisoryHelper {
                stmt_start: stmt.span.start,
                kind: AdvisoryHelperKind::RawText {
                    method: method.to_owned(),
                    sql_lit: lit.full_source.to_owned(),
                    sql_quote: lit.quote,
                    sql_before_p1: before_p1.to_owned(),
                    sql_after_p1: after_p1.to_owned(),
                },
                js_prefixed,
            })
        }
        _ => None,
    }
}

fn advisory_key_is_prefixed(
    file: &SourceFile<'_>,
    expr: &Expression<'_>,
    key_sym: SymbolId,
) -> Option<bool> {
    match strip_parens(expr) {
        Expression::Identifier(id) if ident_symbol(file, id) == Some(key_sym) => Some(false),
        Expression::TemplateLiteral(inner) if inner.expressions.len() == 1 => {
            let has_static = inner.quasis.iter().any(|q| !q.value.raw.is_empty());
            let inner_ok = matches!(
                strip_parens(&inner.expressions[0]),
                Expression::Identifier(id) if ident_symbol(file, id) == Some(key_sym)
            );
            (has_static && inner_ok).then_some(true)
        }
        _ => None,
    }
}

fn find_called_advisory_helpers(
    project: &Project<'_>,
    helpers: &BTreeMap<(FileId, SymbolId), AdvisoryHelper>,
) -> BTreeSet<(FileId, u32)> {
    let mut called = BTreeSet::new();
    if helpers.is_empty() {
        return called;
    }
    for (file_id, file) in project.files.iter().enumerate() {
        for node in file.semantic.nodes().iter() {
            let AstKind::ExpressionStatement(stmt) = node.kind() else {
                continue;
            };
            let parent = file.semantic.nodes().parent_node(node.id()).kind();
            if !is_statement_list_parent(parent) {
                continue;
            }
            if let Some((target_file, helper)) =
                match_advisory_helper_call(project, file_id, file, stmt, helpers)
            {
                called.insert((target_file, helper.stmt_start));
            }
        }
    }
    called
}

fn match_advisory_helper_call<'h>(
    project: &Project<'_>,
    file_id: FileId,
    file: &SourceFile<'_>,
    stmt: &ExpressionStatement<'_>,
    helpers: &'h BTreeMap<(FileId, SymbolId), AdvisoryHelper>,
) -> Option<(FileId, &'h AdvisoryHelper)> {
    let Expression::AwaitExpression(awaited) = strip_parens(&stmt.expression) else {
        return None;
    };
    let Expression::CallExpression(call) = strip_parens(&awaited.argument) else {
        return None;
    };
    if call.optional || call.arguments.len() != 2 {
        return None;
    }
    let Expression::Identifier(callee) = strip_parens(&call.callee) else {
        return None;
    };
    let arg0 = call.arguments[0].as_expression()?;
    let arg1 = call.arguments[1].as_expression()?;
    if !is_simple_client_expr(file.text, arg0) {
        return None;
    }
    let arg1_text = &file.text[arg1.span().start as usize..arg1.span().end as usize];
    if arg1_text.contains('\n') || arg1_text.contains('\r') {
        return None;
    }
    let (target_file, target_sym) = resolve_symbol(project, file_id, callee)?;
    let helper = helpers.get(&(target_file, target_sym))?;
    Some((target_file, helper))
}

/// `change-lock-key` on a call to a 1-statement advisory-lock helper
/// (`await lockAccount(tx, id)` -> inline lock with a different key).
fn find_change_lock_key_helper_call(
    project: &Project<'_>,
    file_id: FileId,
    file: &SourceFile<'_>,
    stmt: &ExpressionStatement<'_>,
    parent: AstKind<'_>,
    helpers: &BTreeMap<(FileId, SymbolId), AdvisoryHelper>,
) -> Option<(u32, Mutant)> {
    if !is_statement_list_parent(parent) {
        return None;
    }
    let (_, helper) = match_advisory_helper_call(project, file_id, file, stmt, helpers)?;
    let Expression::AwaitExpression(awaited) = strip_parens(&stmt.expression) else {
        return None;
    };
    let Expression::CallExpression(call) = strip_parens(&awaited.argument) else {
        return None;
    };
    let arg0_span = call.arguments[0].as_expression()?.span();
    let arg1_expr = call.arguments[1].as_expression()?;
    let arg1_span = arg1_expr.span();
    let arg0 = &file.text[arg0_span.start as usize..arg0_span.end as usize];
    let arg1 = &file.text[arg1_span.start as usize..arg1_span.end as usize];
    let callee_span = call.callee.span();
    let callee_text = &file.text[callee_span.start as usize..callee_span.end as usize];

    let replacement = match &helper.kind {
        AdvisoryHelperKind::RawTemplate {
            method,
            sql_before,
            sql_after,
        } => {
            if helper.js_prefixed {
                format!("await {arg0}.{method}`{sql_before}${{{arg1}}}{sql_after}`")
            } else if let Some(mutated_before) = mutate_sql_prefix(sql_before) {
                format!("await {arg0}.{method}`{mutated_before}${{{arg1}}}{sql_after}`")
            } else if let Expression::TemplateLiteral(inner) = strip_parens(arg1_expr) {
                // Avoid nesting a template literal inside another template literal,
                // which degrades the extracted lock key to `Key::Unknown`.
                if inner.expressions.len() == 1
                    && inner.quasis.iter().any(|q| !q.value.raw.is_empty())
                {
                    let inner_span = inner.expressions[0].span();
                    let inner_text = &file.text[inner_span.start as usize..inner_span.end as usize];
                    format!("await {arg0}.{method}`{sql_before}${{{inner_text}}}{sql_after}`")
                } else {
                    return None;
                }
            } else {
                format!("await {arg0}.{method}`{sql_before}${{`mutated:${{{arg1}}}`}}{sql_after}`")
            }
        }
        AdvisoryHelperKind::RawText {
            method,
            sql_lit,
            sql_quote,
            sql_before_p1,
            sql_after_p1,
        } => {
            if helper.js_prefixed {
                format!("await {arg0}.{method}({sql_lit}, {arg1})")
            } else if *sql_quote != '\''
                && !sql_before_p1.contains('\\')
                && let Some(mutated_before) = mutate_sql_prefix(sql_before_p1)
            {
                format!(
                    "await {arg0}.{method}({sql_quote}{mutated_before}$1{sql_after_p1}{sql_quote}, {arg1})"
                )
            } else if let Expression::TemplateLiteral(inner) = strip_parens(arg1_expr) {
                if inner.expressions.len() == 1
                    && inner.quasis.iter().any(|q| !q.value.raw.is_empty())
                {
                    let inner_span = inner.expressions[0].span();
                    let inner_text = &file.text[inner_span.start as usize..inner_span.end as usize];
                    format!("await {arg0}.{method}({sql_lit}, {inner_text})")
                } else {
                    return None;
                }
            } else {
                format!("await {arg0}.{method}({sql_lit}, `mutated:${{{arg1}}}`)")
            }
        }
    };

    Some((
        stmt.span.start,
        Mutant {
            operator: Operator::ChangeLockKey,
            at: project.loc_in(file, stmt.span.start),
            what: format!(
                "changes the advisory lock key of `{}`",
                one_line_quote(callee_text, MAX_QUOTE)
            ),
            edits: vec![Edit {
                start: awaited.span.start as usize,
                end: awaited.span.end as usize,
                text: replacement,
            }],
        },
    ))
}

/// `change-lock-key` on a direct `await tx.<raw_template>\`SELECT pg_advisory_xact_lock(...)\``
/// or `await tx.<raw_text>('SELECT pg_advisory_xact_lock(...$1...)', key)` statement
/// (skipped inside a 1-statement helper whose call sites are mutated instead).
fn find_change_lock_key_direct(
    project: &Project<'_>,
    file_id: FileId,
    file: &SourceFile<'_>,
    stmt: &ExpressionStatement<'_>,
    parent: AstKind<'_>,
    called_helpers: &BTreeSet<(FileId, u32)>,
) -> Option<(u32, Mutant)> {
    if !is_statement_list_parent(parent) || called_helpers.contains(&(file_id, stmt.span.start)) {
        return None;
    }
    let Expression::AwaitExpression(awaited) = strip_parens(&stmt.expression) else {
        return None;
    };
    let (edit, inner) = match strip_parens(&awaited.argument) {
        Expression::TaggedTemplateExpression(tagged) => {
            let Expression::StaticMemberExpression(member) = strip_parens(&tagged.tag) else {
                return None;
            };
            if !project
                .data
                .is_raw_template_method(member.property.name.as_str())
            {
                return None;
            }
            if !is_advisory_lock_template(&tagged.quasi) || tagged.quasi.expressions.len() != 1 {
                return None;
            }

            let expr0 = &tagged.quasi.expressions[0];
            let expr0_span = expr0.span();
            let expr0_text = &file.text[expr0_span.start as usize..expr0_span.end as usize];
            if expr0_text.contains('\n') || expr0_text.contains('\r') {
                return None;
            }

            let edit = if let Expression::TemplateLiteral(inner) = strip_parens(expr0) {
                if inner.expressions.len() == 1
                    && inner.quasis.iter().any(|q| !q.value.raw.is_empty())
                {
                    let inner_span = inner.expressions[0].span();
                    Edit {
                        start: expr0_span.start as usize,
                        end: expr0_span.end as usize,
                        text: file.text[inner_span.start as usize..inner_span.end as usize]
                            .to_owned(),
                    }
                } else {
                    return None;
                }
            } else if let Some(mutated_before) =
                mutate_sql_prefix(tagged.quasi.quasis[0].value.raw.as_str())
            {
                let q0_span = tagged.quasi.quasis[0].span;
                Edit {
                    start: q0_span.start as usize,
                    end: q0_span.end as usize,
                    text: mutated_before,
                }
            } else {
                Edit {
                    start: expr0_span.start as usize,
                    end: expr0_span.end as usize,
                    text: format!("`mutated:${{{expr0_text}}}`"),
                }
            };

            let tpl_span = tagged.quasi.span;
            let inner = file
                .text
                .get(tpl_span.start as usize + 1..tpl_span.end as usize - 1)
                .unwrap_or("");
            (edit, inner)
        }
        Expression::CallExpression(call) if !call.optional && call.arguments.len() == 2 => {
            let Expression::StaticMemberExpression(member) = strip_parens(&call.callee) else {
                return None;
            };
            if member.optional
                || !project
                    .data
                    .is_raw_text_method(member.property.name.as_str())
            {
                return None;
            }
            let lit = static_sql_arg(file.text, call.arguments.first())?;
            if !is_advisory_lock_sql(lit.sql) {
                return None;
            }
            let (before_p1, _) = split_single_param1(lit.raw_inner)?;
            let arg1 = call.arguments[1].as_expression()?;
            let arg1_span = arg1.span();
            let arg1_text = &file.text[arg1_span.start as usize..arg1_span.end as usize];
            if arg1_text.contains('\n') || arg1_text.contains('\r') {
                return None;
            }

            let edit = if let Expression::TemplateLiteral(inner) = strip_parens(arg1) {
                if inner.expressions.len() == 1
                    && inner.quasis.iter().any(|q| !q.value.raw.is_empty())
                {
                    let inner_span = inner.expressions[0].span();
                    Edit {
                        start: arg1_span.start as usize,
                        end: arg1_span.end as usize,
                        text: file.text[inner_span.start as usize..inner_span.end as usize]
                            .to_owned(),
                    }
                } else {
                    return None;
                }
            } else if lit.quote != '\''
                && !before_p1.contains('\\')
                && let Some(mutated_before) = mutate_sql_prefix(before_p1)
            {
                Edit {
                    start: lit.inner_start,
                    end: lit.inner_start + before_p1.len(),
                    text: mutated_before,
                }
            } else {
                Edit {
                    start: arg1_span.start as usize,
                    end: arg1_span.end as usize,
                    text: format!("`mutated:${{{arg1_text}}}`"),
                }
            };
            (edit, lit.raw_inner)
        }
        _ => return None,
    };

    Some((
        stmt.span.start,
        Mutant {
            operator: Operator::ChangeLockKey,
            at: project.loc_in(file, stmt.span.start),
            what: format!(
                "changes the advisory lock key in `{}`",
                one_line_quote(inner, MAX_QUOTE)
            ),
            edits: vec![edit],
        },
    ))
}

/// Mutates a SQL string-literal prefix in `... 'account:' || ` to `'mutated:' || `.
fn mutate_sql_prefix(sql_before: &str) -> Option<String> {
    let concat = sql_before.rfind("||")?;
    let before_concat = sql_before[..concat].trim_end();
    let bytes = before_concat.as_bytes();
    if bytes.last() != Some(&b'\'') {
        return None;
    }
    let close_q = bytes.len() - 1;
    // Scan backward over SQL `''` escaped quotes to locate the matching opening `'`.
    let mut i = close_q;
    let open_q = loop {
        if i == 0 {
            return None;
        }
        i -= 1;
        if bytes[i] == b'\'' {
            if i > 0 && bytes[i - 1] == b'\'' {
                i -= 1;
                continue;
            }
            break i;
        }
    };
    let current = &before_concat[open_q + 1..close_q];
    let replacement = if current == "mutated:" {
        "mutated_other:"
    } else {
        "mutated:"
    };
    Some(format!(
        "{}'{replacement}'{}",
        &sql_before[..open_q],
        &sql_before[close_q + 1..]
    ))
}

/// `drop-idempotency-marker` on a `create_many` call with
/// `<skip_duplicates>: true` immediately followed by its sole count check
/// `if (m.<count> === 0) return/throw` (or positive `if (m.<count> === 1 / > 0) { ... }`).
fn find_drop_idempotency_marker_in_stmts(
    project: &Project<'_>,
    file: &SourceFile<'_>,
    stmts: &[Statement<'_>],
    out: &mut Vec<(u32, Mutant)>,
) {
    let count_key = project.data.count_key();
    for pair in stmts.windows(2) {
        let Statement::VariableDeclaration(var_decl) = &pair[0] else {
            continue;
        };
        let Statement::IfStatement(if_stmt) = &pair[1] else {
            continue;
        };
        if if_stmt.alternate.is_some() {
            continue;
        }
        let Some((model_accessor, method, binding, is_destructured)) =
            match_skip_duplicates_create_many(project, var_decl)
        else {
            continue;
        };
        // The binding must have no reference outside the immediately-following
        // `if` so removing the declaration leaves no undefined identifier.
        if file
            .semantic
            .scoping()
            .get_resolved_reference_ids(binding)
            .len()
            != 1
        {
            continue;
        }
        let single_bindings = if is_destructured {
            CountBindings {
                objects: BTreeSet::new(),
                counts: BTreeSet::from([binding]),
            }
        } else {
            CountBindings {
                objects: BTreeSet::from([binding]),
                counts: BTreeSet::new(),
            }
        };
        let Some(kind) = classify_count_test(file, &if_stmt.test, &single_bindings, count_key)
        else {
            continue;
        };

        let decl_start = var_decl.span.start as usize;
        let decl_end = var_decl.span.end as usize;
        let if_start = if_stmt.span.start as usize;
        let if_end = if_stmt.span.end as usize;

        match kind {
            CountTestKind::Zero => {
                if !is_pure_early_exit(&if_stmt.consequent)
                    || !neighbours_stay_apart(file.text, decl_start, if_end, &file.program.comments)
                {
                    continue;
                }
                out.push((
                    var_decl.span.start,
                    Mutant {
                        operator: Operator::DropIdempotencyMarker,
                        at: project.loc_in(file, var_decl.span.start),
                        what: format!(
                            "removes idempotency marker `{model_accessor}.{method}` and its count check"
                        ),
                        edits: vec![
                            blank_edit(file.text, decl_start, decl_end),
                            blank_edit(file.text, if_start, if_end),
                        ],
                    },
                ));
            }
            CountTestKind::Positive => {
                let Statement::BlockStatement(block) = &if_stmt.consequent else {
                    continue;
                };
                if block.body.is_empty() {
                    continue;
                }
                if !neighbours_stay_apart(
                    file.text,
                    decl_start,
                    block.span.start as usize,
                    &file.program.comments,
                ) {
                    continue;
                }
                out.push((
                    var_decl.span.start,
                    Mutant {
                        operator: Operator::DropIdempotencyMarker,
                        at: project.loc_in(file, var_decl.span.start),
                        what: format!(
                            "removes idempotency marker `{model_accessor}.{method}` and its count guard"
                        ),
                        edits: vec![
                            blank_edit(file.text, decl_start, decl_end),
                            blank_edit(file.text, if_start, block.span.start as usize),
                        ],
                    },
                ));
            }
        }
    }
}

fn match_skip_duplicates_create_many<'a>(
    project: &Project<'_>,
    var_decl: &'a VariableDeclaration<'a>,
) -> Option<(&'a str, &'a str, SymbolId, bool)> {
    let table = &project.data.table;
    if var_decl.declarations.len() != 1 {
        return None;
    }
    let decl = &var_decl.declarations[0];
    let init = decl.init.as_ref()?;
    let inner = match strip_parens(init) {
        Expression::AwaitExpression(a) => strip_parens(&a.argument),
        other => other,
    };
    let Expression::CallExpression(call) = inner else {
        return None;
    };
    let Expression::StaticMemberExpression(outer) = strip_parens(&call.callee) else {
        return None;
    };
    let method = outer.property.name.as_str();
    if table.model_method(method).effect != Effect::CreateMany {
        return None;
    }
    let Expression::StaticMemberExpression(model_mem) = strip_parens(&outer.object) else {
        return None;
    };
    let accessor = model_mem.property.name.as_str();
    project.data.model_accessor(&project.schema, accessor)?;
    let arg0 = call.arguments.first()?.as_expression()?;
    let Expression::ObjectExpression(obj) = strip_parens(arg0) else {
        return None;
    };
    let skip_val = find_object_prop(obj, &table.args.skip_duplicates)?;
    if !matches!(strip_parens(skip_val), Expression::BooleanLiteral(b) if b.value) {
        return None;
    }
    let _ = find_object_prop(obj, &table.args.data)?;

    let count_key = project.data.count_key();
    match &decl.id {
        BindingPattern::BindingIdentifier(id) => {
            Some((accessor, method, id.symbol_id.get()?, false))
        }
        BindingPattern::ObjectPattern(pat) if pat.properties.len() == 1 && pat.rest.is_none() => {
            let prop = &pat.properties[0];
            if let PropertyKey::StaticIdentifier(key) = &prop.key
                && key.name == count_key
                && let BindingPattern::BindingIdentifier(val) = &prop.value
            {
                Some((accessor, method, val.symbol_id.get()?, true))
            } else {
                None
            }
        }
        _ => None,
    }
}

/// `move-write-after-commit` inside an ambient transaction wrapper callback:
/// moves an `await <call>;` immediately preceding `<obj>.afterCommit(<cb>)`
/// into the end of `<cb>`.
fn find_move_write_after_commit(
    project: &Project<'_>,
    file: &SourceFile<'_>,
    node_id: NodeId,
    call: &CallExpression<'_>,
    out: &mut Vec<(u32, Mutant)>,
) {
    if call.optional
        || project.config.transactions.wrappers.is_empty()
        || project.config.transactions.ambient.is_empty()
        || !matches!(call.arguments.len(), 1 | 2)
    {
        return;
    }
    let wrappers = &project.config.transactions.wrappers;
    if !matches_configured_wrapper(file, node_id, &call.callee, wrappers) {
        return;
    }
    let Some(arg0) = call.arguments[0].as_expression() else {
        return;
    };
    let stmts: &[Statement<'_>] = match strip_parens(arg0) {
        Expression::ArrowFunctionExpression(arrow)
            if arrow.params.items.is_empty() && arrow.params.rest.is_none() =>
        {
            let ArrowFunctionBody::FunctionBody(body) = &arrow.body else {
                return;
            };
            &body.statements
        }
        Expression::FunctionExpression(func)
            if func.params.items.is_empty() && func.params.rest.is_none() =>
        {
            let Some(body) = &func.body else {
                return;
            };
            &body.statements
        }
        _ => return,
    };

    for pair in stmts.windows(2) {
        let Statement::ExpressionStatement(write_stmt) = &pair[0] else {
            continue;
        };
        let Expression::AwaitExpression(awaited_write) = strip_parens(&write_stmt.expression)
        else {
            continue;
        };
        let Expression::CallExpression(write_call) = strip_parens(&awaited_write.argument) else {
            continue;
        };
        // Do not move an `afterCommit` registration into another `afterCommit`.
        if matches!(
            strip_parens(&write_call.callee),
            Expression::StaticMemberExpression(m) if m.property.name == "afterCommit"
        ) {
            continue;
        }
        let (write_start, write_end) =
            (write_stmt.span.start as usize, write_stmt.span.end as usize);
        if !neighbours_stay_apart(file.text, write_start, write_end, &file.program.comments) {
            continue;
        }

        let ac_expr = match &pair[1] {
            Statement::ExpressionStatement(s) => Some(&s.expression),
            Statement::ReturnStatement(r) => r.argument.as_ref(),
            _ => None,
        };
        let Some(ac_expr) = ac_expr else {
            continue;
        };
        let ac_inner = match strip_parens(ac_expr) {
            Expression::AwaitExpression(a) => strip_parens(&a.argument),
            other => other,
        };
        let Expression::CallExpression(ac_call) = ac_inner else {
            continue;
        };
        if ac_call.optional || ac_call.arguments.len() != 1 {
            continue;
        }
        let Expression::StaticMemberExpression(ac_callee) = strip_parens(&ac_call.callee) else {
            continue;
        };
        if ac_callee.optional || ac_callee.property.name != "afterCommit" {
            continue;
        }
        let Some(hook) = ac_call.arguments[0].as_expression() else {
            continue;
        };

        let raw_write = file.text[write_start..write_end].trim();
        let moved_stmt = if raw_write.ends_with(';') {
            raw_write.to_owned()
        } else {
            format!("{raw_write};")
        };

        let Some(hook_edits) =
            append_stmt_to_zero_param_hook(file, hook, write_stmt.span, &moved_stmt)
        else {
            continue;
        };
        let mut edits = Vec::with_capacity(1 + hook_edits.len());
        edits.push(blank_edit(file.text, write_start, write_end));
        edits.extend(hook_edits);

        out.push((
            write_stmt.span.start,
            Mutant {
                operator: Operator::MoveWriteAfterCommit,
                at: project.loc_in(file, write_stmt.span.start),
                what: format!(
                    "moves `{}` into `afterCommit`",
                    one_line_quote(&moved_stmt, MAX_QUOTE)
                ),
                edits,
            },
        ));
    }
}

fn append_stmt_to_zero_param_hook(
    file: &SourceFile<'_>,
    hook: &Expression<'_>,
    write_span: oxc_span::Span,
    moved_stmt: &str,
) -> Option<Vec<Edit>> {
    match strip_parens(hook) {
        Expression::ArrowFunctionExpression(arrow)
            if arrow.params.items.is_empty() && arrow.params.rest.is_none() =>
        {
            match &arrow.body {
                ArrowFunctionBody::FunctionBody(body) => append_stmt_to_block_hook(
                    file,
                    arrow.span.start as usize,
                    arrow.r#async,
                    body,
                    write_span,
                    moved_stmt,
                ),
                other => {
                    let body_expr = other.as_expression()?;
                    let expr_span = body_expr.span();
                    let expr_text = &file.text[expr_span.start as usize..expr_span.end as usize];
                    let first_stmt = match body_expr {
                        Expression::AwaitExpression(_) => format!("{expr_text};"),
                        Expression::CallExpression(_)
                        | Expression::NewExpression(_)
                        | Expression::StaticMemberExpression(_)
                        | Expression::ComputedMemberExpression(_)
                        | Expression::TaggedTemplateExpression(_)
                        | Expression::Identifier(_)
                        | Expression::ParenthesizedExpression(_) => {
                            format!("await {expr_text};")
                        }
                        _ => {
                            // Parenthesize lower-precedence expressions (`=`, `?:`, `&&`, `||`, `,`)
                            // so they remain valid and keep semantics under `await`.
                            format!("await ({expr_text});")
                        }
                    };
                    Some(vec![Edit {
                        start: arrow.span.start as usize,
                        end: arrow.span.end as usize,
                        text: format!("async () => {{ {first_stmt} {moved_stmt} }}"),
                    }])
                }
            }
        }
        Expression::FunctionExpression(func)
            if func.params.items.is_empty() && func.params.rest.is_none() =>
        {
            let body = func.body.as_ref()?;
            append_stmt_to_block_hook(
                file,
                func.span.start as usize,
                func.r#async,
                body,
                write_span,
                moved_stmt,
            )
        }
        _ => None,
    }
}

fn append_stmt_to_block_hook(
    file: &SourceFile<'_>,
    hook_start: usize,
    is_async: bool,
    body: &FunctionBody<'_>,
    write_span: oxc_span::Span,
    moved_stmt: &str,
) -> Option<Vec<Edit>> {
    // Do not append after a terminal `return` or `throw` (which would turn the
    // moved write into unreachable dead code).
    if matches!(
        body.statements.last(),
        Some(Statement::ReturnStatement(_) | Statement::ThrowStatement(_))
    ) {
        return None;
    }
    // Skip if a binding declared directly in the hook body shadows an
    // identifier referenced by `write_stmt`.
    let mut declared = BTreeSet::new();
    for stmt in &body.statements {
        collect_stmt_declared_names(stmt, &mut declared);
    }
    if !declared.is_empty() {
        for node in file.semantic.nodes().iter() {
            if let AstKind::IdentifierReference(id) = node.kind()
                && id.span.start >= write_span.start
                && id.span.end <= write_span.end
                && declared.contains(id.name.as_str())
            {
                return None;
            }
        }
    }

    let close_brace = (body.span.end as usize).checked_sub(1)?;
    if file.text.as_bytes().get(close_brace) != Some(&b'}') {
        return None;
    }
    let sep = match significant_before(file.text, close_brace, &file.program.comments) {
        Some(i) if matches!(file.text.as_bytes()[i], b'{' | b';') => " ",
        _ => "; ",
    };
    let mut edits = Vec::new();
    if !is_async {
        edits.push(Edit {
            start: hook_start,
            end: hook_start,
            text: "async ".into(),
        });
    }
    edits.push(Edit {
        start: close_brace,
        end: close_brace,
        text: format!("{sep}{moved_stmt} "),
    });
    Some(edits)
}

fn collect_stmt_declared_names<'a>(stmt: &'a Statement<'a>, out: &mut BTreeSet<&'a str>) {
    match stmt {
        Statement::VariableDeclaration(vd) => {
            for decl in &vd.declarations {
                collect_pattern_names(&decl.id, out);
            }
        }
        Statement::FunctionDeclaration(fd) => {
            if let Some(id) = &fd.id {
                out.insert(id.name.as_str());
            }
        }
        Statement::ClassDeclaration(cd) => {
            if let Some(id) = &cd.id {
                out.insert(id.name.as_str());
            }
        }
        _ => {}
    }
}

fn collect_pattern_names<'a>(pat: &'a BindingPattern<'a>, out: &mut BTreeSet<&'a str>) {
    match pat {
        BindingPattern::BindingIdentifier(id) => {
            out.insert(id.name.as_str());
        }
        BindingPattern::ObjectPattern(obj) => {
            for prop in &obj.properties {
                collect_pattern_names(&prop.value, out);
            }
            if let Some(rest) = &obj.rest {
                collect_pattern_names(&rest.argument, out);
            }
        }
        BindingPattern::ArrayPattern(arr) => {
            for el in arr.elements.iter().flatten() {
                collect_pattern_names(el, out);
            }
            if let Some(rest) = &arr.rest {
                collect_pattern_names(&rest.argument, out);
            }
        }
        BindingPattern::AssignmentPattern(assign) => {
            collect_pattern_names(&assign.left, out);
        }
    }
}

fn find_object_prop<'a>(obj: &'a ObjectExpression<'a>, name: &str) -> Option<&'a Expression<'a>> {
    for prop in &obj.properties {
        let ObjectPropertyKind::ObjectProperty(p) = prop else {
            continue;
        };
        let PropertyKey::StaticIdentifier(id) = &p.key else {
            continue;
        };
        if id.name == name {
            return Some(&p.value);
        }
    }
    None
}

fn is_statement_list_parent(parent: AstKind<'_>) -> bool {
    matches!(
        parent,
        AstKind::BlockStatement(_)
            | AstKind::FunctionBody(_)
            | AstKind::Program(_)
            | AstKind::SwitchCase(_)
            | AstKind::StaticBlock(_)
    )
}

/// Whether `stmt` is a single early exit (`throw` with no `await`, or `return`
/// with no call or `await`), optionally wrapped in a 1-statement block.
fn is_pure_early_exit(stmt: &Statement<'_>) -> bool {
    let inner = match stmt {
        Statement::BlockStatement(b) if b.body.len() == 1 => &b.body[0],
        Statement::BlockStatement(_) => return false,
        other => other,
    };
    match inner {
        Statement::ThrowStatement(t) => !expr_has_await(&t.argument),
        Statement::ReturnStatement(r) => r
            .argument
            .as_ref()
            .is_none_or(|e| !expr_has_call_or_await(e)),
        _ => false,
    }
}

fn expr_has_await(expr: &Expression<'_>) -> bool {
    match strip_parens(expr) {
        Expression::AwaitExpression(_) => true,
        Expression::CallExpression(c) => {
            expr_has_await(&c.callee)
                || c.arguments
                    .iter()
                    .filter_map(|a| a.as_expression())
                    .any(expr_has_await)
        }
        Expression::NewExpression(n) => {
            expr_has_await(&n.callee)
                || n.arguments
                    .iter()
                    .filter_map(|a| a.as_expression())
                    .any(expr_has_await)
        }
        Expression::TemplateLiteral(t) => t.expressions.iter().any(expr_has_await),
        Expression::BinaryExpression(b) => expr_has_await(&b.left) || expr_has_await(&b.right),
        Expression::LogicalExpression(l) => expr_has_await(&l.left) || expr_has_await(&l.right),
        Expression::UnaryExpression(u) => expr_has_await(&u.argument),
        Expression::ConditionalExpression(c) => {
            expr_has_await(&c.test) || expr_has_await(&c.consequent) || expr_has_await(&c.alternate)
        }
        Expression::ObjectExpression(o) => o.properties.iter().any(|p| match p {
            ObjectPropertyKind::ObjectProperty(p) => expr_has_await(&p.value),
            ObjectPropertyKind::SpreadProperty(s) => expr_has_await(&s.argument),
            ObjectPropertyKind::MethodProperty(_) => false,
        }),
        Expression::ArrayExpression(a) => a
            .elements
            .iter()
            .filter_map(|e| e.as_expression())
            .any(expr_has_await),
        _ => false,
    }
}

fn expr_has_call_or_await(expr: &Expression<'_>) -> bool {
    match strip_parens(expr) {
        Expression::AwaitExpression(_)
        | Expression::CallExpression(_)
        | Expression::TaggedTemplateExpression(_) => true,
        Expression::NewExpression(n) => n
            .arguments
            .iter()
            .filter_map(|a| a.as_expression())
            .any(expr_has_call_or_await),
        Expression::TemplateLiteral(t) => t.expressions.iter().any(expr_has_call_or_await),
        Expression::BinaryExpression(b) => {
            expr_has_call_or_await(&b.left) || expr_has_call_or_await(&b.right)
        }
        Expression::LogicalExpression(l) => {
            expr_has_call_or_await(&l.left) || expr_has_call_or_await(&l.right)
        }
        Expression::UnaryExpression(u) => expr_has_call_or_await(&u.argument),
        Expression::ConditionalExpression(c) => {
            expr_has_call_or_await(&c.test)
                || expr_has_call_or_await(&c.consequent)
                || expr_has_call_or_await(&c.alternate)
        }
        Expression::ObjectExpression(o) => o.properties.iter().any(|p| match p {
            ObjectPropertyKind::ObjectProperty(p) => expr_has_call_or_await(&p.value),
            ObjectPropertyKind::SpreadProperty(s) => expr_has_call_or_await(&s.argument),
            ObjectPropertyKind::MethodProperty(_) => false,
        }),
        Expression::ArrayExpression(a) => a
            .elements
            .iter()
            .filter_map(|e| e.as_expression())
            .any(expr_has_call_or_await),
        Expression::StaticMemberExpression(m) => expr_has_call_or_await(&m.object),
        Expression::ComputedMemberExpression(m) => {
            expr_has_call_or_await(&m.object) || expr_has_call_or_await(&m.expression)
        }
        _ => false,
    }
}

fn ident_symbol(
    file: &SourceFile<'_>,
    id: &oxc_ast::ast::IdentifierReference<'_>,
) -> Option<SymbolId> {
    let ref_id = id.reference_id.get()?;
    file.semantic.scoping().get_reference(ref_id).symbol_id()
}

/// Resolves an identifier reference to its declaring `(FileId, SymbolId)`,
/// following imports and re-exports up to 4 hops.
fn resolve_symbol(
    project: &Project<'_>,
    file_id: FileId,
    id: &oxc_ast::ast::IdentifierReference<'_>,
) -> Option<(FileId, SymbolId)> {
    let file = &project.files[file_id];
    let sym = ident_symbol(file, id)?;
    let Some(import) = file.imports.get(&sym) else {
        return Some((file_id, sym));
    };
    let name = match &import.name {
        ImportName::Named(n) => n.as_str(),
        ImportName::Default => "default",
        ImportName::Namespace => return None,
    };
    let target_file = project.resolve(file_id, &import.specifier)?;
    resolve_export(project, target_file, name, 4)
}

fn resolve_export(
    project: &Project<'_>,
    file_id: FileId,
    name: &str,
    depth: u8,
) -> Option<(FileId, SymbolId)> {
    if depth == 0 {
        return None;
    }
    let file = &project.files[file_id];
    if let Some(exp) = file.exports.get(name) {
        return match exp {
            Export::Local(sym) => Some((file_id, *sym)),
            Export::From {
                specifier,
                name: next,
            } => {
                let next_name = match next {
                    ImportName::Named(n) => n.as_str(),
                    ImportName::Default => "default",
                    ImportName::Namespace => return None,
                };
                let next_file = project.resolve(file_id, specifier)?;
                resolve_export(project, next_file, next_name, depth - 1)
            }
        };
    }
    for star in &file.star_exports {
        if let Some(next_file) = project.resolve(file_id, star)
            && let Some(found) = resolve_export(project, next_file, name, depth - 1)
        {
            return Some(found);
        }
    }
    None
}

/// If `symbol` in `file` declares a function whose body is a single
/// `return <expr>` (or an expression-bodied arrow), returns `<expr>`.
fn single_return_expr_of_symbol<'a>(
    file: &'a SourceFile<'a>,
    symbol: SymbolId,
) -> Option<&'a Expression<'a>> {
    match file.semantic.symbol_declaration(symbol).kind() {
        AstKind::Function(f) => single_return_in_body(f.body.as_deref()?),
        AstKind::VariableDeclarator(d) => {
            let init = d.init.as_ref()?;
            match strip_parens(init) {
                Expression::ArrowFunctionExpression(arrow) => arrow_single_return(arrow),
                Expression::FunctionExpression(f) => single_return_in_body(f.body.as_deref()?),
                _ => None,
            }
        }
        _ => None,
    }
}

fn arrow_single_return<'a>(arrow: &'a ArrowFunctionExpression<'a>) -> Option<&'a Expression<'a>> {
    match &arrow.body {
        ArrowFunctionBody::FunctionBody(body) => single_return_in_body(body),
        other => other.as_expression(),
    }
}

fn single_return_in_body<'a>(body: &'a FunctionBody<'a>) -> Option<&'a Expression<'a>> {
    if body.statements.len() != 1 {
        return None;
    }
    let Statement::ReturnStatement(r) = &body.statements[0] else {
        return None;
    };
    r.argument.as_ref()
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

// ----- SQL / Postgres lock syntax (database-level, not ORM-specific) --------

/// A static SQL string literal or no-interpolation template literal passed as
/// the first argument to a `raw_text` client method.
struct StaticSqlLit<'a> {
    sql: &'a str,
    raw_inner: &'a str,
    inner_start: usize,
    quote: char,
    full_source: &'a str,
}

fn static_sql_arg<'a>(
    source: &'a str,
    arg: Option<&'a oxc_ast::ast::Argument<'a>>,
) -> Option<StaticSqlLit<'a>> {
    let expr = strip_parens(arg?.as_expression()?);
    match expr {
        Expression::StringLiteral(s) => {
            let sql = s.value.as_str()?;
            let start = s.span.start as usize;
            let end = s.span.end as usize;
            let full_source = source.get(start..end)?;
            let quote = full_source.chars().next()?;
            let raw_inner = full_source.get(1..full_source.len().checked_sub(1)?)?;
            Some(StaticSqlLit {
                sql,
                raw_inner,
                inner_start: start + 1,
                quote,
                full_source,
            })
        }
        Expression::TemplateLiteral(t) if t.expressions.is_empty() && t.quasis.len() == 1 => {
            let q = &t.quasis[0];
            let sql = q
                .value
                .cooked
                .as_ref()
                .and_then(|a| a.as_str())
                .unwrap_or(q.value.raw.as_str());
            let start = t.span.start as usize;
            let end = t.span.end as usize;
            let full_source = source.get(start..end)?;
            let raw_inner = full_source.get(1..full_source.len().checked_sub(1)?)?;
            Some(StaticSqlLit {
                sql,
                raw_inner,
                inner_start: start + 1,
                quote: '`',
                full_source,
            })
        }
        _ => None,
    }
}

/// Splits `sql` around a unique `$1` parameter placeholder (refusing `$2`,
/// `$10`, or repeated `$1`).
fn split_single_param1(sql: &str) -> Option<(&str, &str)> {
    let bytes = sql.as_bytes();
    let mut found: Option<usize> = None;
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'$' && bytes.get(i + 1).is_some_and(u8::is_ascii_digit) {
            let start = i;
            i += 1;
            while i < bytes.len() && bytes[i].is_ascii_digit() {
                i += 1;
            }
            if &sql[start..i] == "$1" && found.is_none() {
                found = Some(start);
            } else {
                return None;
            }
        } else {
            i += 1;
        }
    }
    let pos = found?;
    Some((&sql[..pos], &sql[pos + 2..]))
}

/// A statement that only takes a lock: a `SELECT` with `FOR UPDATE` or an
/// advisory lock. A lock taken inside a statement that also writes (a CTE
/// before an `UPDATE`) is not one: removing it would remove the write.
fn is_lock_template(tpl: &TemplateLiteral<'_>) -> bool {
    starts_with_select(tpl)
        && tpl.quasis.iter().any(|q| {
            let raw = q.value.raw.as_str();
            has_word_phrase(raw, &["FOR", "UPDATE"])
                || has_word_phrase(raw, &["PG_ADVISORY_XACT_LOCK"])
        })
}

fn is_lock_sql(sql: &str) -> bool {
    starts_with_select_str(sql)
        && (has_word_phrase(sql, &["FOR", "UPDATE"])
            || has_word_phrase(sql, &["PG_ADVISORY_XACT_LOCK"]))
}

fn is_advisory_lock_template(tpl: &TemplateLiteral<'_>) -> bool {
    starts_with_select(tpl)
        && tpl
            .quasis
            .iter()
            .any(|q| has_word_phrase(q.value.raw.as_str(), &["PG_ADVISORY_XACT_LOCK"]))
}

fn is_advisory_lock_sql(sql: &str) -> bool {
    starts_with_select_str(sql) && has_word_phrase(sql, &["PG_ADVISORY_XACT_LOCK"])
}

fn starts_with_select(tpl: &TemplateLiteral<'_>) -> bool {
    tpl.quasis
        .first()
        .is_some_and(|q| starts_with_select_str(q.value.raw.as_str()))
}

fn starts_with_select_str(s: &str) -> bool {
    let head = s.trim_start().as_bytes();
    head.len() >= 6
        && head[..6].eq_ignore_ascii_case(b"select")
        && head.get(6).is_none_or(|b| !is_ident_byte(*b))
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

/// First occurrence of adjacent ASCII bytes `(a, b)` in `source[range]`
/// outside any comment in `comments`.
fn find_uncommented_pair(
    source: &str,
    range: Range<usize>,
    a: u8,
    b: u8,
    comments: &[Comment],
) -> Option<usize> {
    let bytes = source.as_bytes();
    let mut i = range.start;
    while i + 1 < range.end {
        let idx = comments.partition_point(|c| (c.span.end as usize) <= i);
        if let Some(c) = comments.get(idx)
            && (c.span.start as usize) <= i
        {
            i = c.span.end as usize;
            continue;
        }
        if bytes[i] == a && bytes[i + 1] == b {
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
