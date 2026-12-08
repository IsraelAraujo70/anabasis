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
mod primitive;
mod resolve;

pub(crate) use ambient::AmbientStore;
pub(crate) use call::{MAX_CALLEES, one_of};

use oxc_ast::ast::{
    ClassElement, Expression, Function, MemberExpression, MethodDefinitionKind, PropertyKey,
    Statement, VariableDeclaration,
};
use oxc_span::GetSpan;

use super::ops::{self, ICond, IOp};
use super::value::{ClassRef, CondStr, MAX_COND_LEAVES, Value};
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
            // Early-return guard: preserve conditional string returns inside a
            // callee AND narrow `!x` / `x == null` nullable locals (`Guarded`
            // or `OneOf` containing nullish) in the continuation.
            let (early_narrow_sym, early_prim_names, early_typeof_syms) = if self.loops == 0
                && i + 1 < stmts.len()
                && let Statement::IfStatement(s) = &stmts[i]
                && s.alternate.is_none()
                && is_unconditional_return_or_throw(&s.consequent)
            {
                (
                    self.nullish_guard_sym(&s.test),
                    self.typeof_primitive_guard_names(&s.test),
                    self.typeof_primitive_syms(&s.test, false),
                )
            } else {
                (None, Vec::new(), Vec::new())
            };
            if self.loops == 0
                && i + 1 < stmts.len()
                && let Statement::IfStatement(s) = &stmts[i]
                && s.alternate.is_none()
                && ((self.frames.len() > 1 && is_single_return_stmt(&s.consequent))
                    || ((early_narrow_sym.is_some()
                        || !early_prim_names.is_empty()
                        || !early_typeof_syms.is_empty())
                        && is_unconditional_return_or_throw(&s.consequent)))
            {
                let before_dirty = self.dirty.clone();
                let before_prims = self.primitive_names.clone();
                let test = match self.eval(&s.test) {
                    Value::AmbientCtx(_) => Value::Bool(true),
                    test => test,
                };
                if let Value::Bool(b) = test {
                    if b {
                        self.exec(&s.consequent);
                        return;
                    }
                    continue;
                }
                let cond = self.to_cond(&test);
                let before_locals = self.frame().locals.clone();
                let before_returns = self.frame().returns.len();
                let exit = self.frame().exit;
                let clock = self.clock;
                let then_ops = self.capture(|x| x.exec(&s.consequent));
                let then_returns: Vec<Value<'a>> =
                    self.frame_mut().returns.drain(before_returns..).collect();
                self.frame_mut().locals = before_locals;
                self.dirty = before_dirty;
                self.primitive_names = before_prims;
                for name in early_prim_names {
                    self.primitive_names.insert(name);
                }
                if !early_typeof_syms.is_empty() {
                    self.narrow_primitive_syms(&early_typeof_syms);
                }
                if let Some((sym, narrowed, prim)) = early_narrow_sym {
                    self.frame_mut().locals.insert(sym, narrowed);
                    if let Some(p) = prim {
                        self.primitive_names.insert(p);
                    }
                }
                self.clock = clock;
                let rest_ops = self.capture(|x| x.exec_seq(&stmts[i + 1..]));
                let rest_returns: Vec<Value<'a>> =
                    self.frame_mut().returns.drain(before_returns..).collect();
                if let (Some(then_prefix), Some(rest_prefix)) = (
                    pure_exit_prefix(&then_ops, exit),
                    pure_exit_prefix(&rest_ops, exit),
                ) && then_returns.len() == 1
                    && rest_returns.len() == 1
                    && let (Some(cs_then), Some(cs_rest)) = (
                        CondStr::from_value(&then_returns[0]),
                        CondStr::from_value(&rest_returns[0]),
                    )
                    && let Some(branch) =
                        CondStr::branch(cond.clone(), cs_then, cs_rest, MAX_COND_LEAVES)
                {
                    if !then_prefix.is_empty() || !rest_prefix.is_empty() {
                        let site = self.site(s.span);
                        self.emit(IOp::If {
                            cond,
                            site,
                            then: then_prefix,
                            otherwise: rest_prefix,
                        });
                    }
                    let combined = match branch.as_ref() {
                        CondStr::Leaf(val) => Value::Str(val.clone()),
                        _ => Value::CondStr(branch),
                    };
                    self.frame_mut().returns.push(combined);
                    self.emit(IOp::Exit(exit));
                    return;
                }
                self.frame_mut().returns.extend(then_returns);
                self.frame_mut().returns.extend(rest_returns);
                if !then_ops.is_empty() || !rest_ops.is_empty() {
                    let site = self.site(s.span);
                    self.emit(IOp::If {
                        cond,
                        site,
                        then: then_ops,
                        otherwise: rest_ops,
                    });
                }
                return;
            }
            // Split `const x = cond ? await a() : await b(); rest` across its
            // two branches so each branch preserves its own row identity/bind
            // rather than merging into an opaque `OneOf`.
            if i + 1 < stmts.len()
                && stmts.len() - i <= 50
                && self.choices.depth < 3
                && self.summarizing.is_empty()
                && let Statement::VariableDeclaration(d) = &stmts[i]
                && d.declarations.len() == 1
                && let Some(init) = &d.declarations[0].init
                && let oxc_ast::ast::Expression::ConditionalExpression(c) = strip_parens(init)
                && d.declarations[0].id.get_binding_identifier().is_some()
                && (expr_has_await(&c.consequent) || expr_has_await(&c.alternate))
            {
                let test = self.eval(&c.test);
                if let Value::Bool(b) = test {
                    let chosen = if b { &c.consequent } else { &c.alternate };
                    let v = self.eval(chosen);
                    self.bind_pattern(&d.declarations[0].id, v);
                    self.may_have_run();
                    continue;
                }
                let cond = self.to_cond(&test);
                let before_locals = self.frame().locals.clone();
                let before_dirty = self.dirty.clone();
                let before_prims = self.primitive_names.clone();
                let clock = self.clock;
                self.choices.depth += 1;
                let then_ops = self.capture(|x| {
                    let v = x.eval(&c.consequent);
                    x.bind_pattern(&d.declarations[0].id, v);
                    x.may_have_run();
                    x.exec_seq(&stmts[i + 1..]);
                });
                self.frame_mut().locals = before_locals;
                self.dirty = before_dirty;
                self.primitive_names = before_prims;
                self.clock = clock;
                let else_ops = self.capture(|x| {
                    let v = x.eval(&c.alternate);
                    x.bind_pattern(&d.declarations[0].id, v);
                    x.may_have_run();
                    x.exec_seq(&stmts[i + 1..]);
                });
                self.choices.depth -= 1;
                if !then_ops.is_empty() || !else_ops.is_empty() {
                    let site = self.site(d.span);
                    self.emit(IOp::If {
                        cond,
                        site,
                        then: then_ops,
                        otherwise: else_ops,
                    });
                }
                return;
            }
            // When a variable declaration binds a `Value::CondStr`, split the
            // continuation along its decision tree so downstream `if`/`switch`
            // tests correlate across branches.
            if i + 1 < stmts.len()
                && self.choices.depth < 3
                && let Statement::VariableDeclaration(d) = &stmts[i]
            {
                self.exec_var_decl(d);
                self.may_have_run();
                let file = self.file();
                let cond_binding = d.declarations.iter().find_map(|decl| {
                    let id = decl.id.get_binding_identifier()?;
                    let sym = id.symbol_id.get()?;
                    if let Some(Value::CondStr(tree)) = self.frame().locals.get(&sym)
                        && cond_str_has_concrete_cond(tree)
                        && self.sym_tested_in_stmts(file, sym, &stmts[i + 1..])
                    {
                        Some((sym, tree.clone()))
                    } else {
                        None
                    }
                });
                if let Some((sym, tree)) = cond_binding {
                    self.choices.depth += 1;
                    self.exec_cond_str_split(sym, &tree, &stmts[i + 1..], d.span);
                    self.choices.depth -= 1;
                    return;
                }
                continue;
            }
            self.exec(&stmts[i]);
        }
    }

    /// Collects `Name`s proven to be JS primitives (`string` or `number`) when
    /// `test` evaluates to `false` (e.g. `typeof x !== 'string' || ...`).
    fn typeof_primitive_guard_names(
        &self,
        test: &'a oxc_ast::ast::Expression<'a>,
    ) -> Vec<super::ops::Name> {
        let mut out = Vec::new();
        fn typeof_prim_name<'a>(
            ex: &Extractor<'_, 'a>,
            e: &'a oxc_ast::ast::Expression<'a>,
        ) -> Option<super::ops::Name> {
            let oxc_ast::ast::Expression::BinaryExpression(b) = strip_parens(e) else {
                return None;
            };
            if !matches!(
                b.operator,
                oxc_ast::ast::BinaryOperator::Inequality
                    | oxc_ast::ast::BinaryOperator::StrictInequality
            ) {
                return None;
            }
            let (unary, lit) = match (strip_parens(&b.left), strip_parens(&b.right)) {
                (
                    oxc_ast::ast::Expression::UnaryExpression(u),
                    oxc_ast::ast::Expression::StringLiteral(s),
                )
                | (
                    oxc_ast::ast::Expression::StringLiteral(s),
                    oxc_ast::ast::Expression::UnaryExpression(u),
                ) if u.operator == oxc_ast::ast::UnaryOperator::Typeof => (u, s),
                _ => return None,
            };
            if matches!(lit.value.as_str(), Some("string" | "number" | "boolean"))
                && let oxc_ast::ast::Expression::Identifier(id) = strip_parens(&unary.argument)
                && let Some(sym) = ex.symbol_of(ex.file(), id)
                && let Some(Value::Name(n)) = ex.frame().locals.get(&sym)
            {
                Some(n.clone())
            } else {
                None
            }
        }
        fn collect_and_same<'a>(
            ex: &Extractor<'_, 'a>,
            e: &'a oxc_ast::ast::Expression<'a>,
        ) -> Option<super::ops::Name> {
            match strip_parens(e) {
                oxc_ast::ast::Expression::LogicalExpression(l)
                    if l.operator == oxc_ast::ast::LogicalOperator::And =>
                {
                    let a = collect_and_same(ex, &l.left)?;
                    let b = collect_and_same(ex, &l.right)?;
                    (a == b).then_some(a)
                }
                other => typeof_prim_name(ex, other),
            }
        }
        fn collect<'a>(
            ex: &Extractor<'_, 'a>,
            e: &'a oxc_ast::ast::Expression<'a>,
            out: &mut Vec<super::ops::Name>,
        ) {
            match strip_parens(e) {
                oxc_ast::ast::Expression::LogicalExpression(l)
                    if l.operator == oxc_ast::ast::LogicalOperator::Or =>
                {
                    collect(ex, &l.left, out);
                    collect(ex, &l.right, out);
                }
                other => {
                    if let Some(n) = collect_and_same(ex, other) {
                        out.push(n);
                    }
                }
            }
        }
        collect(self, test, &mut out);
        out
    }

    fn nullish_guard_sym(
        &self,
        test: &'a oxc_ast::ast::Expression<'a>,
    ) -> Option<(oxc_semantic::SymbolId, Value<'a>, Option<super::ops::Name>)> {
        let id = match strip_parens(test) {
            oxc_ast::ast::Expression::UnaryExpression(u)
                if u.operator == oxc_ast::ast::UnaryOperator::LogicalNot =>
            {
                match strip_parens(&u.argument) {
                    oxc_ast::ast::Expression::Identifier(id) => id,
                    _ => return None,
                }
            }
            oxc_ast::ast::Expression::BinaryExpression(b)
                if matches!(
                    b.operator,
                    oxc_ast::ast::BinaryOperator::Equality
                        | oxc_ast::ast::BinaryOperator::StrictEquality
                ) =>
            {
                match (strip_parens(&b.left), strip_parens(&b.right)) {
                    (
                        oxc_ast::ast::Expression::Identifier(id),
                        oxc_ast::ast::Expression::NullLiteral(_),
                    )
                    | (
                        oxc_ast::ast::Expression::NullLiteral(_),
                        oxc_ast::ast::Expression::Identifier(id),
                    ) => id,
                    _ => return None,
                }
            }
            _ => return None,
        };
        let sym = self.symbol_of(self.file(), id)?;
        let val = self.frame().locals.get(&sym)?;
        match val {
            Value::Guarded {
                value,
                fallback,
                prim,
                ..
            } if matches!(fallback.as_ref(), Value::Null | Value::Undefined) => {
                Some((sym, (**value).clone(), prim.clone()))
            }
            Value::OneOf(alts)
                if alts
                    .iter()
                    .any(|a| matches!(a, Value::Null | Value::Undefined)) =>
            {
                let non_null: Vec<Value<'a>> = alts
                    .iter()
                    .filter(|a| !matches!(a, Value::Null | Value::Undefined))
                    .cloned()
                    .collect();
                if non_null.is_empty() {
                    None
                } else {
                    Some((sym, call::one_of(non_null), None))
                }
            }
            _ => None,
        }
    }

    fn sym_tested_in_stmts(
        &self,
        file: crate::project::FileId,
        sym: oxc_semantic::SymbolId,
        stmts: &'a [Statement<'a>],
    ) -> bool {
        fn expr_uses_sym(
            ex: &Extractor<'_, '_>,
            file: crate::project::FileId,
            sym: oxc_semantic::SymbolId,
            e: &oxc_ast::ast::Expression<'_>,
        ) -> bool {
            match strip_parens(e) {
                oxc_ast::ast::Expression::Identifier(id) => ex.symbol_of(file, id) == Some(sym),
                oxc_ast::ast::Expression::BinaryExpression(b) => {
                    expr_uses_sym(ex, file, sym, &b.left) || expr_uses_sym(ex, file, sym, &b.right)
                }
                oxc_ast::ast::Expression::LogicalExpression(l) => {
                    expr_uses_sym(ex, file, sym, &l.left) || expr_uses_sym(ex, file, sym, &l.right)
                }
                oxc_ast::ast::Expression::UnaryExpression(u) => {
                    expr_uses_sym(ex, file, sym, &u.argument)
                }
                _ => false,
            }
        }
        stmts.iter().any(|s| match s {
            Statement::IfStatement(i) => expr_uses_sym(self, file, sym, &i.test),
            Statement::SwitchStatement(sw) => expr_uses_sym(self, file, sym, &sw.discriminant),
            _ => false,
        })
    }

    fn exec_cond_str_split(
        &mut self,
        sym: oxc_semantic::SymbolId,
        node: &CondStr,
        rest: &'a [Statement<'a>],
        span: oxc_span::Span,
    ) {
        match node {
            CondStr::Leaf(s) => {
                self.frame_mut().locals.insert(sym, Value::Str(s.clone()));
                self.exec_seq(rest);
            }
            CondStr::Branch {
                cond,
                then,
                otherwise,
            } => {
                let before = self.frame().locals.clone();
                let before_dirty = self.dirty.clone();
                let before_db_props = self.process_db.written_props.clone();
                let before_db_any = self.process_db.written_any_prop;
                let before_non_db_props = self.process_db.non_db_written_props.clone();
                let before_non_db_any = self.process_db.non_db_written_any_prop;
                let before_epoch = self.process_db.written_epoch;
                let clock = self.clock;
                let then_ops = self.capture(|x| x.exec_cond_str_split(sym, then, rest, span));
                let after_then = self.frame().locals.clone();
                let then_dirty = self.dirty.clone();
                let then_db_props = self.process_db.written_props.clone();
                let then_db_any = self.process_db.written_any_prop;
                let then_non_db_props = self.process_db.non_db_written_props.clone();
                let then_non_db_any = self.process_db.non_db_written_any_prop;
                let then_epoch = self.process_db.written_epoch;
                let clock_then = self.clock;
                self.frame_mut().locals = before;
                self.dirty = before_dirty;
                self.process_db.written_props = before_db_props;
                self.process_db.written_any_prop = before_db_any;
                self.process_db.non_db_written_props = before_non_db_props;
                self.process_db.non_db_written_any_prop = before_non_db_any;
                self.process_db.written_epoch = before_epoch;
                self.clock = clock;
                let else_ops = self.capture(|x| x.exec_cond_str_split(sym, otherwise, rest, span));
                let after_else = self.frame().locals.clone();
                self.dirty.extend(then_dirty);
                self.process_db.written_props.extend(then_db_props);
                self.process_db.written_any_prop |= then_db_any;
                self.process_db
                    .non_db_written_props
                    .extend(then_non_db_props);
                self.process_db.non_db_written_any_prop |= then_non_db_any;
                self.process_db.written_epoch = self.process_db.written_epoch.max(then_epoch);
                let mut merged = after_else;
                let syms: Vec<_> = merged.keys().chain(after_then.keys()).copied().collect();
                for s in syms {
                    let a = merged.get(&s).cloned().unwrap_or(Value::Undefined);
                    let b = after_then.get(&s).cloned().unwrap_or(Value::Undefined);
                    let v = self.merge(a, b);
                    merged.insert(s, v);
                }
                self.frame_mut().locals = merged;
                self.clock = self.clock.max(clock_then);
                if !then_ops.is_empty() || !else_ops.is_empty() {
                    let site = self.site(span);
                    self.emit(IOp::If {
                        cond: cond.clone(),
                        site,
                        then: then_ops,
                        otherwise: else_ops,
                    });
                }
            }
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
                let then_prim_syms = self.typeof_primitive_syms(&s.test, true);
                let else_prim_syms = self.typeof_primitive_syms(&s.test, false);
                let saved_arrays: Vec<(oxc_semantic::SymbolId, Value<'a>)> = self
                    .frame()
                    .locals
                    .iter()
                    .filter(|(_, v)| is_bounded_array_val(v))
                    .map(|(&sym, v)| (sym, v.clone()))
                    .collect();
                let before_db_props = if self.process_db.written_props.is_empty() {
                    std::collections::HashSet::new()
                } else {
                    self.process_db.written_props.clone()
                };
                let before_db_any = self.process_db.written_any_prop;
                let before_non_db_props = if self.process_db.non_db_written_props.is_empty() {
                    std::collections::HashSet::new()
                } else {
                    self.process_db.non_db_written_props.clone()
                };
                let before_non_db_any = self.process_db.non_db_written_any_prop;
                let before_epoch = self.process_db.written_epoch;
                let then = self.capture(|x| {
                    let saved = x.narrow_primitive_syms(&then_prim_syms);
                    x.with_narrowing(on_then, |x| x.exec(&s.consequent));
                    for (sym, old) in saved {
                        x.frame_mut().locals.insert(sym, old);
                    }
                });
                let then_db_props = if self.process_db.written_props.is_empty() {
                    std::collections::HashSet::new()
                } else {
                    std::mem::replace(&mut self.process_db.written_props, before_db_props)
                };
                let then_db_any = std::mem::replace(&mut self.process_db.written_any_prop, before_db_any);
                let then_non_db_props = if self.process_db.non_db_written_props.is_empty() {
                    std::collections::HashSet::new()
                } else {
                    std::mem::replace(&mut self.process_db.non_db_written_props, before_non_db_props)
                };
                let then_non_db_any = std::mem::replace(&mut self.process_db.non_db_written_any_prop, before_non_db_any);
                let then_epoch = std::mem::replace(&mut self.process_db.written_epoch, before_epoch);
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
                        let saved = x.narrow_primitive_syms(&else_prim_syms);
                        x.with_narrowing(on_else, |x| x.exec(alt));
                        for (sym, old) in saved {
                            x.frame_mut().locals.insert(sym, old);
                        }
                    }
                });
                if !then_db_props.is_empty() {
                    self.process_db.written_props.extend(then_db_props);
                }
                self.process_db.written_any_prop |= then_db_any;
                if !then_non_db_props.is_empty() {
                    self.process_db.non_db_written_props.extend(then_non_db_props);
                }
                self.process_db.non_db_written_any_prop |= then_non_db_any;
                self.process_db.written_epoch = self.process_db.written_epoch.max(then_epoch);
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
        (
            Value::Guarded {
                cond: ca,
                value: va,
                fallback: fa,
                prim: pa,
            },
            Value::Guarded {
                cond: cb,
                value: vb,
                fallback: fb,
                prim: pb,
            },
        ) => ca == cb && pa == pb && same_plain_value(va, vb) && same_plain_value(fa, fb),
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

