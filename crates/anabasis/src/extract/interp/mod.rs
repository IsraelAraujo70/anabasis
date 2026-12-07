//! Statements and expressions: the symbolic run of one entry point.
//!
//! This module drives statement execution and holds the pure AST helpers shared
//! across the extractor; bindings, control flow, expressions, comparisons,
//! member access, name resolution, calls and ambient transactions live in its
//! submodules.

mod ambient;
mod bind;
mod call;
mod compare;
mod control;
mod expr;
mod member;
mod resolve;

pub(crate) use ambient::AmbientStore;
pub(crate) use call::{MAX_CALLEES, one_of};

use oxc_ast::ast::{
    ClassElement, Expression, Function, MemberExpression, MethodDefinitionKind, PropertyKey,
    Statement, VariableDeclaration,
};
use oxc_span::GetSpan;

use super::ops::{self, ICond, IOp};
use super::value::{ClassRef, Value};
use super::{BreakKind, Breakable, Extractor, escape, lookup, summary, taint, value};
use bind::name_hint;
use control::returns_in;

impl<'p, 'a> Extractor<'p, 'a> {
    // ----- statements -------------------------------------------------------

    pub(crate) fn exec_block(&mut self, stmts: &'a [Statement<'a>]) {
        for stmt in stmts {
            if let Statement::FunctionDeclaration(f) = stmt
                && f.body.is_some()
            {
                self.bind_function_decl(f);
            }
        }
        self.exec_seq(stmts);
    }
    /// Runs statements in order; at a statement that looks up a constant
    /// table by an unknown key, the rest runs once per key (`lookup`).
    pub(crate) fn exec_seq(&mut self, stmts: &'a [Statement<'a>]) {
        for i in 0..stmts.len() {
            if self.exec_split(&stmts[i..]) {
                return;
            }
            self.exec(&stmts[i]);
        }
    }
    /// Runs `f` with an empty block and returns what it emitted.
    pub(crate) fn capture(&mut self, f: impl FnOnce(&mut Self)) -> Vec<IOp> {
        let saved = std::mem::take(&mut self.block);
        let settled = std::mem::take(&mut self.settled);
        f(self);
        self.settled = settled;
        std::mem::replace(&mut self.block, saved)
    }
    /// Emits a one-armed `IOp::If` when `then` is non-empty.
    pub(super) fn emit_branch(&mut self, cond: ICond, site: ops::Site, then: Vec<IOp>) {
        if !then.is_empty() {
            self.emit(IOp::If {
                cond,
                site,
                then,
                otherwise: Vec::new(),
            });
        }
    }
    pub(super) fn exec(&mut self, stmt: &'a Statement<'a>) {
        match stmt {
            Statement::ExpressionStatement(s) => {
                self.eval(&s.expression);
            }
            Statement::VariableDeclaration(d) => self.exec_var_decl(d),
            Statement::BlockStatement(b) => self.exec_block(&b.body),
            Statement::IfStatement(s) => {
                let test = match self.eval(&s.test) {
                    Value::AmbientCtx(_) => Value::Bool(true),
                    test => test,
                };
                // A test on constants runs one side only.
                if let Value::Bool(b) = test {
                    if b {
                        self.exec(&s.consequent);
                    } else if let Some(alt) = &s.alternate {
                        self.exec(alt);
                    }
                    return;
                }
                let cond = self.to_cond(&test);
                let (on_then, on_else) = self.test_narrowing(&s.test);
                let saved_arrays: Vec<(oxc_semantic::SymbolId, Value<'a>)> = self
                    .frame()
                    .locals
                    .iter()
                    .filter(|(_, v)| is_bounded_array_val(v))
                    .map(|(&sym, v)| (sym, v.clone()))
                    .collect();
                let then = self.capture(|x| x.with_narrowing(on_then, |x| x.exec(&s.consequent)));
                let then_arrays: Vec<(oxc_semantic::SymbolId, Value<'a>)> = saved_arrays
                    .iter()
                    .filter_map(|(sym, _)| {
                        self.frame().locals.get(sym).cloned().map(|v| (*sym, v))
                    })
                    .collect();
                for (sym, orig) in &saved_arrays {
                    self.frame_mut().locals.insert(*sym, orig.clone());
                }
                let otherwise = self.capture(|x| {
                    if let Some(alt) = &s.alternate {
                        x.with_narrowing(on_else, |x| x.exec(alt));
                    }
                });
                for (sym, then_v) in then_arrays {
                    if let Some(else_v) = self.frame().locals.get(&sym).cloned() {
                        let merged = merge_array_values(self, then_v, else_v);
                        self.frame_mut().locals.insert(sym, merged);
                    }
                }
                if !then.is_empty() || !otherwise.is_empty() {
                    let site = self.site(s.span);
                    self.emit(IOp::If {
                        cond,
                        site,
                        then,
                        otherwise,
                    });
                }
            }
            Statement::ReturnStatement(s) => {
                let value = match &s.argument {
                    Some(e) => {
                        // The caller awaits what is returned.
                        self.awaited = true;
                        self.eval(e)
                    }
                    None => Value::Undefined,
                };
                let frame = self.frame_mut();
                frame.returns.push(value);
                let exit = frame.exit;
                self.emit(IOp::Exit(exit));
            }
            Statement::ThrowStatement(s) => {
                let thrown = self.eval(&s.argument);
                if !self.summarizing.is_empty()
                    && (self.has_summary_arg(&thrown) || self.value_reaches_db_in_ctx(&thrown))
                {
                    self.summary_lost = true;
                }
                let site = self.site(s.span);
                self.emit(IOp::Throw { site });
            }
            Statement::SwitchStatement(s) => self.exec_switch(s),
            Statement::ForOfStatement(s) => self.exec_for_of(s),
            Statement::ForStatement(s) => self.exec_for(stmt, s),
            Statement::BreakStatement(b) => {
                let label = b.label.as_ref().map(|l| l.name.as_str());
                let target = self
                    .frame()
                    .breakables
                    .iter()
                    .rev()
                    .find(|t| t.takes_break(label));
                if let Some(exit) = target.map(|t| t.exit) {
                    self.emit(IOp::Exit(exit));
                }
            }
            Statement::ContinueStatement(c) => {
                let label = c.label.as_ref().map(|l| l.name.as_str());
                let target = self
                    .frame()
                    .breakables
                    .iter()
                    .rev()
                    .find(|t| t.takes_continue(label));
                if let Some(exit) = target.map(|t| t.exit) {
                    self.emit(IOp::Exit(exit));
                }
            }
            // A labeled loop or switch takes every label in front of it
            // (`a: b: for`); any other labeled statement is a block that only
            // `break label` leaves.
            Statement::LabeledStatement(l) => {
                let mut labels = vec![l.label.name.as_str().to_owned()];
                let mut body = &l.body;
                while let Statement::LabeledStatement(inner) = body {
                    labels.push(inner.label.name.as_str().to_owned());
                    body = &inner.body;
                }
                match body {
                    Statement::ForOfStatement(_)
                    | Statement::ForStatement(_)
                    | Statement::SwitchStatement(_) => {
                        self.labels = labels;
                        self.exec(body);
                    }
                    body => {
                        let exit = self.fresh_id();
                        self.frame_mut().breakables.push(Breakable {
                            exit,
                            kind: BreakKind::Block,
                            labels,
                        });
                        let ops = self.capture(|x| x.exec(body));
                        self.frame_mut().breakables.pop();
                        let site = self.site(body.span());
                        self.block.extend(ops::eliminate_exits(ops, exit, &site));
                    }
                }
            }
            Statement::TryStatement(t) => self.exec_try(stmt, t),
            Statement::FunctionDeclaration(_)
            | Statement::EmptyStatement(_)
            | Statement::DebuggerStatement(_)
            | Statement::TSTypeAliasDeclaration(_)
            | Statement::TSInterfaceDeclaration(_)
            | Statement::TSEnumDeclaration(_)
            | Statement::TSNamespaceDeclaration(_)
            | Statement::TSExternalModuleDeclaration(_)
            | Statement::TSGlobalDeclaration(_)
            | Statement::TSImportEqualsDeclaration(_) => {}
            Statement::ForInStatement(_)
            | Statement::WhileStatement(_)
            | Statement::DoWhileStatement(_) => self.unsupported_stmt(
                stmt,
                "a loop the extractor does not model (only `for ... of` and `for` are): anything may happen to tracked rows here",
            ),
            _ => self.unsupported_stmt(
                stmt,
                "a statement the extractor does not model: anything may happen to tracked rows here",
            ),
        }
        // A statement that holds others ends with the last of them.
        if !matches!(
            stmt,
            Statement::BlockStatement(_)
                | Statement::IfStatement(_)
                | Statement::SwitchStatement(_)
        ) {
            self.may_have_run();
        }
    }
    pub(super) fn unsupported_stmt(&mut self, stmt: &'a Statement<'a>, why: &str) {
        let this_val = self.frame().this.clone();
        self.make_dirty(&this_val);
        // Any local/captured binding referenced inside an unmodeled loop or
        // statement may be mutated there even when the statement touches no DB.
        struct RefCollector<'s> {
            sem: &'s oxc_semantic::Semantic<'s>,
            syms: Vec<oxc_semantic::SymbolId>,
        }
        impl<'b> oxc_ast_visit::Visit<'b> for RefCollector<'_> {
            fn visit_identifier_reference(&mut self, id: &oxc_ast::ast::IdentifierReference<'b>) {
                if let Some(sym) = id
                    .reference_id
                    .get()
                    .and_then(|r| self.sem.scoping().get_reference(r).symbol_id())
                {
                    self.syms.push(sym);
                }
            }
        }
        let file = self.file();
        let mut collector = RefCollector {
            sem: &self.p.files[file].semantic,
            syms: Vec::new(),
        };
        oxc_ast_visit::Visit::visit_statement(&mut collector, stmt);
        let mut vals = Vec::new();
        for sym in collector.syms {
            if let Some(v) = self.frames.iter().rev().find_map(|f| {
                if f.file != file {
                    return None;
                }
                f.locals
                    .get(&sym)
                    .or_else(|| f.env.as_ref().and_then(|env| env.get(&sym)))
                    .cloned()
            }) {
                vals.push(v);
            }
        }
        for v in &vals {
            self.make_dirty(v);
        }
        let (reaches, refs_arg) = if !self.summarizing.is_empty() {
            let db = self.stmt_reaches_db_in_ctx(stmt, true);
            let (lost, refs_arg) = self.stmt_summary_risk(stmt);
            if lost {
                self.summary_lost = true;
            }
            (db, refs_arg)
        } else {
            (self.stmt_reaches_db(stmt, true), false)
        };
        if reaches {
            self.havoc_all(stmt.span(), why);
        }
        // A `return` in it returns some value the run did not see (#66
        // review): the function's result is not only what the rest returns.
        if returns_in(stmt) {
            self.frame_mut().returns.push(if refs_arg {
                Value::SummaryArg
            } else {
                Value::Unknown
            });
        }
    }
    fn exec_var_decl(&mut self, decl: &'a VariableDeclaration<'a>) {
        for d in &decl.declarations {
            self.pending_name = name_hint(&d.id);
            let value = match &d.init {
                Some(init) => self.eval(init),
                None => Value::Undefined,
            };
            self.pending_name = None;
            self.bind_pattern(&d.id, value);
        }
    }
}

