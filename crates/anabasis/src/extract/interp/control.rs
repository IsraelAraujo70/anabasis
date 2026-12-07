//! Control-flow statements: `switch`, `for ... of`, and `try`/`catch`.

use std::rc::Rc;

use oxc_ast::ast::{
    ArrowFunctionExpression, AssignmentTarget, BindingPattern, CatchClause, ForOfStatement,
    ForStatement, ForStatementInit, ForStatementLeft, Function, Statement, SwitchStatement,
    TryStatement, VariableDeclaration,
};

use super::super::ops::{self, ICond, IOp, Name};
use super::super::value::{RowVal, Value};
use super::super::{BindKind, BreakKind, Breakable, Extractor};
use super::bind::has_default;

impl<'p, 'a> Extractor<'p, 'a> {
    pub(super) fn exec_switch(&mut self, s: &'a SwitchStatement<'a>) {
        let labels = std::mem::take(&mut self.labels);
        let disc = self.eval(&s.discriminant);
        let exit = self.fresh_id();
        self.frame_mut().breakables.push(Breakable {
            exit,
            kind: BreakKind::Switch,
            labels,
        });
        // Constant discriminant fast path: when `disc` and every tested case
        // before a match are concrete primitives without side effects, execute
        // only the matching arm (falling through until break/return/throw).
        let is_const_prim = |v: &Value<'a>| {
            matches!(
                v,
                Value::Str(_) | Value::Num(_) | Value::Bool(_) | Value::Null | Value::Undefined
            )
        };
        if is_const_prim(&disc) {
            let mut default_idx: Option<usize> = None;
            let mut matched_idx: Option<usize> = None;
            let mut all_const = true;
            for (i, case) in s.cases.iter().enumerate() {
                let Some(t) = &case.test else {
                    default_idx = Some(i);
                    continue;
                };
                if super::expr::expr_has_side_effect(t) {
                    all_const = false;
                    break;
                }
                let tv = self.eval(t);
                if !is_const_prim(&tv) {
                    all_const = false;
                    break;
                }
                let eq = match (&disc, &tv) {
                    (Value::Str(a), Value::Str(b)) => a == b,
                    (Value::Num(a), Value::Num(b)) => a == b,
                    (Value::Bool(a), Value::Bool(b)) => a == b,
                    (Value::Null, Value::Null) | (Value::Undefined, Value::Undefined) => true,
                    _ => false,
                };
                if eq {
                    matched_idx = Some(i);
                    break;
                }
            }
            if all_const {
                if let Some(start_i) = matched_idx.or(default_idx) {
                    let body = self.capture(|x| {
                        for next in &s.cases[start_i..] {
                            x.exec_block(&next.consequent);
                            if stmt_ends_case(next.consequent.last()) {
                                break;
                            }
                        }
                    });
                    let site = self.site(s.cases[start_i].span);
                    self.frame_mut().breakables.pop();
                    self.block.extend(ops::eliminate_exits(body, exit, &site));
                    return;
                }
                self.frame_mut().breakables.pop();
                return;
            }
        }
        let saved_arrays: Vec<(oxc_semantic::SymbolId, Value<'a>)> = self
            .frame()
            .locals
            .iter()
            .filter(|(_, v)| super::is_bounded_array_val(v))
            .map(|(&s, v)| (s, v.clone()))
            .collect();
        let mut arm_arrays: Vec<Vec<(oxc_semantic::SymbolId, Value<'a>)>> = Vec::new();
        let mut arms = Vec::new();
        for i in 0..s.cases.len() {
            for (sym, val) in &saved_arrays {
                self.frame_mut().locals.insert(*sym, val.clone());
            }
            let case = &s.cases[i];
            let mut narrowing = None;
            let cond = case.test.as_ref().map(|t| {
                let test = self.eval(t);
                narrowing = self.narrowing(&s.discriminant, &disc, &test);
                self.equality(&disc, &test, true)
            });
            let body = self.capture(|x| {
                x.with_narrowing(narrowing, |x| {
                    // Fall through into the following cases until a case
                    // that always leaves: what follows it never runs.
                    for next in &s.cases[i..] {
                        x.exec_block(&next.consequent);
                        if stmt_ends_case(next.consequent.last()) {
                            break;
                        }
                    }
                })
            });
            if !saved_arrays.is_empty() {
                let snap: Vec<_> = saved_arrays
                    .iter()
                    .filter_map(|(sym, _)| self.frame().locals.get(sym).cloned().map(|v| (*sym, v)))
                    .collect();
                arm_arrays.push(snap);
            }
            let site = self.site(case.span);
            let body = ops::eliminate_exits(body, exit, &site);
            arms.push((cond, site, body));
        }
        self.frame_mut().breakables.pop();
        if !saved_arrays.is_empty() {
            let has_default = s.cases.iter().any(|c| c.test.is_none());
            for (sym, orig) in &saved_arrays {
                let mut merged: Option<Value<'a>> = if has_default {
                    None
                } else {
                    Some(orig.clone())
                };
                for snap in &arm_arrays {
                    if let Some((_, v)) = snap.iter().find(|(s, _)| s == sym) {
                        merged = Some(match merged {
                            None => v.clone(),
                            Some(prev) => super::merge_array_values(self, prev, v.clone()),
                        });
                    }
                }
                if let Some(m) = merged {
                    self.frame_mut().locals.insert(*sym, m);
                }
            }
        }
        let mut chain = arms
            .iter()
            .find(|(cond, _, _)| cond.is_none())
            .map(|(_, _, body)| body.clone())
            .unwrap_or_default();
        for (cond, site, body) in arms.into_iter().rev() {
            let Some(cond) = cond else { continue };
            chain = vec![IOp::If {
                cond,
                site,
                then: body,
                otherwise: chain,
            }];
        }
        self.block.extend(chain);
    }
    pub(super) fn exec_for_of(&mut self, s: &'a ForOfStatement<'a>) {
        self.loops += 1;
        let saved_loop = self.current_loop;
        self.loop_seq += 1;
        self.current_loop = self.loop_seq;
        let labels = std::mem::take(&mut self.labels);
        let source = self.eval(&s.right);
        // A constant array (or finite `OneOf` of constant arrays): one body per
        // element, in order. A `break` or `continue` ends its iteration, and the
        // iterations after it may run or not: more runs than the code has, never
        // fewer.
        let unroll_left = match &s.left {
            ForStatementLeft::VariableDeclaration(d) => d.declarations.first().map(|d| Ok(&d.id)),
            other => other.as_assignment_target().map(Err),
        };
        if let Value::Array(items) = &source
            && items.len() <= super::lookup::MAX_UNROLL
            && let Some(left_decl) = unroll_left
        {
            self.unroll_for_of_items(s, items, left_decl, &labels);
        } else if let Value::OneOf(alts) = &source
            && !alts.is_empty()
            && alts.len() <= 8
            && alts.iter().all(
                |a| matches!(a, Value::Array(items) if items.len() <= super::lookup::MAX_UNROLL),
            )
            && let Some(left_decl) = unroll_left
        {
            let alts = alts.clone();
            self.alternatives(s.span, &alts, |x, alt| {
                if let Value::Array(items) = alt {
                    x.unroll_for_of_items(s, &items, left_decl, &labels);
                }
                Value::Undefined
            });
        } else if let Value::Mutable(id) = &source
            && !self.process_db.containers.contains(id)
            && !self.process_db.class_containers.contains(id)
            && !self.summary_arg_containers.contains(id)
            && let Some(Some(elems)) = self.process_db.pushed_arrays.get(id).cloned()
            && !elems.is_empty()
            && elems.len() <= 24
            && let Some(left_decl) = unroll_left
        {
            let bind = self.new_bind(BindKind::Element, None, Some("each".to_owned()), None);
            let exit = self.fresh_id();
            self.frame_mut().breakables.push(Breakable {
                exit,
                kind: BreakKind::Loop,
                labels,
            });
            self.clock += 1;
            let body = self.capture(|x| {
                x.alternatives(s.span, &elems, |x, elem| {
                    match left_decl {
                        Ok(pattern) => x.bind_pattern(pattern, elem),
                        Err(target) => x.assign_target(target, &elem, s.span),
                    }
                    x.exec(&s.body);
                    Value::Undefined
                });
            });
            self.clock += 1;
            self.frame_mut().breakables.pop();
            let site = self.site(s.span);
            let body = ops::eliminate_exits(body, exit, &site);
            if !body.is_empty() {
                self.emit(IOp::ForEach {
                    source: None,
                    bind,
                    site,
                    body,
                });
            }
        } else {
            if matches!(source, Value::Array(_)) {
                self.make_dirty(&source);
            }
            let (source_bind, entity, has_status, nums) = match &source {
                Value::Rows {
                    bind,
                    entity,
                    has_status,
                    nums,
                } => (Some(*bind), Some(*entity), *has_status, nums.clone()),
                _ => (None, None, false, Rc::default()),
            };
            let pattern = match &s.left {
                ForStatementLeft::VariableDeclaration(d) => d.declarations.first().map(|d| &d.id),
                _ => None,
            };
            let base = match pattern {
                Some(BindingPattern::BindingIdentifier(id)) => Some(id.name.as_str().to_owned()),
                _ if source_bind.is_none() => Some("each".to_owned()),
                _ => None,
            };
            let bind = self.new_bind(BindKind::Element, entity, base, source_bind);
            let element = match entity {
                Some(entity) => Value::Row(Rc::new(RowVal {
                    bind,
                    entity,
                    row: ops::IRow::All,
                    has_status,
                    nums,
                    written_epoch: self.process_db.written_epoch,
                    created_fields: None,
                })),
                None if self.value_reaches_db_in_ctx(&source) => {
                    Value::Reaching(Rc::new(vec![source]))
                }
                None if self.has_summary_arg(&source) => Value::SummaryArg,
                None if let Value::Mutable(id) = source => {
                    let index_written = self.process_db.written_any_prop
                        || self.shared_db.any_prop
                        || self
                            .process_db
                            .written_props
                            .iter()
                            .chain(&self.shared_db.props)
                            .any(|k| !k.is_empty() && k.bytes().all(|b| b.is_ascii_digit()));
                    if self.process_db.containers.contains(&id) || index_written {
                        self.mutable_member(id, None)
                    } else {
                        Value::Mutable(id)
                    }
                }
                None => Value::Name(Name::bind(bind)),
            };
            if let Some(pattern) = pattern {
                self.bind_pattern(pattern, element);
            } else if let Some(target) = s.left.as_assignment_target() {
                self.assign_target(target, &element, s.span);
            }
            let exit = self.fresh_id();
            self.frame_mut().breakables.push(Breakable {
                exit,
                kind: BreakKind::Loop,
                labels,
            });
            // A clock read before the loop is older than every iteration but the
            // first, and one in the body older than what follows the loop.
            self.clock += 1;
            let body = self.capture(|x| x.exec(&s.body));
            self.clock += 1;
            self.frame_mut().breakables.pop();
            let site = self.site(s.span);
            let body = ops::eliminate_exits(body, exit, &site);
            if !body.is_empty() {
                self.emit(IOp::ForEach {
                    source: source_bind,
                    bind,
                    site,
                    body,
                });
            }
        }
        self.current_loop = saved_loop;
        self.loops -= 1;
    }