fn cond_str_has_concrete_cond(node: &CondStr) -> bool {
    match node {
        CondStr::Leaf(_) => false,
        CondStr::Branch {
            cond,
            then,
            otherwise,
        } => {
            !matches!(cond, ICond::Opaque)
                || cond_str_has_concrete_cond(then)
                || cond_str_has_concrete_cond(otherwise)
        }
    }
}

pub(super) fn expr_has_await(e: &oxc_ast::ast::Expression<'_>) -> bool {
    struct Find {
        found: bool,
    }
    impl<'a> oxc_ast_visit::Visit<'a> for Find {
        fn visit_await_expression(&mut self, _: &oxc_ast::ast::AwaitExpression<'a>) {
            self.found = true;
        }
        fn visit_function(&mut self, _: &oxc_ast::ast::Function<'a>, _: oxc_semantic::ScopeFlags) {}
        fn visit_arrow_function_expression(
            &mut self,
            _: &oxc_ast::ast::ArrowFunctionExpression<'a>,
        ) {
        }
    }
    let mut f = Find { found: false };
    oxc_ast_visit::Visit::visit_expression(&mut f, e);
    f.found
}

fn is_unconditional_return_or_throw(stmt: &Statement<'_>) -> bool {
    match stmt {
        Statement::ReturnStatement(_) | Statement::ThrowStatement(_) => true,
        Statement::BlockStatement(b) => b.body.last().is_some_and(is_unconditional_return_or_throw),
        _ => false,
    }
}

fn is_single_return_stmt(stmt: &Statement<'_>) -> bool {
    let ret = match stmt {
        Statement::ReturnStatement(r) => r,
        Statement::BlockStatement(b) => match b.body.as_slice() {
            [Statement::ReturnStatement(r)] => r,
            _ => return false,
        },
        _ => return false,
    };
    let Some(arg) = &ret.argument else {
        return false;
    };
    fn is_str_expr(e: &oxc_ast::ast::Expression<'_>) -> bool {
        match strip_parens(e) {
            oxc_ast::ast::Expression::StringLiteral(_) => true,
            oxc_ast::ast::Expression::ConditionalExpression(c) => {
                is_str_expr(&c.consequent) && is_str_expr(&c.alternate)
            }
            _ => false,
        }
    }
    is_str_expr(arg)
}

/// If `ops` ends with `IOp::Exit(exit)` and every earlier op only performs
/// optional throws (no database operations, calls, loops, or other exits),
/// returns those preceding throw-only ops.
fn pure_exit_prefix(ops: &[IOp], exit: u32) -> Option<Vec<IOp>> {
    fn throws_only(ops: &[IOp]) -> bool {
        ops.iter().all(|op| match op {
            IOp::Throw { .. } => true,
            IOp::If {
                then, otherwise, ..
            } => throws_only(then) && throws_only(otherwise),
            _ => false,
        })
    }
    let (last, prefix) = ops.split_last()?;
    if !matches!(last, IOp::Exit(e) if *e == exit) {
        return None;
    }
    throws_only(prefix).then(|| prefix.to_vec())
}