/// Folds alternative branches into nested opaque `IOp::If` operations.
pub(super) fn chain_opaque(site: &ops::Site, mut branches: Vec<Vec<IOp>>) -> Vec<IOp> {
    let mut acc = branches.pop().unwrap_or_default();
    while let Some(then) = branches.pop() {
        acc = vec![IOp::If {
            cond: ICond::Opaque,
            site: site.clone(),
            then,
            otherwise: acc,
        }];
    }
    acc
}

pub(crate) fn strip_parens<'b, 'a>(e: &'b Expression<'a>) -> &'b Expression<'a> {
    match e {
        Expression::ParenthesizedExpression(p) => strip_parens(&p.expression),
        Expression::TSAsExpression(t) => strip_parens(&t.expression),
        Expression::TSNonNullExpression(t) => strip_parens(&t.expression),
        Expression::TSSatisfiesExpression(t) => strip_parens(&t.expression),
        Expression::TSTypeAssertion(t) => strip_parens(&t.expression),
        Expression::TSInstantiationExpression(t) => strip_parens(&t.expression),
        other => other,
    }
}

pub(crate) fn constructor<'a>(class: ClassRef<'a>) -> Option<&'a Function<'a>> {
    class
        .class
        .body
        .body
        .iter()
        .find_map(|element| match element {
            ClassElement::MethodDefinition(m)
                if m.kind == MethodDefinitionKind::Constructor && m.value.body.is_some() =>
            {
                Some(&*m.value)
            }
            _ => None,
        })
}