    fn unroll_for_of_items(
        &mut self,
        s: &'a ForOfStatement<'a>,
        items: &[Value<'a>],
        left_decl: Result<&'a BindingPattern<'a>, &'a AssignmentTarget<'a>>,
        labels: &[String],
    ) {
        let mut iterations = Vec::new();
        for item in items.iter() {
            match left_decl {
                Ok(pat) => self.bind_pattern(pat, item.clone()),
                Err(target) => self.assign_target(target, item, s.span),
            }
            let exit = self.fresh_id();
            self.frame_mut().breakables.push(Breakable {
                exit,
                kind: BreakKind::Loop,
                labels: labels.to_vec(),
            });
            // Every iteration is later than what came before it.
            self.clock += 1;
            let body = self.capture(|x| x.exec(&s.body));
            self.frame_mut().breakables.pop();
            iterations.push((body, exit));
        }
        // An iteration that may exit (`break`, or `continue` on the
        // last element) may end the loop: what follows it is optional.
        let site = self.site(s.span);
        let mut rest: Vec<IOp> = Vec::new();
        for (body, exit) in iterations.into_iter().rev() {
            if ops::block_may_exit(&body, exit) && !rest.is_empty() {
                rest = vec![IOp::If {
                    cond: ICond::Opaque,
                    site: site.clone(),
                    then: rest,
                    otherwise: Vec::new(),
                }];
            }
            let mut seq = ops::eliminate_exits(body, exit, &site);
            seq.extend(rest);
            rest = seq;
        }
        self.clock += 1;
        self.block.extend(rest);
    }

    /// Models a C-style `for (init; test; update) body` loop as a 0-or-more
    /// iteration `IOp::ForEach { source: None, ... }`, failing closed if the
    /// `update` expression itself may reach the database (so `continue` cannot
    /// skip database work in `update`).
    pub(super) fn exec_for(&mut self, stmt: &'a Statement<'a>, s: &'a ForStatement<'a>) {
        if let Some(update) = &s.update
            && self.expr_reaches_db_in_ctx(update, false)
        {
            self.unsupported_stmt(
                stmt,
                "a `for` loop whose update expression may reach the database: anything may happen to tracked rows here",
            );
            return;
        }
        let labels = std::mem::take(&mut self.labels);
        if let Some(init) = &s.init {
            match init {
                ForStatementInit::VariableDeclaration(d) => {
                    for decl in &d.declarations {
                        let value = match &decl.init {
                            Some(e) => self.eval(e),
                            None => Value::Undefined,
                        };
                        self.bind_pattern(&decl.id, value);
                    }
                }
                other => {
                    if let Some(e) = other.as_expression() {
                        self.eval(e);
                    }
                }
            }
        }
        // Evaluate `test` once before the loop so a DB-reaching condition still
        // runs on the 0-iteration path.
        if let Some(test) = &s.test {
            self.eval(test);
        }
        self.loops += 1;
        let saved_loop = self.current_loop;
        self.loop_seq += 1;
        self.current_loop = self.loop_seq;
        let bind = self.new_bind(BindKind::Element, None, Some("step".to_owned()), None);
        let exit = self.fresh_id();
        self.frame_mut().breakables.push(Breakable {
            exit,
            kind: BreakKind::Loop,
            labels,
        });
        self.clock += 1;
        let body = self.capture(|x| {
            x.exec(&s.body);
            if let Some(update) = &s.update {
                x.eval(update);
            }
            if let Some(test) = &s.test {
                x.eval(test);
            }
        });
        self.clock += 1;
        self.frame_mut().breakables.pop();
        let site = self.site(s.span);
        let body = ops::eliminate_exits(body, exit, &site);
        if !body.is_empty() {
            self.emit(IOp::ForEach {
                source: None,
                bind,
                site,
                body,
            });
        }
        self.current_loop = saved_loop;
        self.loops -= 1;
    }
    pub(super) fn exec_try(&mut self, stmt: &'a Statement<'a>, t: &'a TryStatement<'a>) {
        if t.handler
            .as_ref()
            .and_then(|h| h.param.as_ref())
            .is_some_and(|p| has_default(&p.pattern))
        {
            // A default in the catch parameter runs code when the catch
            // does; neither rule below reads it.
            self.unsupported_stmt(
                stmt,
                "try/catch whose catch parameter has a default value: anything may happen to tracked rows here",
            );
            return;
        }
        let stmt_db = |ex: &mut Self, s: &'a Statement<'a>| ex.stmt_reaches_db_in_ctx(s, false);
        let handler_db = t
            .handler
            .as_ref()
            .is_some_and(|h| h.body.body.iter().any(|s| stmt_db(self, s)));
        let finalizer_db = t
            .finalizer
            .as_ref()
            .is_some_and(|f| f.body.iter().any(|s| stmt_db(self, s)));
        let rethrows = t.handler.as_ref().is_none_or(|h| {
            matches!(h.body.body.last(), Some(Statement::ThrowStatement(_)))
                && !super::taint::leaves_early(&h.body.body)
        }) && t
            .finalizer
            .as_ref()
            .is_none_or(|f| !super::taint::leaves_early(&f.body));
        if !handler_db && !finalizer_db && rethrows {
            // A catch that only rethrows (and a finally that touches nothing)
            // gives the database the same history as the block alone — unless
            // running the block itself tainted a container or local that the
            // handler or finally then uses (#73 R2 #3).
            self.exec_block(&t.block.body);
            let handler_now = t
                .handler
                .as_ref()
                .is_some_and(|h| h.body.body.iter().any(|s| stmt_db(self, s)));
            let finalizer_now = t
                .finalizer
                .as_ref()
                .is_some_and(|f| f.body.iter().any(|s| stmt_db(self, s)));
            if handler_now || finalizer_now {
                self.unsupported_stmt(
                    stmt,
                    "try/catch/finally whose handler or finally reaches a database handle assigned inside try: anything may happen to tracked rows here",
                );
                return;
            }
            // Walk non-DB catch and finally blocks even when the catch only
            // rethrows, so in-memory mutations (and summary-arg callees under
            // #131) inside them still dirty tracked values.
            if let Some(handler) = &t.handler {
                let _ = self.capture_catch(handler);
            }
            if let Some(finalizer) = &t.finalizer {
                let _ = self.capture(|x| x.exec_block(&finalizer.body));
            }
            return;
        }
        let block_db = t.block.body.iter().any(|s| stmt_db(self, s));
        let finalizer_plain = t
            .finalizer
            .as_ref()
            .is_none_or(|f| !finalizer_db && !super::taint::leaves_early(&f.body));
        if let Some(handler) = &t.handler
            && !block_db
            && !super::taint::leaves_early(&t.block.body)
            && !declares_var(&t.block.body)
            && !declares_var(&handler.body.body)
            && finalizer_plain
        {
            self.exec_catch_path(t, handler);
            return;
        }
        if let Some(handler) = &t.handler
            && !declares_var(&t.block.body)
            && !declares_var(&handler.body.body)
            && finalizer_plain
            && self.exec_catch_around_db(t, handler)
        {
            return;
        }
        // Read-only `try`/`finally` (or `try`/`catch`/`finally`) whose `finally`
        // touches the database without `return`/`break`/`continue` or `var`:
        // when not nested in an outer `try`, both `try` and `finally` perform
        // only pure reads (`finally` with no throw/exit), and `catch`, if
        // present, is routed soundly via `route_to_catch`, avoid havoc (#60).
        if self.tries == 0
            && let Some(finalizer) = &t.finalizer
            && finalizer_db
            && !super::taint::leaves_early(&finalizer.body)
            && !declares_var(&t.block.body)
            && !declares_var(&finalizer.body)
            && t.handler
                .as_ref()
                .is_none_or(|h| !declares_var(&h.body.body))
            && self.exec_readonly_try_finally(t, finalizer, handler_db, rethrows)
        {
            return;
        }
        self.unsupported_stmt(
            stmt,
            "try/catch around database work, around a transaction that asks a provider or makes a counted call (both stay after its rollback), or with a `var` (in the `try` or the catch) or a `finally` the extractor does not follow: anything may happen to tracked rows here",
        );
    }
    /// Handles `try { ... } [catch { ... }] finally { ... }` when `finally`
    /// touches the database without early exits or `var`: succeeds only when
    /// both `try` and `finally` are provably read-only (`finally` without
    /// throws/exits, and no writes, locks, claims, transactions, havocs,
    /// untracked writes, or uncovered effects). Returns `false` (leaving
    /// `self.block`, `self.uncovered`, and frame returns clean) so the caller
    /// fails closed via `unsupported_stmt` (#60).
    fn exec_readonly_try_finally(
        &mut self,
        t: &'a TryStatement<'a>,
        finalizer: &'a oxc_ast::ast::BlockStatement<'a>,
        handler_db: bool,
        rethrows: bool,
    ) -> bool {
        let returns_before = self.frame().returns.len();
        if !handler_db && rethrows {
            let (handler_now, body_ops, body_ro, _, _) = self.with_read_only_check(|x| {
                let ops = x.capture(|y| y.exec_block(&t.block.body));
                let handler_now = t.handler.as_ref().is_some_and(|h| {
                    h.body
                        .body
                        .iter()
                        .any(|s| x.stmt_reaches_db_in_ctx(s, false))
                });
                (handler_now, ops)
            });
            if !handler_now && body_ro {
                let catch_saved_uncov = std::mem::take(&mut self.uncovered);
                if let Some(handler) = &t.handler {
                    let _ = self.capture_catch(handler);
                }
                let catch_uncov = std::mem::replace(&mut self.uncovered, catch_saved_uncov);
                let ((), fin_ops, fin_ro, _, _) = self.with_read_only_check(|x| {
                    let ops = x.capture(|y| y.exec_block(&finalizer.body));
                    ((), ops)
                });
                if fin_ro && !has_throw_or_exit(&fin_ops) {
                    self.uncovered.extend(catch_uncov);
                    self.block.extend(body_ops);
                    self.block.extend(fin_ops);
                    return true;
                }
            }
            self.frame_mut().returns.truncate(returns_before);
            return false;
        }
        if let Some(handler) = &t.handler {
            let nested = self.tries > 0;
            let ((), body_ops, body_ro, _, _) = self.with_read_only_check(|x| {
                x.tries += 1;
                let ops = x.capture(|y| y.exec_block(&t.block.body));
                x.tries -= 1;
                ((), ops)
            });
            if !body_ro {
                self.frame_mut().returns.truncate(returns_before);
                return false;
            }
            let catch_saved_uncov = std::mem::take(&mut self.uncovered);
            let caught_ops = self.capture_catch(handler);
            let catch_uncov = std::mem::replace(&mut self.uncovered, catch_saved_uncov);
            let ((), fin_ops, fin_ro, _, _) = self.with_read_only_check(|x| {
                let ops = x.capture(|y| y.exec_block(&finalizer.body));
                ((), ops)
            });
            if !fin_ro || has_throw_or_exit(&fin_ops) {
                self.frame_mut().returns.truncate(returns_before);
                return false;
            }
            if caught_ops.is_empty() && !has_throw_or_exit(&body_ops) {
                self.uncovered.extend(catch_uncov);
                self.block.extend(body_ops);
                self.block.extend(fin_ops);
                return true;
            }
            let site = self.site(handler.span);
            let after = self.fresh_id();
            let catch = self.fresh_id();
            if let Some(mut routed) =
                ops::route_to_catch(body_ops, &caught_ops, &site, after, catch, nested)
            {
                self.uncovered.extend(catch_uncov);
                self.block.append(&mut routed);
                self.block.extend(fin_ops);
                return true;
            }
            self.frame_mut().returns.truncate(returns_before);
        }
        false
    }
    pub(super) fn capture_catch(&mut self, handler: &'a CatchClause<'a>) -> Vec<IOp> {
        self.capture(|x| {
            if let Some(param) = &handler.param {
                x.bind_pattern(&param.pattern, Value::Unknown);
            }
            x.exec_block(&handler.body.body);
        })
    }
    /// A `try` around database work: the catch is taken from every place
    /// an exception can leave the `try`, a transaction it leaves rolled back
    /// (`ops::route_to_catch`). What the `try` assigns to outer locals is
    /// already unknown afterwards (`binding_value`), so the catch sees no
    /// value from it. `false` when the rule does not apply; nothing is
    /// emitted then.
    fn exec_catch_around_db(
        &mut self,
        t: &'a TryStatement<'a>,
        handler: &'a CatchClause<'a>,
    ) -> bool {
        let nested = self.tries > 0;
        self.tries += 1;
        let body = self.capture(|x| x.exec_block(&t.block.body));
        self.tries -= 1;
        let caught = self.capture_catch(handler);
        // When `try` is provably read-only without throws or early exits and
        // `catch` emits no IR operations, no state change or control-flow
        // transfer can be skipped or routed into `catch`; emit `body` directly
        // so `route_to_catch` does not wrap pure reads in dead `Block` exits (#60).
        if Self::is_read_only_ops(&body) && caught.is_empty() && !has_throw_or_exit(&body) {
            self.block.extend(body);
            if let Some(f) = &t.finalizer {
                self.exec_block(&f.body);
            }
            return true;
        }
        let site = self.site(handler.span);
        let after = self.fresh_id();
        let catch = self.fresh_id();
        let Some(mut routed) = ops::route_to_catch(body, &caught, &site, after, catch, nested)
        else {
            return false;
        };
        self.block.append(&mut routed);
        if let Some(f) = &t.finalizer {
            self.exec_block(&f.body);
        }
        true
    }
    /// A `try` that reaches no database statement and does not leave early
    /// (`return`, `break`, `continue`, which would skip what follows only
    /// when the catch is not taken): only its other calls (a
    /// provider, a parser) can throw into the catch, so the catch is one more
    /// path from where the `try` began, taken or not. What the `try` emits
    /// (tests, throws, returns) leaves the IR: a throw in it goes to the
    /// catch, and the catch may run before any of it. Locals it assigns are
    /// already unknown: a local assigned after its declaration always is
    /// (`binding_value`), so the catch never sees a value the `try` set. A
    /// `var` the `try` declares, visible after it whether or not its
    /// initializer ran, keeps the rule from applying (`declares_var`).
    fn exec_catch_path(&mut self, t: &'a TryStatement<'a>, handler: &'a CatchClause<'a>) {
        self.capture(|x| x.exec_block(&t.block.body));
        let then = self.capture_catch(handler);
        let site = self.site(handler.span);
        self.emit_branch(ICond::Opaque, site, then);
        if let Some(f) = &t.finalizer {
            self.exec_block(&f.body);
        }
    }
}

/// Whether `stmt` holds a `return` of the function it is in.
pub(super) fn returns_in(stmt: &Statement<'_>) -> bool {
    use oxc_ast_visit::Visit;
    struct Find(bool);
    impl<'a> Visit<'a> for Find {
        fn visit_return_statement(&mut self, _: &oxc_ast::ast::ReturnStatement<'a>) {
            self.0 = true;
        }
        fn visit_function(&mut self, _: &Function<'a>, _: oxc_semantic::ScopeFlags) {}
        fn visit_arrow_function_expression(&mut self, _: &ArrowFunctionExpression<'a>) {}
        fn visit_class(&mut self, _: &oxc_ast::ast::Class<'a>) {}
    }
    let mut find = Find(false);
    find.visit_statement(stmt);
    find.0
}

/// Whether `ops` can throw or leave early (`Throw`, `Exit`, or `Read` with
/// `OnNoMatch::Throw`).
fn has_throw_or_exit(ops: &[IOp]) -> bool {
    ops.iter().any(|op| match op {
        IOp::Throw { .. }
        | IOp::Exit(_)
        | IOp::Read {
            on_no_match: crate::ir::OnNoMatch::Throw,
            ..
        } => true,
        IOp::If {
            then, otherwise, ..
        } => has_throw_or_exit(then) || has_throw_or_exit(otherwise),
        IOp::ForEach { body, .. } | IOp::Block { body, .. } => has_throw_or_exit(body),
        _ => false,
    })
}

/// Whether `stmts` declare a `var` (outside nested functions): it outlives
/// the block, holding its initial value or `undefined`.
fn declares_var(stmts: &[Statement<'_>]) -> bool {
    struct Vars(bool);
    impl<'a> oxc_ast_visit::Visit<'a> for Vars {
        fn visit_variable_declaration(&mut self, it: &VariableDeclaration<'a>) {
            if it.kind.is_var() {
                self.0 = true;
            }
            oxc_ast_visit::walk::walk_variable_declaration(self, it);
        }
        fn visit_function(&mut self, _: &Function<'a>, _: oxc_semantic::ScopeFlags) {}
        fn visit_arrow_function_expression(&mut self, _: &ArrowFunctionExpression<'a>) {}
    }
    let mut v = Vars(false);
    for stmt in stmts {
        oxc_ast_visit::Visit::visit_statement(&mut v, stmt);
    }
    v.0
}

fn stmt_ends_case(stmt: Option<&Statement<'_>>) -> bool {
    match stmt {
        Some(
            Statement::ReturnStatement(_)
            | Statement::ThrowStatement(_)
            | Statement::BreakStatement(_)
            | Statement::ContinueStatement(_),
        ) => true,
        Some(Statement::BlockStatement(b)) => stmt_ends_case(b.body.last()),
        _ => false,
    }
}