/// The name of `object.name` or `object['name']`.
pub(crate) fn prop_name<'a>(m: &MemberExpression<'a>) -> Option<&'a str> {
    m.static_property_name().and_then(|s| s.as_str())
}

/// The static name of a property key.
pub(crate) fn key_name(key: &PropertyKey<'_>) -> Option<String> {
    key.static_name()
        .and_then(|n| n.into_cow_str())
        .map(|c| c.into_owned())
}

pub(crate) fn lower_first(name: &str) -> String {
    let mut chars = name.chars();
    match chars.next() {
        Some(first) => first.to_lowercase().chain(chars).collect(),
        None => String::new(),
    }
}

pub(super) fn is_bounded_array_val(v: &Value<'_>) -> bool {
    matches!(v, Value::Array(_))
        || matches!(v, Value::OneOf(alts) if !alts.is_empty() && alts.len() <= 8 && alts.iter().all(|a| matches!(a, Value::Array(_))))
}

fn same_plain_value(a: &Value<'_>, b: &Value<'_>) -> bool {
    match (a, b) {
        (Value::Unknown, Value::Unknown)
        | (Value::Undefined, Value::Undefined)
        | (Value::Null, Value::Null)
        | (Value::Missing, Value::Missing)
        | (Value::RandomId, Value::RandomId)
        | (Value::DefinedScalar, Value::DefinedScalar) => true,
        (Value::Bool(x), Value::Bool(y)) => x == y,
        (Value::Num(x), Value::Num(y)) => x.to_bits() == y.to_bits(),
        (Value::Str(x), Value::Str(y)) => x == y,
        (Value::Name(x), Value::Name(y)) => x == y,
        (Value::Status(x), Value::Status(y)) => x == y,
        (Value::Number(x), Value::Number(y)) => x == y,
        (Value::Decimal(x), Value::Decimal(y)) => {
            std::rc::Rc::ptr_eq(x, y) || same_plain_value(x, y)
        }
        (Value::Mutable(x), Value::Mutable(y)) => x == y,
        (Value::Array(x), Value::Array(y)) => {
            std::rc::Rc::ptr_eq(x, y)
                || (x.len() == y.len()
                    && x.iter().zip(y.iter()).all(|(u, v)| same_plain_value(u, v)))
        }
        (Value::Object(x), Value::Object(y)) => {
            std::rc::Rc::ptr_eq(x, y)
                || (x.opaque == y.opaque
                    && x.absent == y.absent
                    && x.props.len() == y.props.len()
                    && x.props.iter().all(|(k, vx)| {
                        y.props
                            .iter()
                            .any(|(ky, vy)| ky == k && same_plain_value(vx, vy))
                    }))
        }
        _ => a.same(b),
    }
}

pub(super) fn dedup_array_oneof<'a>(values: Vec<Value<'a>>) -> Value<'a> {
    let mut flat = Vec::new();
    for v in values {
        match v {
            Value::OneOf(alts) => flat.extend(alts.iter().cloned()),
            other => flat.push(other),
        }
    }
    let mut distinct: Vec<Value<'a>> = Vec::new();
    for v in flat {
        if !distinct.iter().any(|d| same_plain_value(d, &v)) {
            distinct.push(v);
        }
    }
    match distinct.len() {
        0 => Value::Unknown,
        1 => distinct.pop().unwrap_or(Value::Unknown),
        2..=8 => Value::OneOf(std::rc::Rc::new(distinct)),
        _ => Value::Unknown,
    }
}

pub(super) fn merge_array_values<'a>(
    ex: &mut Extractor<'_, 'a>,
    a: Value<'a>,
    b: Value<'a>,
) -> Value<'a> {
    if is_bounded_array_val(&a) && is_bounded_array_val(&b) {
        return dedup_array_oneof(vec![a, b]);
    }
    ex.merge(a, b)
}
