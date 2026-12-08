//! Function and method calls, `OneOf` alternatives, concurrency combinators,
//! `super` calls and transaction runners.

use std::cell::Cell;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::rc::Rc;

thread_local! {
    /// Monotonic counter incremented whenever a `void <call>` is replaced by a
    /// detached summary (`call_func_with_spread`). Read by `with_read_only_check`
    /// so cached or lossy detached summaries inside read-only constructs always
    /// fail closed to havoc (#60 R2 #1).
    static DETACHED_SUMMARY_HITS: Cell<u64> = const { Cell::new(0) };
}

use oxc_ast::ast::{
    Argument, ArrayExpressionElement, ArrowFunctionBody, ArrowFunctionExpression, CallExpression,
    ClassElement, Expression, MethodDefinitionKind, Statement, TaggedTemplateExpression,
};
use oxc_ast_visit::{Visit, walk};
use oxc_span::{GetSpan, Span};

use super::super::ops::{self, ICond, IOp, IVal, Name};
use super::super::value::{
    CondObj, Func, FuncKind, Handle, MAX_COND_LEAVES, Obj, RowVal, Sql, TimeLin, Value, name_of,
};
use super::super::{BindId, BindKind, Extractor, Frame};
use super::bind::{forget_random, path_value, value_contains};
use super::compare::predicate_states;
use super::member::class_method;
use super::{chain_opaque, prop_name, strip_parens};
use crate::adapter::CallShape;
use crate::ir::Isolation;
use crate::project::FileId;

impl<'p, 'a> Extractor<'p, 'a> {
    // ----- calls ------------------------------------------------------------

    pub(crate) fn eval_call(&mut self, call: &'a CallExpression<'a>, awaited: bool) -> Value<'a> {
        if self.pure > 0 {
            if self.is_secondary_db_require(call) {
                return Value::Reaching(Rc::new(Vec::new()));
            }
            if !self.summarizing.is_empty() {
                let callee_reaches = self.expr_reaches_db_in_ctx(&call.callee, false);
                let args = self.eval_args(&call.arguments);
                if callee_reaches || args.iter().any(|a| self.value_reaches_db_in_ctx(a)) {
                    return Value::Reaching(Rc::new(Vec::new()));
                }
            } else if matches!(self.eval(&call.callee), Value::Reaching(_)) {
                return Value::Reaching(Rc::new(Vec::new()));
            }
            return Value::Unknown;
        }
        let start = self.block.len();
        let prev_ran_async = std::mem::replace(&mut self.ran_async, false);
        // Single-promise catch wrapper (`await orNull(repo.find(...))`
        // where `async function wrapper(p) { try { return await p; } catch (e) { ... } }`
        // awaits its sole parameter directly and the catch handler does not
        // reach the database): evaluate the inner call as awaited inside a
        // try-like branch so `detach_unawaited` does not havoc it prematurely.
        if awaited
            && call.arguments.len() == 1
            && let Some(inner_expr) = call.arguments[0].as_expression()
            && matches!(strip_parens(inner_expr), Expression::CallExpression(_))
            && let Some(res) = self.try_eval_awaited_promise_wrapper(call, inner_expr)
        {
            let call_ran_async = self.ran_async;
            self.ran_async = prev_ran_async || call_ran_async;
            return res;
        }
        let value = self.eval_call_inner(call);
        let call_ran_async = self.ran_async;
        // Propagate `call_ran_async` unconditionally: a real `await` restores
        // `ran_async` in `Expression::AwaitExpression`, whereas `return` /
        // expression-arrow forwarding sets `awaited = true` without awaiting
        // the returned Promise (#100 R1 #6).
        self.ran_async = prev_ran_async || call_ran_async;
        self.detach_unawaited(start, awaited, call_ran_async, call.span);
        value
    }

    /// Evaluates `await wrapper(innerCall(...))` where `wrapper` is an `async`
    /// single-parameter function whose entire body is
    /// `try { return await p; } catch (e) { <non-DB handler> }` (e.g.
    /// `orNull(repo.findOrThrow(...))`). Evaluates `innerCall` with
    /// `awaited = true` and routes any throws through `ops::route_to_catch`.
    fn try_eval_awaited_promise_wrapper(
        &mut self,
        call: &'a CallExpression<'a>,
        inner_expr: &'a Expression<'a>,
    ) -> Option<Value<'a>> {
        let Expression::Identifier(_) = strip_parens(&call.callee) else {
            return None;
        };
        let Expression::CallExpression(inner_call) = strip_parens(inner_expr) else {
            return None;
        };
        if !self.call_always_returns_promise(inner_call) {
            return None;
        }
        let Value::Func(func) = self.eval(strip_parens(&call.callee)) else {
            return None;
        };
        if !func.bound.is_empty() {
            return None;
        }
        let FuncKind::Function(f) = func.kind else {
            return None;
        };
        let func_key = std::ptr::from_ref(f) as usize;
        if self.frames.iter().any(|fr| fr.func == func_key) {
            return None;
        }
        if !f.r#async
            || f.params.rest.is_some()
            || f.params.items.len() != 1
            || f.params.items[0].initializer.is_some()
        {
            return None;
        }
        let param_sym = f.params.items[0]
            .pattern
            .get_binding_identifier()
            .and_then(|id| id.symbol_id.get())?;
        let body = f.body.as_ref()?;
        let [Statement::TryStatement(ts)] = body.statements.as_slice() else {
            return None;
        };
        if ts.finalizer.is_some() {
            return None;
        }
        let handler = ts.handler.as_ref()?;
        if handler
            .param
            .as_ref()
            .is_some_and(|p| super::bind::has_default(&p.pattern))
        {
            return None;
        }
        let [Statement::ReturnStatement(ret)] = ts.block.body.as_slice() else {
            return None;
        };
        let Expression::AwaitExpression(aw) = strip_parens(ret.argument.as_ref()?) else {
            return None;
        };
        let Expression::Identifier(arg_id) = strip_parens(&aw.argument) else {
            return None;
        };
        let arg_sym = arg_id.reference_id.get().and_then(|r| {
            self.p.files[func.file]
                .semantic
                .scoping()
                .get_reference(r)
                .symbol_id()
        })?;
        if arg_sym != param_sym {
            return None;
        }
        // Inspect the catch handler in `func.file`: reject if it reaches DB.
        let func_exit = self.fresh_id();
        self.frames.push(Frame {
            file: func.file,
            locals: HashMap::new(),
            env: func.env.clone(),
            this: func.this.clone(),
            via: Rc::new(Vec::new()),
            exit: func_exit,
            returns: Vec::new(),
            func: func_key,
            breakables: Vec::new(),
            home: func.home,
        });
        let handler_db = handler
            .body
            .body
            .iter()
            .any(|s| self.stmt_reaches_db_in_ctx(s, false));
        if handler_db {
            self.frames.pop();
            return None;
        }
        let caught_raw = self.capture_catch(handler);
        let catch_returns = self.frames.pop().map(|fr| fr.returns).unwrap_or_default();

        // Now run `inner_call` awaited inside a try frame and route its throws
        // through the catch handler (with `func_exit` returns turned into normal
        // handler completion so caller flow resumes cleanly).
        let nested = self.tries > 0;
        self.tries += 1;
        let mut inner_val = Value::Unknown;
        let body_ops = self.capture(|x| {
            inner_val = x.eval_call(inner_call, true);
        });
        self.tries -= 1;
        let site = self.site(handler.span);
        let caught = ops::eliminate_exits(caught_raw, func_exit, &site);
        let after = self.fresh_id();
        let catch_id = self.fresh_id();
        match ops::route_to_catch(body_ops, &caught, &site, after, catch_id, nested) {
            Some(mut routed) => {
                self.block.append(&mut routed);
            }
            None => {
                self.havoc_all(
                    call.span,
                    "try/catch wrapper around database work that cannot be routed cleanly: anything may happen to tracked rows here",
                );
                return Some(Value::Unknown);
            }
        }
        let mut out = inner_val;
        for cv in catch_returns {
            out = self.merge(out, cv);
        }
        Some(out)
    }
    /// Statements started by a call whose promise is not awaited where it
    /// starts may run after whatever follows: their place in the order is
    /// not known.
    ///
    /// A synchronous helper over already-fetched rows (no DB statements and no
    /// `async` function run) keeps its pure control flow (`for..of` / `if` /
    /// `throw`) without being reported as unawaited database work (#100). An
    /// unawaited `async` function with zero DB statements turns throws into
    /// rejected promises rather than throwing synchronously in the caller, so
    /// its pure throws are dropped soundly.
    pub(crate) fn detach_unawaited(
        &mut self,
        start: usize,
        awaited: bool,
        ran_async: bool,
        span: Span,
    ) {
        // Statements an argument awaited ran before the call started.
        let start = start.max(self.settled.min(self.block.len()));
        if awaited || self.block.len() <= start {
            return;
        }
        let ops: Vec<IOp> = self.block.drain(start..).collect();
        if statements(&ops) == 0 {
            if !ran_async {
                self.block.extend(ops);
            }
            return;
        }
        self.havoc_all(
            span,
            "database work whose promise is not awaited where it starts: when it runs relative to what follows is not modeled, so anything may happen to tracked rows here",
        );
    }
    fn is_secondary_db_require(&self, call: &'a CallExpression<'a>) -> bool {
        let callee = strip_parens(&call.callee);
        self.is_global(callee, "require")
            && call.arguments.len() == 1
            && call.arguments[0]
                .as_expression()
                .map(strip_parens)
                .is_some_and(|e| match e {
                    Expression::StringLiteral(s) => s
                        .value
                        .as_str()
                        .is_some_and(crate::config::is_secondary_db_driver),
                    _ => false,
                })
    }
    pub(crate) fn eval_call_inner(&mut self, call: &'a CallExpression<'a>) -> Value<'a> {
        if self.is_secondary_db_require(call) {
            self.eval_args(&call.arguments);
            return Value::Reaching(Rc::new(Vec::new()));
        }
        let callee = strip_parens(&call.callee);
        if let Some(member) = callee.as_member_expression() {
            if let Some(prop) = prop_name(member) {
                if matches!(member.object(), Expression::Super(_)) {
                    return self.super_call(call, prop);
                }
                if prop == "getStore"
                    && call.arguments.is_empty()
                    && let Some(context) = self.ambient_context(member.object())
                {
                    return context;
                }
                if member.object().is_specific_id("Object") && prop == "freeze" {
                    return self
                        .eval_args(&call.arguments)
                        .into_iter()
                        .next()
                        .unwrap_or(Value::Undefined);
                }
                if self.is_global(member.object(), "Object") && prop == "values" {
                    let has_spread = call
                        .arguments
                        .iter()
                        .any(|a| matches!(a, Argument::SpreadElement(_)));
                    if !has_spread && call.arguments.len() == 1 {
                        let args = self.eval_args(&call.arguments);
                        if let [Value::Object(o)] = args.as_slice()
                            && !o.opaque
                            && !self.value_reaches_db_in_ctx(&args[0])
                        {
                            return Value::Array(Rc::new(
                                o.props.iter().map(|(_, v)| v.clone()).collect(),
                            ));
                        }
                        if args.iter().any(|a| self.value_reaches_db_in_ctx(a)) {
                            self.call_havoc(call.span);
                            self.havoc_all(
                                call.span,
                                "passes database access to `Object.values`, which the extractor cannot follow: anything may happen to tracked rows here",
                            );
                        }
                        return Value::Unknown;
                    }
                }
                let object = self.eval(member.object());
                return self.call_method(call, object, member.object(), prop);
            }
            if let oxc_ast::ast::MemberExpression::ComputedMemberExpression(c) = member
                && !matches!(c.object.get_inner_expression(), Expression::Super(_))
            {
                let object = self.eval(&c.object);
                if !c.optional {
                    self.missing_may_throw(&object, c.span);
                }
                let key = self.eval(&c.expression);
                if let Value::Str(s) = key {
                    return self.call_method(call, object, &c.object, &s);
                }
                let is_time = matches!(object, Value::Time(_));
                let f = self.eval_computed_member(c, object.clone(), key);
                // Dynamic computed method call `obj[m](...)` passes `obj` as
                // `this` to an unknown method and may mutate it (including
                // `Date` setters like `leasedAt[m](0)`).
                self.make_dirty(&object);
                let res = self.call_value(call, f);
                if is_time && matches!(res, Value::Unknown) {
                    return Value::Time(Rc::new(TimeLin::lost()));
                }
                return res;
            }
        }
        // `Number(x)`: preserve tracked numeric/Decimal row fields and numeric
        // literals (`Number(order.total) < 0`, `Number(order.total) < required`)
        // when `Number` and object/Decimal prototypes are untouched and the
        // argument cannot carry DB-reaching coercion hooks (`valueOf`/`toPrimitive`),
        // while `Number(t)` / `String(t)` of a time becomes an opaque time.
        if self.is_global(callee, "Number")
            && !self.writes.writes_builtin("Number")
            && !self.writes.symbol_tampered
        {
            let args = self.eval_args(&call.arguments);
            if !args.iter().any(|a| self.value_reaches_db_in_ctx(a)) {
                if self.track_times && args.iter().any(|a| matches!(a, Value::Time(_))) {
                    return Value::Time(Rc::new(TimeLin::lost()));
                }
                if let [arg] = args.as_slice() {
                    match arg {
                        Value::Num(_) | Value::Number(_) => return arg.clone(),
                        Value::Name(n) => {
                            let is_num_bind = match &n.root {
                                super::super::ops::Root::Bind(b) => {
                                    self.binds[*b].entity.is_some_and(|e| {
                                        n.path.len() == 1
                                            && self.ents[e].nums.iter().any(|f| f == &n.path[0])
                                            && self.p.schema.models[self.ents[e].model]
                                                .field(&n.path[0])
                                                .is_some_and(|f| {
                                                    !f.optional
                                                        && matches!(
                                                            f.ty.as_str(),
                                                            "Int" | "Decimal" | "Float" | "BigInt"
                                                        )
                                                })
                                    })
                                }
                                _ => false,
                            };
                            if is_num_bind {
                                // Coercing a Decimal or numeric row field via `Number(...)`
                                // yields a JS number (no longer a Decimal.js object), so
                                // numeric `<`, `<=`, `>`, `>=` comparisons apply directly.
                                return Value::Number(super::super::ops::IVal::Name(n.clone()));
                            }
                        }
                        _ => {}
                    }
                }
                return Value::Unknown;
            }
            // Fall through to the conservative unknown-call path so DB-reaching
            // `valueOf` / `[Symbol.toPrimitive]` coercions havoc soundly.
            self.havoc_all(
                call.span,
                "passes database access to `Number`, which may invoke `valueOf` or `toPrimitive`: anything may happen to tracked rows here",
            );
            return Value::Unknown;
        }
        if self.track_times && self.is_global(callee, "String") {
            let args = self.eval_args(&call.arguments);
            if args.iter().any(|a| matches!(a, Value::Time(_))) {
                return Value::Time(Rc::new(TimeLin::lost()));
            }
            return Value::Unknown;
        }
        let f = self.eval(callee);
        self.call_value(call, f)
    }
    fn call_method(
        &mut self,
        call: &'a CallExpression<'a>,
        object: Value<'a>,
        object_expr: &'a Expression<'a>,
        prop: &str,
    ) -> Value<'a> {
        if matches!(prop, "all" | "allSettled" | "race" | "any")
            && self.is_global(object_expr, "Promise")
        {
            return self.concurrent_call(call, prop);
        }
        if self.track_times && prop == "now" && self.is_global(object_expr, "Date") {
            self.eval_args(&call.arguments);
            return Value::Time(Rc::new(TimeLin::clock(self.clock)));
        }
        match &object {
            // A `Date` and the number it stands for are the same here.
            Value::Time(t)
                if matches!(prop, "getTime" | "valueOf") && !self.writes.writes(prop) =>
            {
                self.eval_args(&call.arguments);
                // `stamp?.getTime()` on a field that holds no instant is
                // `undefined`: NaN in arithmetic.
                let optional = call
                    .callee
                    .as_member_expression()
                    .is_some_and(|m| m.optional());
                Value::Time(Rc::new(TimeLin {
                    nan: t.nan || (optional && t.stamp.is_some()),
                    ..t.number()
                }))
            }
            // `toISOString()` and the like: a time the model does not follow,
            // which a comparison reports.
            Value::Time(_) => {
                self.receiver_handed_out(&object, prop);
                self.eval_args(&call.arguments);
                Value::Time(Rc::new(TimeLin::lost()))
            }
            Value::Reaching(alts) => {
                let alts = alts.clone();
                self.reaching_call_method(call, &alts, Some(prop))
            }
            Value::Mutable(id) if self.process_db.containers.contains(id) => {
                let alts = self
                    .process_db
                    .container_sites
                    .get(id)
                    .cloned()
                    .unwrap_or_default();
                self.reaching_call_method(call, &alts, Some(prop))
            }
            Value::Mutable(id)
                if prop == "sort"
                    && self.pure == 0
                    && !self.writes.writes_builtin("sort")
                    && !self.process_db.containers.contains(id)
                    && !self.process_db.class_containers.contains(id)
                    && !self.summary_arg_containers.contains(id)
                    && self
                        .process_db
                        .pushed_arrays
                        .get(id)
                        .is_some_and(|s| s.is_some()) =>
            {
                let id = *id;
                let has_spread = call
                    .arguments
                    .iter()
                    .any(|a| matches!(a, Argument::SpreadElement(_)));
                let args = self.eval_args(&call.arguments);
                if !has_spread
                    && let [Value::Func(cmp)] = args.as_slice()
                    && self.is_pure_single_expr_callback(cmp)
                {
                    return Value::Mutable(id);
                }
                self.invalidate_pushed_array(id);
                if args.iter().any(|a| self.value_reaches_db_in_ctx(a)) {
                    let db_arg = args
                        .iter()
                        .find(|a| self.value_reaches_db_in_ctx(a))
                        .cloned()
                        .unwrap_or(Value::Reaching(Rc::new(Vec::new())));
                    self.taint_mutable(id, &db_arg);
                    self.call_havoc(call.span);
                    self.havoc_all(
                        call.span,
                        format!(
                            "passes database access to `{}.{prop}`, which the extractor cannot follow: anything may happen to tracked rows here",
                            self.p.span_text(self.file(), object_expr.span())
                        ),
                    );
                }
                Value::Mutable(id)
            }
            Value::Mutable(id)
                if prop == "push"
                    && self.pure == 0
                    && !self.writes.writes_builtin("push")
                    && !self.process_db.containers.contains(id)
                    && !self.process_db.class_containers.contains(id)
                    && !self.summary_arg_containers.contains(id)
                    && !self.summary_escaped_mutables.contains(id)
                    && self
                        .process_db
                        .pushed_arrays
                        .get(id)
                        .is_some_and(|s| s.is_some()) =>
            {
                let id = *id;
                let mut pushed: Vec<Value<'a>> = Vec::new();
                let mut ok = true;
                let mut evaled_args: Vec<Value<'a>> = Vec::new();
                for arg in &call.arguments {
                    match arg {
                        Argument::SpreadElement(s) => {
                            let sv = self.eval(&s.argument);
                            evaled_args.push(sv.clone());
                            let mut items = Vec::new();
                            let mut spread_ok = true;
                            match &sv {
                                Value::Array(xs) => items.extend(xs.iter().cloned()),
                                Value::OneOf(alts)
                                    if !alts.is_empty()
                                        && alts.iter().all(|a| matches!(a, Value::Array(_))) =>
                                {
                                    for a in alts.iter() {
                                        if let Value::Array(xs) = a {
                                            items.extend(xs.iter().cloned());
                                        }
                                    }
                                }
                                Value::Mutable(other_id) => {
                                    if let Some(Some(xs)) =
                                        self.process_db.pushed_arrays.get(other_id)
                                    {
                                        items.extend(xs.iter().cloned());
                                    } else {
                                        spread_ok = false;
                                    }
                                }
                                _ => spread_ok = false,
                            }
                            if spread_ok && items.iter().all(|x| matches!(x, Value::Object(_))) {
                                pushed.extend(items);
                            } else {
                                ok = false;
                            }
                        }
                        other => {
                            if let Some(e) = other.as_expression() {
                                let av = self.eval(e);
                                evaled_args.push(av.clone());
                                if matches!(av, Value::Object(_)) {
                                    pushed.push(av);
                                } else {
                                    ok = false;
                                }
                            } else {
                                ok = false;
                            }
                        }
                    }
                }
                if evaled_args.iter().any(|a| self.value_reaches_db_in_ctx(a)) {
                    let db_arg = evaled_args
                        .iter()
                        .find(|a| self.value_reaches_db_in_ctx(a))
                        .cloned()
                        .unwrap_or(Value::Reaching(Rc::new(Vec::new())));
                    self.taint_mutable(id, &db_arg);
                    self.taint_target_object(&Value::Mutable(id), None);
                    self.call_havoc(call.span);
                    self.havoc_all(
                        call.span,
                        format!(
                            "passes database access to `{}.{prop}`, which the extractor cannot follow: anything may happen to tracked rows here",
                            self.p.span_text(self.file(), object_expr.span())
                        ),
                    );
                } else if ok {
                    if let Some(Some(slot)) = self.process_db.pushed_arrays.get_mut(&id) {
                        for item in pushed {
                            if !slot.iter().any(|e| e.same(&item)) {
                                slot.push(item);
                            }
                            if slot.len() > 24 {
                                ok = false;
                                break;
                            }
                        }
                    }
                    if !ok {
                        self.invalidate_pushed_array(id);
                    }
                } else {
                    self.invalidate_pushed_array(id);
                }
                Value::Unknown
            }
            Value::OneOf(alts)
                if prop == "push"
                    && !self.writes.writes_builtin("push")
                    && !alts.is_empty()
                    && alts.iter().all(|a| matches!(a, Value::Array(_))) =>
            {
                let has_spread = call
                    .arguments
                    .iter()
                    .any(|a| matches!(a, Argument::SpreadElement(_)));
                let args = self.eval_args(&call.arguments);
                if let Expression::Identifier(id) = strip_parens(object_expr)
                    && let Some(sym) = self.symbol_of(self.file(), id)
                    && self.frame().locals.contains_key(&sym)
                {
                    if self.loops == 0
                        && !has_spread
                        && alts.len() <= 8
                        && alts.iter().all(
                            |a| matches!(a, Value::Array(items) if items.len() + args.len() <= 16),
                        )
                    {
                        let next_alts: Vec<Value<'a>> = alts
                            .iter()
                            .map(|a| {
                                let Value::Array(items) = a else {
                                    unreachable!();
                                };
                                let mut next = items.as_ref().clone();
                                next.extend(args.iter().cloned());
                                Value::Array(Rc::new(next))
                            })
                            .collect();
                        self.frame_mut()
                            .locals
                            .insert(sym, super::dedup_array_oneof(next_alts));
                        return Value::Unknown;
                    }
                    let mut reaching = Vec::new();
                    for a in &args {
                        if self.value_reaches_db_in_ctx(a) {
                            reaching.push(a.clone());
                        }
                    }
                    let fallback = if reaching.is_empty() {
                        Value::Unknown
                    } else {
                        Value::Reaching(Rc::new(reaching))
                    };
                    self.frame_mut().locals.insert(sym, fallback);
                }
                Value::Unknown
            }
            Value::OneOf(alts)
                if prop == "filter"
                    && !self.writes.writes_builtin("filter")
                    && !alts.is_empty()
                    && alts.len() <= 8
                    && alts.iter().all(|a| matches!(a, Value::Array(_))) =>
            {
                let has_spread = call
                    .arguments
                    .iter()
                    .any(|a| matches!(a, Argument::SpreadElement(_)));
                let args = self.eval_args(&call.arguments);
                if !has_spread
                    && self.pure == 0
                    && let [Value::Func(pred)] = args.as_slice()
                    && self.is_pure_single_expr_callback(pred)
                {
                    let mut out_alts = Vec::with_capacity(alts.len());
                    let mut ok = true;
                    for alt in alts.iter() {
                        let Value::Array(items) = alt else {
                            ok = false;
                            break;
                        };
                        if items.len() > 16 {
                            ok = false;
                            break;
                        }
                        match self.eval_pure_array_filter(items, pred, call.span) {
                            Some(filtered) => out_alts.push(Value::Array(Rc::new(filtered))),
                            None => {
                                ok = false;
                                break;
                            }
                        }
                    }
                    if ok {
                        return super::dedup_array_oneof(out_alts);
                    }
                }
                if args.iter().any(|a| self.value_reaches_db_in_ctx(a)) {
                    self.call_havoc(call.span);
                    self.havoc_all(
                        call.span,
                        format!(
                            "passes database access to `{}.{prop}`, which the extractor cannot follow: anything may happen to tracked rows here",
                            self.p.span_text(self.file(), object_expr.span())
                        ),
                    );
                }
                Value::Unknown
            }
            Value::OneOf(alts)
                if prop == "sort"
                    && !self.writes.writes_builtin("sort")
                    && !alts.is_empty()
                    && alts.len() <= 8
                    && alts.iter().all(|a| matches!(a, Value::Array(_))) =>
            {
                let has_spread = call
                    .arguments
                    .iter()
                    .any(|a| matches!(a, Argument::SpreadElement(_)));
                let args = self.eval_args(&call.arguments);
                let fresh_receiver =
                    matches!(strip_parens(object_expr), Expression::ArrayExpression(_));
                if fresh_receiver
                    && !has_spread
                    && self.pure == 0
                    && let [Value::Func(cmp)] = args.as_slice()
                    && self.is_pure_single_expr_callback(cmp)
                {
                    let mut out_alts = Vec::new();
                    let mut ok = true;
                    for alt in alts.iter() {
                        let Value::Array(items) = alt else {
                            ok = false;
                            break;
                        };
                        if items.len() > 3 {
                            ok = false;
                            break;
                        }
                        match self.eval_pure_array_sort(items, cmp, call.span) {
                            Some(sorted) => out_alts.push(sorted),
                            None => {
                                ok = false;
                                break;
                            }
                        }
                    }
                    if ok {
                        return super::dedup_array_oneof(out_alts);
                    }
                }
                if args.iter().any(|a| self.value_reaches_db_in_ctx(a)) {
                    self.call_havoc(call.span);
                    self.havoc_all(
                        call.span,
                        format!(
                            "passes database access to `{}.{prop}`, which the extractor cannot follow: anything may happen to tracked rows here",
                            self.p.span_text(self.file(), object_expr.span())
                        ),
                    );
                }
                Value::Unknown
            }
            // `(TABLE[key] ?? []).includes(x)` / `.some(fn)` / `.every(fn)` on
            // the `Miss` branch: either the fallback array ran, or `Missing`
            // (undefined / Object.prototype member, lacking these array
            // methods) threw TypeError and never returned.
            Value::OneOf(alts)
                if alts.len() == 2
                    && matches!(prop, "includes" | "some" | "every")
                    && !BUILTIN_MEMBERS.contains(&prop)
                    && !call.optional
                    && !strip_parens(&call.callee)
                        .as_member_expression()
                        .is_some_and(|m| m.optional())
                    && matches!(
                        (alts.first(), alts.get(1)),
                        (Some(Value::Array(_)), Some(Value::Missing))
                            | (Some(Value::Missing), Some(Value::Array(_)))
                    ) =>
            {
                let items = match (alts.first(), alts.get(1)) {
                    (Some(Value::Array(items)), Some(Value::Missing))
                    | (Some(Value::Missing), Some(Value::Array(items))) => items.clone(),
                    _ => unreachable!(),
                };
                if prop == "includes" {
                    let args = self.eval_args(&call.arguments);
                    let site = self.site(call.span);
                    self.emit_branch(ICond::Opaque, site.clone(), vec![IOp::Throw { site }]);
                    if items.is_empty() {
                        Value::Bool(false)
                    } else {
                        let states: Option<Vec<String>> = items
                            .iter()
                            .map(|i| i.as_str().map(str::to_owned))
                            .collect();
                        match (args.first(), states) {
                            (Some(Value::Status(bind)), Some(states)) => {
                                Value::Cond(ICond::Status {
                                    bind: *bind,
                                    negated: false,
                                    states: self.valid_states(*bind, &states),
                                })
                            }
                            _ => Value::Cond(ICond::Opaque),
                        }
                    }
                } else if items.is_empty() {
                    let args = self.eval_args(&call.arguments);
                    let site = self.site(call.span);
                    self.emit_branch(ICond::Opaque, site.clone(), vec![IOp::Throw { site }]);
                    if matches!(args.first(), Some(Value::Func(_))) {
                        Value::Bool(prop == "every")
                    } else {
                        Value::Unknown
                    }
                } else {
                    let alts = alts.clone();
                    self.alternatives(call.span, &alts, |x, alt| match alt {
                        Value::Undefined | Value::Null => x.nullish_call(call),
                        alt => x.call_method(call, alt, object_expr, prop),
                    })
                }
            }
            Value::OneOf(alts) => {
                let alts = alts.clone();
                self.alternatives(call.span, &alts, |x, alt| match alt {
                    Value::Undefined | Value::Null => x.nullish_call(call),
                    alt => x.call_method(call, alt, object_expr, prop),
                })
            }
            Value::Namespace => {
                let data = self.p.data;
                match data.namespace_call(self, call, prop) {
                    Some(v) => v,
                    None => {
                        self.unknown_call_with_recv(call, Some((object_expr, prop)), Some(&object))
                    }
                }
            }
            Value::Decimal(inner) => {
                let inner = (**inner).clone();
                self.decimal_method(call, inner, object_expr, prop)
            }
            Value::Name(_) if self.is_decimal_field(&object) => {
                self.decimal_method(call, object, object_expr, prop)
            }
            Value::Db(h) if !self.p.data.client_member(&self.p.schema, prop) => {
                let member = self.client_subclass_member(*h, prop);
                self.call_value(call, member)
            }
            Value::Db(h) => {
                let h = self.here(*h);
                let data = self.p.data;
                data.client_call(self, call, h, prop)
            }
            Value::AfterCommit(tx) => {
                let tx = *tx;
                let args = self.eval_args(&call.arguments);
                if prop == "push" && args.iter().all(|a| matches!(a, Value::Func(_))) {
                    let in_loop = self.loops > self.ambient_loops;
                    let mut loop_has_effect = false;
                    for arg in &args {
                        if let Value::Func(hook) = arg {
                            let saved_uncovered = in_loop.then(|| self.uncovered.clone());
                            let ops = self.after_commit_run(hook, call.span);
                            if let Some(saved) = saved_uncovered {
                                // A hook queued inside a loop closes over loop-local bindings that
                                // are gone when the hooks run after commit, so any hook that touches
                                // tracked state or emits a havoc fails closed. Hooks whose entire
                                // execution leaves tracked state untouched (e.g. publishing an
                                // untracked outbox event) have no effect regardless of iteration count.
                                if !ops.is_empty()
                                    || self.uncovered.len() > saved.len()
                                    || self.lost_queues.contains(&tx)
                                {
                                    loop_has_effect = true;
                                    self.uncovered = saved;
                                }
                            } else {
                                self.after_commit.entry(tx).or_default().push(ops);
                            }
                        }
                    }
                    if loop_has_effect {
                        for arg in &args {
                            self.mark_value_sites(arg);
                        }
                        self.lost_queues.insert(tx);
                    }
                } else {
                    if self.loops > self.ambient_loops {
                        for arg in &args {
                            self.mark_value_sites(arg);
                        }
                    }
                    self.lost_queues.insert(tx);
                }
                Value::Unknown
            }
            Value::DbDynamic(_, model) => {
                let data = self.p.data;
                data.dynamic_call(self, call, *model)
            }
            Value::Func(f) if matches!(prop, "bind" | "call" | "apply") => {
                let f = f.clone();
                self.function_method(call, &f, prop)
            }
            Value::Delegate(h, model) => self.dispatch_model_call(call, *h, *model, prop),
            Value::Rows {
                bind,
                entity,
                has_status: true,
                nums,
            } if matches!(prop, "filter" | "some" | "every") => {
                let (bind, entity, nums) = (*bind, *entity, nums.clone());
                match self.row_predicate(call, bind, entity, nums) {
                    Some(states) => self.aggregate(prop, bind, entity, states),
                    None => {
                        self.unknown_call_with_recv(call, Some((object_expr, prop)), Some(&object))
                    }
                }
            }
            Value::Array(items) if prop == "includes" => {
                let args = self.eval_args(&call.arguments);
                if items.is_empty() {
                    return Value::Bool(false);
                }
                let states: Option<Vec<String>> = items
                    .iter()
                    .map(|i| i.as_str().map(str::to_owned))
                    .collect();
                match (args.first(), states) {
                    (Some(Value::Status(bind)), Some(states)) => Value::Cond(ICond::Status {
                        bind: *bind,
                        negated: false,
                        states: self.valid_states(*bind, &states),
                    }),
                    _ => Value::Cond(ICond::Opaque),
                }
            }
            Value::Array(items)
                if matches!(prop, "some" | "every") && !self.writes.writes_builtin(prop) =>
            {
                let has_spread = call
                    .arguments
                    .iter()
                    .any(|a| matches!(a, Argument::SpreadElement(_)));
                let args = self.eval_args(&call.arguments);
                if items.is_empty() {
                    if matches!(args.first(), Some(Value::Func(_))) {
                        return Value::Bool(prop == "every");
                    }
                    self.receiver_handed_out(&object, prop);
                    return Value::Unknown;
                }
                if !has_spread
                    && items.len() <= 32
                    && let [Value::Func(pred)] = args.as_slice()
                    && !self.value_reaches_db_in_ctx(&args[0])
                    && (self.is_pure_single_expr_callback(pred)
                        || items.iter().all(is_concrete_pure_value))
                    && let Some(b) =
                        self.eval_pure_array_quantifier(items, pred, prop == "every", call.span)
                {
                    return Value::Bool(b);
                }
                if args.iter().any(|a| self.value_reaches_db_in_ctx(a)) {
                    self.call_havoc(call.span);
                    self.havoc_all(
                        call.span,
                        format!(
                            "passes database access to `{}.{prop}`, which the extractor cannot follow: anything may happen to tracked rows here",
                            self.p.span_text(self.file(), object_expr.span())
                        ),
                    );
                } else {
                    self.receiver_handed_out(&object, prop);
                }
                Value::Unknown
            }
            Value::Array(items) if prop == "push" && !self.writes.writes_builtin("push") => {
                let has_spread = call
                    .arguments
                    .iter()
                    .any(|a| matches!(a, Argument::SpreadElement(_)));
                let args = self.eval_args(&call.arguments);
                if let Expression::Identifier(id) = strip_parens(object_expr)
                    && let Some(sym) = self.symbol_of(self.file(), id)
                    && self.frame().locals.contains_key(&sym)
                {
                    if self.loops == 0 && !has_spread && items.len() + args.len() <= 16 {
                        let mut next = items.as_ref().clone();
                        next.extend(args);
                        let len = next.len();
                        self.frame_mut()
                            .locals
                            .insert(sym, Value::Array(Rc::new(next)));
                        return Value::Num(len as f64);
                    }
                    let mut reaching = Vec::new();
                    for a in &args {
                        if self.value_reaches_db_in_ctx(a) {
                            reaching.push(a.clone());
                        }
                    }
                    let fallback = if reaching.is_empty() {
                        Value::Unknown
                    } else {
                        Value::Reaching(Rc::new(reaching))
                    };
                    self.frame_mut().locals.insert(sym, fallback);
                }
                Value::Unknown
            }
            Value::Array(items)
                if prop == "map" && items.is_empty() && !self.writes.writes_builtin("map") =>
            {
                self.eval_args(&call.arguments);
                Value::Array(Rc::new(Vec::new()))
            }
            Value::Array(items) if prop == "filter" && !self.writes.writes_builtin("filter") => {
                let has_spread = call
                    .arguments
                    .iter()
                    .any(|a| matches!(a, Argument::SpreadElement(_)));
                let args = self.eval_args(&call.arguments);
                if items.is_empty() {
                    return Value::Array(Rc::new(Vec::new()));
                }
                if !has_spread
                    && self.pure == 0
                    && items.len() <= 32
                    && let [Value::Func(pred)] = args.as_slice()
                    && !self.value_reaches_db_in_ctx(&args[0])
                    && (self.is_pure_single_expr_callback(pred)
                        || items.iter().all(is_concrete_pure_value))
                    && let Some(filtered) = self.eval_pure_array_filter(items, pred, call.span)
                {
                    return Value::Array(Rc::new(filtered));
                }
                if args.iter().any(|a| self.value_reaches_db_in_ctx(a)) {
                    self.call_havoc(call.span);
                    self.havoc_all(
                        call.span,
                        format!(
                            "passes database access to `{}.{prop}`, which the extractor cannot follow: anything may happen to tracked rows here",
                            self.p.span_text(self.file(), object_expr.span())
                        ),
                    );
                }
                Value::Unknown
            }
            Value::Array(items) if prop == "sort" && !self.writes.writes_builtin("sort") => {
                let has_spread = call
                    .arguments
                    .iter()
                    .any(|a| matches!(a, Argument::SpreadElement(_)));
                let args = self.eval_args(&call.arguments);
                if items.is_empty() {
                    return Value::Array(items.clone());
                }
                let fresh_receiver =
                    matches!(strip_parens(object_expr), Expression::ArrayExpression(_));
                if fresh_receiver
                    && !has_spread
                    && self.pure == 0
                    && items.len() <= 3
                    && let [Value::Func(cmp)] = args.as_slice()
                    && self.is_pure_single_expr_callback(cmp)
                    && let Some(sorted) = self.eval_pure_array_sort(items, cmp, call.span)
                {
                    return sorted;
                }
                if args.iter().any(|a| self.value_reaches_db_in_ctx(a)) {
                    self.call_havoc(call.span);
                    self.havoc_all(
                        call.span,
                        format!(
                            "passes database access to `{}.{prop}`, which the extractor cannot follow: anything may happen to tracked rows here",
                            self.p.span_text(self.file(), object_expr.span())
                        ),
                    );
                }
                Value::Unknown
            }
            Value::Num(_) | Value::Number(_) | Value::Name(_)
                if prop == "toFixed" && !self.writes.writes_builtin("toFixed") =>
            {
                let args = self.eval_args(&call.arguments);
                if !args.iter().any(|a| self.value_reaches_db_in_ctx(a))
                    && matches!(
                        args.as_slice(),
                        [Value::Num(n)] if n.fract() == 0.0 && *n >= 2.0 && *n <= 20.0
                    )
                    && self
                        .num_val(&Value::Decimal(Rc::new(object.clone())))
                        .is_some()
                {
                    return Value::Decimal(Rc::new(object));
                }
                Value::Unknown
            }
            Value::Unresolved(dep) => {
                let dep = dep.clone();
                self.eval_args(&call.arguments);
                if self.value_reaches_db_in_ctx(&object) {
                    self.call_havoc(call.span);
                    self.mark_implementations(&dep);
                    self.havoc_all(
                        call.span,
                        format!(
                            "calls `{}.{prop}` on an injected {}, and the extractor cannot tell which implementation runs: anything may happen to tracked rows here",
                            self.p.span_text(self.file(), object_expr.span()),
                            dep.name
                        ),
                    );
                }
                Value::Unknown
            }
            // `HANDLERS[key].handle()` by a key the table lacks (#66): the
            // receiver is `undefined` or a member of `Object.prototype`,
            // and neither has a method of a name no built-in has. It throws:
            // reading the method of `undefined` before the arguments run,
            // calling the `undefined` a built-in function lacks after.
            Value::Missing
                if !BUILTIN_MEMBERS.contains(&prop)
                    && !call.optional
                    && !strip_parens(&call.callee)
                        .as_member_expression()
                        .is_some_and(|m| m.optional()) =>
            {
                let site = self.site(call.span);
                let args = self.capture(|x| {
                    x.eval_args(&call.arguments);
                });
                self.emit_branch(ICond::Opaque, site.clone(), args);
                self.emit(IOp::Throw { site });
                Value::Unknown
            }
            Value::Instance(_) | Value::Class(_) | Value::Object(_) => {
                match self.member(&object, prop) {
                    Value::Func(f)
                        if matches!(object, Value::Object(_))
                            && matches!(f.kind, FuncKind::Function(_))
                            && !f.this_bound =>
                    {
                        let rebound = Rc::new(Func {
                            file: f.file,
                            kind: f.kind,
                            this: object.clone(),
                            lexical_via: f.lexical_via.clone(),
                            name: f.name.clone(),
                            home: f.home,
                            bound: f.bound.clone(),
                            env: f.env.clone(),
                            this_bound: f.this_bound,
                        });
                        self.call_value(call, Value::Func(rebound))
                    }
                    Value::OneOf(alts) if matches!(object, Value::Object(_)) => {
                        let rebound: Vec<Value<'a>> = alts
                            .iter()
                            .map(|alt| match alt {
                                Value::Func(f)
                                    if matches!(f.kind, FuncKind::Function(_)) && !f.this_bound =>
                                {
                                    Value::Func(Rc::new(Func {
                                        file: f.file,
                                        kind: f.kind,
                                        this: object.clone(),
                                        lexical_via: f.lexical_via.clone(),
                                        name: f.name.clone(),
                                        home: f.home,
                                        bound: f.bound.clone(),
                                        env: f.env.clone(),
                                        this_bound: f.this_bound,
                                    }))
                                }
                                other => other.clone(),
                            })
                            .collect();
                        self.call_value(call, Value::OneOf(Rc::new(rebound)))
                    }
                    f @ (Value::Func(_)
                    | Value::Reaching(_)
                    | Value::OneOf(_)
                    | Value::DbDynamic(..)) => self.call_value(call, f),
                    f @ Value::Mutable(id) if self.process_db.containers.contains(&id) => {
                        self.call_value(call, f)
                    }
                    _ => {
                        self.receiver_handed_out(&object, prop);
                        self.unknown_call_with_recv(call, Some((object_expr, prop)), Some(&object))
                    }
                }
            }
            _ => {
                self.receiver_handed_out(&object, prop);
                self.unknown_call_with_recv(call, Some((object_expr, prop)), Some(&object))
            }
        }
    }
    /// A method the extractor does not follow runs with the object it is
    /// called on as `this`, and may change it (a method stored on a read:
    /// `row.patch = ...; row.patch()`), unless it is a built-in one that
    /// only reads and no code assigns a property of that name.
    pub(super) fn receiver_handed_out(&mut self, object: &Value<'a>, prop: &str) {
        const READS_ONLY: [&str; 20] = [
            "at",
            "charAt",
            "concat",
            "endsWith",
            "getTime",
            "includes",
            "indexOf",
            "join",
            "lastIndexOf",
            "localeCompare",
            "padEnd",
            "padStart",
            "slice",
            "split",
            "startsWith",
            "toFixed",
            "toISOString",
            "toLowerCase",
            "toString",
            "toUpperCase",
        ];
        let array_copies_elements =
            matches!(object, Value::Array(_)) && matches!(prop, "at" | "concat" | "slice");
        if READS_ONLY.contains(&prop) && !array_copies_elements && !self.writes.writes_builtin(prop)
        {
            return;
        }
        if matches!(
            object,
            Value::Row(_)
                | Value::Name(_)
                | Value::Object(_)
                | Value::CondObj(_)
                | Value::Array(_)
                | Value::Time(_)
                | Value::Decimal(_)
                | Value::Instance(_)
        ) {
            self.make_dirty(object);
        }
    }
    /// The statuses a predicate handed to `filter`, `some` or `every` on the
    /// rows of `findMany` `list` holds for, when it reaches no database and
    /// tests nothing but the row's status (`(job) => job.status === RUNNING`).
    fn row_predicate(
        &mut self,
        call: &'a CallExpression<'a>,
        list: BindId,
        entity: usize,
        nums: Rc<BTreeSet<String>>,
    ) -> Option<Vec<String>> {
        let [arg] = call.arguments.as_slice() else {
            return None;
        };
        let f = match self.eval(arg.as_expression()?) {
            Value::Func(f) => f,
            _ => return None,
        };
        if self.value_reaches_db(&Value::Func(f.clone())) {
            return None;
        }
        let element = self.new_bind(
            BindKind::Element,
            Some(entity),
            Some("each".into()),
            Some(list),
        );
        let row = Value::Row(Rc::new(RowVal {
            bind: element,
            entity,
            row: ops::IRow::All,
            has_status: true,
            nums,
            written_epoch: self.process_db.written_epoch,
            created_fields: None,
        }));
        let before = self.block.len();
        let result = self.call_func(&f, vec![row], call.span);
        if self.block.len() != before {
            self.block.truncate(before);
            return None;
        }
        let cond = self.to_cond(&result);
        predicate_states(&cond, element, &self.ents[entity].states)
    }
    /// `filter`, `some` or `every` with a predicate that holds on `states`.
    fn aggregate(&self, prop: &str, list: BindId, entity: usize, states: Vec<String>) -> Value<'a> {
        match prop {
            "filter" => Value::Filtered {
                list,
                states: Some(states),
            },
            "some" => Value::Cond(ICond::Some { list, states }),
            // Every row holds it: none holds its negation.
            _ => Value::Cond(
                ICond::Some {
                    list,
                    states: self.ents[entity]
                        .states
                        .iter()
                        .filter(|s| !states.contains(s))
                        .cloned()
                        .collect(),
                }
                .not(),
            ),
        }
    }
    fn call_value(&mut self, call: &'a CallExpression<'a>, f: Value<'a>) -> Value<'a> {
        match f {
            Value::Reaching(alts) => self.reaching_call(call, &alts),
            Value::Mutable(id) if self.process_db.containers.contains(&id) => {
                let alts = self
                    .process_db
                    .container_sites
                    .get(&id)
                    .cloned()
                    .unwrap_or_default();
                self.reaching_call(call, &alts)
            }
            Value::OneOf(alts) => self.alternatives(call.span, &alts, |x, alt| match alt {
                Value::Undefined | Value::Null => x.nullish_call(call),
                alt => x.call_value(call, alt),
            }),
            Value::DbDynamic(_, model) => {
                let data = self.p.data;
                data.dynamic_call(self, call, model)
            }
            Value::IdGenerator => {
                self.eval_args(&call.arguments);
                Value::RandomId
            }
            Value::Func(func) => {
                self.call_resolved(call.span, func.key());
                if let Some(wrapper) = self.wrapper_name(func.name.as_deref()) {
                    return self.wrapper_call(call, func, wrapper);
                }
                if self.ambient.is_none()
                    && self
                        .ambient_pending
                        .as_ref()
                        .is_some_and(|(work, _)| work.key() == func.key())
                {
                    // The ambient wrapper's own body runs its callback
                    // outside a transaction only to join one already
                    // open, and none is.
                    self.eval_args(&call.arguments);
                    return Value::Unknown;
                }
                let (args, spread_tail) = self.eval_args_spread(&call.arguments);
                self.call_func_with_spread(&func, args, spread_tail, call.span)
            }
            _ => {
                let callee_name = strip_parens(&call.callee)
                    .get_identifier_reference()
                    .map(|id| id.name.as_str());
                if let Some(wrapper) = self.wrapper_name(callee_name) {
                    return self.external_wrapper_call(call, wrapper);
                }
                self.unknown_call_with_recv(call, None, Some(&f))
            }
        }
    }
    /// Runs `run` once per value of a `OneOf`, each as an alternative: the
    /// IR gets an `if` with an opaque condition per alternative but the last.
    /// The result is one of the values the alternatives returned.
    pub(crate) fn alternatives(
        &mut self,
        span: Span,
        alts: &[Value<'a>],
        mut run: impl FnMut(&mut Self, Value<'a>) -> Value<'a>,
    ) -> Value<'a> {
        let site = self.site(span);
        let mut branches = Vec::new();
        let mut values = Vec::new();
        for alt in alts {
            let mut value = Value::Unknown;
            let ops = self.capture(|x| value = run(x, alt.clone()));
            branches.push(ops);
            values.push(value);
        }
        if branches.iter().any(|b| !b.is_empty()) {
            self.block.extend(chain_opaque(&site, branches));
        }
        let mut values = values.into_iter();
        let first = values.next().unwrap_or(Value::Unknown);
        values.fold(first, |acc, v| self.merge(acc, v))
    }
    /// The alternative of a `OneOf` callee (or receiver) that is `undefined`
    /// or `null`. Reading a method of it throws before the arguments run,
    /// calling it throws after; an optional call anywhere earlier in its
    /// chain (`get?.().run()`) skips it all. The IR takes each: it throws
    /// at once, or nothing runs, or the arguments run and then it throws
    /// (#66 review). Its value, where the run goes on, is `undefined`.
    fn nullish_call(&mut self, call: &'a CallExpression<'a>) -> Value<'a> {
        let site = self.site(call.span);
        let args = self.capture(|x| {
            x.eval_args(&call.arguments);
        });
        let mut after_args = args;
        after_args.push(IOp::Throw { site: site.clone() });
        self.emit(IOp::If {
            cond: ICond::Opaque,
            site: site.clone(),
            then: vec![IOp::Throw { site: site.clone() }],
            otherwise: vec![IOp::If {
                cond: ICond::Opaque,
                site,
                then: after_args,
                otherwise: Vec::new(),
            }],
        });
        Value::Undefined
    }
    /// Some value of a `OneOf`, unknown which, where the interpreter cannot
    /// keep them apart: as any other value chosen at run time.
    pub(super) fn unsure(&mut self, alts: &Rc<Vec<Value<'a>>>) -> Value<'a> {
        if alts.iter().any(|a| self.value_reaches_db_in_ctx(a)) {
            Value::Reaching(alts.clone())
        } else if !self.summarizing.is_empty() && alts.iter().any(|a| self.has_summary_arg(a)) {
            Value::SummaryArg
        } else {
            Value::Unknown
        }
    }
    pub(crate) fn call_func(
        &mut self,
        func: &Rc<Func<'a>>,
        args: Vec<Value<'a>>,
        span: Span,
    ) -> Value<'a> {
        self.call_func_with_spread(func, args, None, span)
    }
    pub(crate) fn call_func_with_spread(
        &mut self,
        func: &Rc<Func<'a>>,
        args: Vec<Value<'a>>,
        spread_tail: Option<(usize, Value<'a>)>,
        span: Span,
    ) -> Value<'a> {
        // `void <call>`: the method's write summary stands for the call.
        if self.summarize_at == Some((self.file(), span))
            && let Some(summary) =
                self.detached_summary(func, &args, spread_tail.as_ref().map(|(_, v)| v), span)
        {
            DETACHED_SUMMARY_HITS.with(|c| c.set(c.get().wrapping_add(1)));
            let joined = self.summarized.get_or_insert_default();
            for (entity, fields) in summary {
                super::summary::join(joined, entity, fields);
            }
            return Value::Unknown;
        }
        let key = func.key();
        let is_async = match func.kind {
            FuncKind::Function(f) => f.r#async,
            FuncKind::Arrow(a) => a.r#async,
        };
        if is_async {
            self.ran_async = true;
        }
        if self.frames.iter().any(|f| f.func == key) {
            self.make_dirty(&func.this);
            self.invalidate_pushed_arrays_in(&func.this);
            self.invalidate_tracked_objs_in(&func.this);
            for a in &args {
                self.make_dirty(a);
                self.invalidate_pushed_arrays_in(a);
                self.invalidate_tracked_objs_in(a);
            }
            if let Some((_, ref tail)) = spread_tail {
                self.make_dirty(tail);
                self.invalidate_pushed_arrays_in(tail);
                self.invalidate_tracked_objs_in(tail);
            }
            if self.value_reaches_db_in_ctx(&Value::Func(func.clone()))
                || args.iter().any(|a| self.value_reaches_db_in_ctx(a))
                || spread_tail
                    .as_ref()
                    .is_some_and(|(_, t)| self.value_reaches_db_in_ctx(t))
            {
                self.havoc_all(
                    span,
                    "a recursive call that reaches the database: anything may happen to tracked rows here",
                );
            }
            if !self.summarizing.is_empty()
                && (args.iter().any(|a| self.has_summary_arg(a))
                    || spread_tail
                        .as_ref()
                        .is_some_and(|(_, t)| self.has_summary_arg(t)))
            {
                self.summary_lost = true;
            }
            return Value::Unknown;
        }
        // When `func.this` may dispatch to a subclass, structural `implements`
        // type, or DI-overridden implementation not guaranteed to match `func`,
        // an alternative runtime override could mutate any local array or
        // tracked object passed in `args`: invalidate them before inlining.
        let callee_dispatch_exact = match &func.this {
            Value::Instance(inst) => {
                (inst.container || inst.fields.is_some())
                    && inst
                        .class
                        .class
                        .id
                        .as_ref()
                        .and_then(|id| id.symbol_id.get())
                        .is_some_and(|sym| {
                            !super::super::escape::class_has_subclass_or_impl(
                                self.p,
                                inst.class.file,
                                sym,
                                inst.class.class,
                            ) && (!inst.container
                                || !super::super::escape::class_has_di_override(
                                    self.p,
                                    inst.class.file,
                                    sym,
                                ))
                        })
            }
            Value::Class(c) => c
                .class
                .id
                .as_ref()
                .and_then(|id| id.symbol_id.get())
                .is_some_and(|sym| {
                    !super::super::escape::class_has_subclass_or_impl(self.p, c.file, sym, c.class)
                }),
            Value::Undefined | Value::Unknown => true,
            _ => false,
        };
        if !callee_dispatch_exact {
            for a in &args {
                self.invalidate_pushed_arrays_in(a);
                self.invalidate_tracked_objs_in(a);
            }
            if let Some((_, ref tail)) = spread_tail {
                self.invalidate_pushed_arrays_in(tail);
                self.invalidate_tracked_objs_in(tail);
            }
        }
        // The argument fields a promise counting the calls reads, as the IR
        // can name them when the call is made (the callee may change them).
        let counted_args = self.counted_calls(key).cloned().map(|decl| {
            let arg = args.first().cloned().unwrap_or(Value::Unknown);
            let vals: Vec<(String, IVal)> = decl
                .fields
                .iter()
                .map(|f| {
                    let v = path_value(&arg, std::slice::from_ref(f)).unwrap_or(Value::Unknown);
                    let iv = match &v {
                        Value::Num(n) if n.fract() == 0.0 && n.abs() < 1e15 => IVal::Int(*n as i64),
                        Value::Name(n) if !self.changed(n) && !self.dirty.contains(n) => {
                            IVal::Name(n.clone())
                        }
                        _ => IVal::Unknown,
                    };
                    (f.clone(), iv)
                })
                .collect();
            (decl.label, vals)
        });
        // The variable an answer to a provider lands in names its bind.
        let answer_hint = if self.answer_link(key).is_some() {
            self.pending_name.take()
        } else {
            None
        };
        let via = match &func.lexical_via {
            Some(via) => via.clone(),
            None => {
                let mut via = self.frame().via.to_vec();
                via.push(self.loc(span));
                Rc::new(via)
            }
        };
        let exit = self.fresh_id();
        self.frames.push(Frame {
            file: func.file,
            locals: HashMap::new(),
            env: func.env.clone(),
            this: func.this.clone(),
            via,
            exit,
            returns: Vec::new(),
            func: key,
            breakables: Vec::new(),
            home: func.home,
        });
        let bound_len = func.bound.len();
        let spread_tail = spread_tail.map(|(idx, v)| (idx + bound_len, v));
        let args: Vec<Value<'a>> = func.bound.iter().cloned().chain(args).collect();
        if let FuncKind::Function(f) = func.kind
            && super::escape::reads_this_or_arguments(f).1
        {
            for arg in &args {
                self.make_dirty(arg);
            }
            if let Some((_, ref tail)) = spread_tail {
                self.make_dirty(tail);
            }
        }
        let params = func_params(func.kind);
        for (i, param) in params.items.iter().enumerate() {
            let mut value = if let Some((spread_at, ref tail)) = spread_tail
                && i >= spread_at
            {
                tail.clone()
            } else {
                args.get(i).cloned().unwrap_or(Value::Undefined)
            };
            if let Some(init) = &param.initializer {
                value = self.with_default(value, init);
            }
            if let Some(ta) = param.type_annotation.as_deref()
                && self.is_strict_primitive_ts_type(
                    func.file,
                    &ta.type_annotation,
                    &mut std::collections::HashSet::new(),
                    0,
                )
            {
                value = self.sanitize_primitive_value(value);
            }
            if let Some(id) = param.pattern.get_binding_identifier()
                && let Some(symbol) = id.symbol_id.get()
                && self.written_through(func.file, symbol)
            {
                self.make_dirty(&value);
            }
            self.bind_pattern(&param.pattern, value);
        }
        if let Some(rest) = &params.rest {
            for v in args.iter().skip(params.items.len()) {
                self.make_dirty(v);
            }
            if let Some((_, ref tail)) = spread_tail {
                self.make_dirty(tail);
            }
            let rest_val = match &spread_tail {
                Some((_, tail)) if self.value_reaches_db_in_ctx(tail) => tail.clone(),
                Some((_, tail)) if self.has_summary_arg(tail) => Value::SummaryArg,
                Some(_) => Value::Unknown,
                None => {
                    let trailing: Vec<Value<'a>> =
                        args.iter().skip(params.items.len()).cloned().collect();
                    if trailing
                        .iter()
                        .any(|v| self.value_reaches_db_in_ctx(v) || !self.plain_data(v))
                    {
                        Value::Array(Rc::new(trailing))
                    } else if trailing.iter().any(|v| self.has_summary_arg(v)) {
                        Value::SummaryArg
                    } else {
                        Value::Unknown
                    }
                }
            };
            self.bind_pattern(&rest.rest.argument, rest_val);
        }
        let ops = self.capture(|x| match func.kind {
            FuncKind::Function(f) => {
                if let Some(body) = &f.body {
                    x.exec_func_body(&body.statements);
                }
            }
            FuncKind::Arrow(a) => x.run_arrow(a),
        });
        let frame = self.frames.pop().expect("frame pushed above");
        let site = self.site(span);
        self.block.extend(ops::eliminate_exits(ops, exit, &site));
        let mut returns = frame.returns.into_iter();
        let first = returns.next().unwrap_or(Value::Undefined);
        let mut value = forget_random(returns.fold(first, |acc, v| self.merge(acc, v)));
        let ret_ty = match func.kind {
            FuncKind::Function(f) => f.return_type.as_deref(),
            FuncKind::Arrow(a) => a.return_type.as_deref(),
        };
        if let Some(rt) = ret_ty {
            let is_prim_ret = if is_async {
                self.is_promise_of_strict_primitive(func.file, &rt.type_annotation)
            } else {
                self.is_strict_primitive_ts_type(
                    func.file,
                    &rt.type_annotation,
                    &mut std::collections::HashSet::new(),
                    0,
                )
            };
            if is_prim_ret {
                value = self.sanitize_primitive_value(value);
            }
        }
        // A cut function returns any value; a database handle it returns is
        // kept, since "any value" is never one.
        if self.is_cut(key) && !self.value_reaches_db(&value) {
            return Value::Unknown;
        }
        // A call a promise counts is an event, after the function's own
        // statements, with the argument values it was called with.
        if let Some((target, vals)) = counted_args {
            let site = self.site(span);
            self.emit(IOp::Call {
                target,
                args: vals,
                site,
            });
        }
        // A function that asks a provider about a row returns its answer,
        // after its own statements.
        if let Some(link) = self.answer_link(key).cloned()
            && !self.value_reaches_db(&value)
        {
            let row = args
                .get(link.row.1.index)
                .and_then(|a| path_value(a, &link.row.1.path))
                .and_then(|v| super::value::name_of(&v));
            let base = answer_hint.unwrap_or_else(|| "answer".into());
            let bind = self.new_bind(BindKind::Answer, None, Some(base), None);
            let site = self.site(span);
            self.emit(IOp::Ask {
                provider: link.provider,
                row: super::ops::IRow::Unique {
                    field: link.row.0,
                    value: row,
                },
                bind,
                site,
            });
            return Value::Name(Name::bind(bind));
        }
        value
    }
    fn exec_func_body(&mut self, stmts: &'a [Statement<'a>]) {
        self.exec_block(stmts);
        if !matches!(
            stmts.last(),
            Some(Statement::ReturnStatement(_) | Statement::ThrowStatement(_))
        ) {
            self.frame_mut().returns.push(Value::Undefined);
        }
    }
    pub(crate) fn run_arrow(&mut self, a: &'a ArrowFunctionExpression<'a>) {
        match &a.body {
            ArrowFunctionBody::FunctionBody(body) => self.exec_func_body(&body.statements),
            other => {
                let v = other.as_expression().map_or(Value::Unknown, |e| {
                    self.awaited = true;
                    self.eval(e)
                });
                self.frame_mut().returns.push(v);
            }
        }
    }
    /// A call the extractor cannot follow: harmless unless it can reach the
    /// database.
    pub(crate) fn unknown_call(
        &mut self,
        call: &'a CallExpression<'a>,
        member: Option<(&'a Expression<'a>, &str)>,
    ) -> Value<'a> {
        self.unknown_call_with_recv(call, member, None)
    }
    pub(super) fn unknown_call_with_recv(
        &mut self,
        call: &'a CallExpression<'a>,
        member: Option<(&'a Expression<'a>, &str)>,
        receiver: Option<&Value<'a>>,
    ) -> Value<'a> {
        if let Some((object, prop)) = member {
            // A call of the data-access library on a client the extractor lost track of.
            let data = self.p.data;
            if let Some(v) = data.lost_call(self, call, object, prop) {
                return v;
            }
        }
        let args = self.eval_args(&call.arguments);
        // The callee counts too: `handlers[kind](id)` may run a closure that
        // writes, and a receiver may be a service the extractor lost track of.
        let callee_expr: &'a Expression<'a> = match member {
            Some((object, _)) => object,
            None => &call.callee,
        };
        let pure_arg_method = self.note_lost_call(call, member, receiver, &args);
        let arg_has_summary_arg =
            !self.summarizing.is_empty() && args.iter().any(|a| self.has_summary_arg(a));
        let is_value_preserving = self.is_value_preserving_builtin(call, member);
        if let Some((obj_expr, prop)) = member {
            let is_coll_mutator = matches!(
                prop,
                "push" | "unshift" | "splice" | "fill" | "copyWithin" | "set" | "add"
            );
            let is_obj_mutator = (self.is_global(obj_expr, "Object")
                && matches!(
                    prop,
                    "assign" | "defineProperty" | "defineProperties" | "setPrototypeOf"
                ))
                || (self.is_global(obj_expr, "Reflect")
                    && matches!(prop, "set" | "defineProperty" | "setPrototypeOf"));
            // Track process-local class-bearing mutables (`map.set('k', CancelWorker)`,
            // `Object.assign(box, { C: CancelWorker })`) without touching `shared_db` (#205).
            if is_coll_mutator
                && args.iter().any(|a| self.value_reaches_db_or_class(a))
                && let Some(recv) = receiver
            {
                for id in super::bind::collect_mutable_ids_dedup(std::slice::from_ref(recv)) {
                    self.taint_class_mutable(id);
                }
            } else if is_obj_mutator
                && args.len() > 1
                && args[1..].iter().any(|a| self.value_reaches_db_or_class(a))
                && let Some(target) = args.first()
            {
                for id in super::bind::collect_mutable_ids_dedup(std::slice::from_ref(target)) {
                    self.taint_class_mutable(id);
                }
            }
            if !self.summarizing.is_empty() && arg_has_summary_arg {
                if is_coll_mutator {
                    match receiver {
                        Some(Value::Mutable(id)) => self.taint_summary_arg_mutable(*id),
                        Some(Value::Instance(_) | Value::Class(_)) => {
                            self.summary_lost = true;
                        }
                        _ => self.taint_summary_arg_expr_target(obj_expr),
                    }
                } else if is_obj_mutator {
                    match args.first() {
                        Some(Value::Mutable(id)) => self.taint_summary_arg_mutable(*id),
                        Some(Value::Instance(_) | Value::Class(_)) => {
                            self.summary_lost = true;
                        }
                        _ => {
                            if let Some(target_expr) =
                                call.arguments.first().and_then(Argument::as_expression)
                            {
                                self.taint_summary_arg_expr_target(target_expr);
                            }
                        }
                    }
                }
            }
        }
        // Inside a detached summary, any non-read-only unknown call receiving
        // `Value::Mutable` ids may link them to another container (e.g.
        // `globalArr.push(local)`, `this.items.push(local)`), attach them to a
        // caller argument (`lodash.merge(box, { sub: local })`, `box.push(local)`),
        // or store them externally (`externalCache.put('k', local)`), so later
        // genuine DB writes to `local` must promote to `shared_db` (#205).
        if !self.summarizing.is_empty() && !pure_arg_method {
            let mut mut_ids = super::bind::collect_mutable_ids_dedup(&args);
            if let Some(recv) = receiver {
                mut_ids.extend(super::bind::collect_mutable_ids_dedup(
                    std::slice::from_ref(recv),
                ));
                mut_ids.sort_unstable();
                mut_ids.dedup();
            }
            if mut_ids.len() >= 2 {
                let first = mut_ids[0];
                for &other in &mut_ids[1..] {
                    self.link_mutable_pair(first, other);
                }
            }
            let any_summary_arg =
                arg_has_summary_arg || receiver.is_some_and(|r| self.has_summary_arg(r));
            if any_summary_arg
                && (!is_value_preserving || member.is_some_and(|(_, p)| p == "assign"))
            {
                for &id in &mut_ids {
                    self.taint_summary_arg_mutable(id);
                }
            }
            if !is_value_preserving || member.is_some_and(|(_, p)| p == "assign") {
                for &id in &mut_ids {
                    self.taint_summary_escaped_mutable(id);
                }
            }
        }
        let propagates_arg = arg_has_summary_arg && is_value_preserving;
        let prim_receiver = member.is_some_and(|(obj_expr, prop)| {
            !self.writes.builtin_proto_written
                && !self.writes.symbol_tampered
                && !self.writes.writes(prop)
                && !self.writes.accessor(prop)
                && receiver.is_none_or(|r| !self.has_concrete_db_handle(r))
                && self.expr_is_strict_primitive_ts(obj_expr)
        });
        let reaches = if self.include_classes_in_ctx() {
            args.iter().any(|a| self.value_reaches_db_or_class(a))
                || (!prim_receiver
                    && (receiver.is_some_and(|r| self.value_reaches_db_or_class(r))
                        || self.expr_reaches_db_or_class(callee_expr, false)))
        } else {
            args.iter().any(|a| self.value_reaches_db(a))
                || (!prim_receiver && self.expr_reaches_db(callee_expr, false))
        };
        for arg in &args {
            self.make_dirty(arg);
            self.invalidate_pushed_arrays_in(arg);
            self.invalidate_tracked_objs_in(arg);
        }
        if let Some(recv) = receiver {
            self.invalidate_tracked_objs_in(recv);
            let readonly_array_method = member.is_some_and(|(_, p)| {
                matches!(
                    p,
                    "filter"
                        | "map"
                        | "slice"
                        | "find"
                        | "some"
                        | "every"
                        | "includes"
                        | "indexOf"
                        | "lastIndexOf"
                        | "forEach"
                        | "reduce"
                        | "flatMap"
                        | "join"
                        | "concat"
                        | "at"
                )
            });
            if !readonly_array_method {
                self.invalidate_pushed_arrays_in(recv);
            }
        }
        let fragment = args.iter().any(|v| self.value_has_sql(v));
        let db_return = if reaches {
            // An unknown mutator call (`Object.assign(box, { d })`, `arr.push(d)`,
            // `map.set(k, d)`, `Object.defineProperty(this, 'd', ...)`, `Reflect.set(...)`)
            // may store the DB-reaching argument into any container or object passed as
            // receiver or argument, surviving a later transaction rollback (#73).
            let db_arg = args
                .iter()
                .find(|a| self.value_reaches_db_in_ctx(a))
                .cloned()
                .unwrap_or(Value::Reaching(Rc::new(Vec::new())));
            self.taint_unknown_call_targets(
                member,
                &call.arguments,
                &args,
                receiver,
                &db_arg,
                call.span,
            );
            self.call_havoc(call.span);
            let callee = self.p.span_text(self.file(), call.callee.span()).to_owned();
            self.mark_sites(callee_expr);
            self.mark_arg_sites(&call.arguments);
            self.havoc_all(
                call.span,
                format!(
                    "passes database access to `{callee}`, which the extractor cannot follow: anything may happen to tracked rows here"
                ),
            );
            Some(Value::Reaching(Rc::new(vec![db_arg])))
        } else {
            None
        };
        if fragment {
            // What it returns may be an SQL fragment built from them.
            return Value::Sql(Rc::new(Sql {
                text: String::new(),
                params: Vec::new(),
                dynamic: true,
            }));
        }
        db_return.unwrap_or_else(|| {
            if let Some(Value::Mutable(id)) = receiver
                && self.process_db.class_containers.contains(id)
                && member.is_some_and(|(_, p)| {
                    matches!(
                        p,
                        "get" | "pop" | "shift" | "at" | "find" | "values" | "entries" | "slice"
                    )
                })
            {
                Value::Mutable(*id)
            } else if pure_arg_method || propagates_arg {
                Value::SummaryArg
            } else {
                Value::Unknown
            }
        })
    }
    /// Value-preserving / coercion / container built-ins whose return value
    /// carries an argument value through without I/O (`Promise.resolve(fn)`,
    /// `String(k)`, `Object.values({ fn })`, `Array.from([fn])`, `Reflect.get`,
    /// `structuredClone`, etc., #131).
    fn is_value_preserving_builtin(
        &self,
        call: &'a CallExpression<'a>,
        member: Option<(&'a Expression<'a>, &str)>,
    ) -> bool {
        if let Some((obj_expr, prop)) = member {
            (self.is_global(obj_expr, "Promise") && matches!(prop, "resolve" | "reject"))
                || (self.is_global(obj_expr, "Object")
                    && matches!(
                        prop,
                        "assign"
                            | "create"
                            | "freeze"
                            | "seal"
                            | "keys"
                            | "values"
                            | "entries"
                            | "fromEntries"
                            | "getOwnPropertyNames"
                            | "getOwnPropertyDescriptor"
                            | "getOwnPropertyDescriptors"
                            | "getPrototypeOf"
                    ))
                || (self.is_global(obj_expr, "Array") && matches!(prop, "from" | "of"))
                || (self.is_global(obj_expr, "Reflect") && prop == "get")
                || (self.is_global(obj_expr, "JSON") && matches!(prop, "parse" | "stringify"))
        } else {
            [
                "String",
                "Number",
                "Boolean",
                "BigInt",
                "Symbol",
                "Array",
                "Object",
                "encodeURI",
                "encodeURIComponent",
                "decodeURI",
                "decodeURIComponent",
                "atob",
                "btoa",
                "parseInt",
                "parseFloat",
                "structuredClone",
            ]
            .iter()
            .any(|g| self.is_global(&call.callee, g))
        }
    }
    /// Runs `f` while snapshotting side-effect sets/counters and `self.uncovered`,
    /// restoring `self.uncovered` to its prior state and returning
    /// `(value, ops, is_read_only, has_raw_or_unknown_db, new_uncovered)` (#60).
    pub(crate) fn with_read_only_check<R>(
        &mut self,
        f: impl FnOnce(&mut Self) -> (R, Vec<IOp>),
    ) -> (R, Vec<IOp>, bool, bool, BTreeSet<crate::ir::Uncovered>) {
        let untracked_writes = self.untracked_writes.len();
        let saved_moved = std::mem::take(&mut self.moved_keys);
        let saved_lost = std::mem::take(&mut self.lost_queues);
        let saved_visited = std::mem::take(&mut self.visited);
        let detached_before = DETACHED_SUMMARY_HITS.with(Cell::get);
        let after_commit: usize = self.after_commit.values().map(Vec::len).sum();
        let saved_uncovered = std::mem::take(&mut self.uncovered);
        let (value, ops) = f(self);
        let new_uncovered = std::mem::replace(&mut self.uncovered, saved_uncovered);
        let new_moved = std::mem::replace(&mut self.moved_keys, saved_moved);
        let new_lost = std::mem::replace(&mut self.lost_queues, saved_lost);
        let new_visited = std::mem::replace(&mut self.visited, saved_visited);
        let detached_ran = DETACHED_SUMMARY_HITS.with(Cell::get) != detached_before;
        let (all_model_reads, has_raw_or_unknown_db) = self.classify_visited(&new_visited);
        let has_unmodeled_db = has_raw_or_unknown_db || detached_ran;
        self.moved_keys.extend(new_moved.iter().cloned());
        self.lost_queues.extend(new_lost.iter().copied());
        self.visited.extend(new_visited);
        let after_commit_now: usize = self.after_commit.values().map(Vec::len).sum();
        let ok = new_uncovered.is_empty()
            && self.untracked_writes.len() == untracked_writes
            && new_moved.is_empty()
            && new_lost.is_empty()
            && after_commit_now == after_commit
            && all_model_reads
            && !has_unmodeled_db
            && Self::is_read_only_ops(&ops);
        (value, ops, ok, has_unmodeled_db, new_uncovered)
    }
    /// Classifies the DB call sites visited during a read-only check into
    /// `(all_model_reads, has_raw_or_unknown_db)`:
    /// - `all_model_reads` is `true` only when every visited site is a
    ///   recognized read-only model method (never a write or raw SQL).
    /// - `has_raw_or_unknown_db` is `true` when any visited site is a raw SQL
    ///   tagged template, `CallShape::Raw` / `CallShape::Transaction`, or a
    ///   non-model call site (e.g. computed `client[m](...)`) that may invoke
    ///   volatile/mutating PostgreSQL functions without emitting tracked ops.
    fn classify_visited(&self, visited: &HashSet<(FileId, u32)>) -> (bool, bool) {
        if visited.is_empty() {
            return (true, false);
        }
        let mut by_file: BTreeMap<FileId, HashSet<u32>> = BTreeMap::new();
        for &(file, start) in visited {
            by_file.entry(file).or_default().insert(start);
        }
        let mut all_model_reads = true;
        let mut has_raw_or_unknown_db = false;
        for (file, starts) in by_file {
            struct Check<'p, 'a, 's> {
                p: &'p crate::project::Project<'a>,
                starts: &'s HashSet<u32>,
                seen_read: HashSet<u32>,
                seen_model_write: HashSet<u32>,
                raw_or_tx: bool,
            }
            impl<'a> Visit<'a> for Check<'_, '_, '_> {
                fn visit_tagged_template_expression(&mut self, it: &TaggedTemplateExpression<'a>) {
                    if self.starts.contains(&it.span.start) {
                        self.raw_or_tx = true;
                    }
                    walk::walk_tagged_template_expression(self, it);
                }
                fn visit_call_expression(&mut self, it: &CallExpression<'a>) {
                    if self.starts.contains(&it.span.start) {
                        match self.p.data.model_call_effect(&self.p.schema, it) {
                            Some(effect) if effect.reads() => {
                                self.seen_read.insert(it.span.start);
                            }
                            Some(_) => {
                                self.seen_model_write.insert(it.span.start);
                            }
                            None => {
                                if matches!(
                                    self.p.data.call_shape(&self.p.schema, it),
                                    Some(CallShape::Raw | CallShape::Transaction)
                                ) {
                                    self.raw_or_tx = true;
                                }
                            }
                        }
                    }
                    walk::walk_call_expression(self, it);
                }
            }
            let mut check = Check {
                p: self.p,
                starts: &starts,
                seen_read: HashSet::new(),
                seen_model_write: HashSet::new(),
                raw_or_tx: false,
            };
            check.visit_program(self.p.files[file].program);
            if check.raw_or_tx {
                has_raw_or_unknown_db = true;
                all_model_reads = false;
            }
            for &s in &starts {
                let is_read = check.seen_read.contains(&s);
                let is_write = check.seen_model_write.contains(&s);
                if !is_read || is_write {
                    all_model_reads = false;
                }
                if !is_read && !is_write {
                    has_raw_or_unknown_db = true;
                }
            }
        }
        (all_model_reads, has_raw_or_unknown_db)
    }
    /// Whether every operation in `ops` is a pure database read or pure local
    /// control flow (no writes, creates, locks, claims, transactions, havocs,
    /// provider asks, or counted calls, #60).
    pub(crate) fn is_read_only_ops(ops: &[IOp]) -> bool {
        ops.iter().all(|op| match op {
            IOp::Read { .. }
            | IOp::ReadMany { .. }
            | IOp::Aggregate { .. }
            | IOp::Throw { .. }
            | IOp::Exit(_) => true,
            IOp::If {
                then, otherwise, ..
            } => Self::is_read_only_ops(then) && Self::is_read_only_ops(otherwise),
            IOp::ForEach { body, .. } | IOp::Block { body, .. } => Self::is_read_only_ops(body),
            IOp::Create { .. }
            | IOp::Write { .. }
            | IOp::LockRow { .. }
            | IOp::LockKey { .. }
            | IOp::Tx { .. }
            | IOp::Havoc { .. }
            | IOp::Ask { .. }
            | IOp::Claim { .. }
            | IOp::Call { .. } => false,
        })
    }
    /// `Promise.all([...])` and friends: the statements its arguments start run
    /// concurrently, in no fixed order. When `Promise.all` / `Promise.allSettled`
    /// takes a literal array without spreads whose elements are provably
    /// read-only (no writes, locks, claims, transactions, havocs, or DB-reaching
    /// escapes), preserve soundness without emitting concurrency havoc (#60).
    fn concurrent_call(&mut self, call: &'a CallExpression<'a>, prop: &str) -> Value<'a> {
        const MAX_CONCURRENT_READS: usize = 3;
        if let Some(Argument::ArrayExpression(list)) = call.arguments.first()
            && call.arguments.len() == 1
        {
            let (
                (has_spread, items, elem_entries, spread_vals),
                all_ops,
                ops_read_only,
                has_raw_or_unknown_db,
                new_uncovered,
            ) = self.with_read_only_check(|x| {
                let mut has_spread = false;
                let mut items: Vec<Value<'a>> = Vec::new();
                let mut elem_entries: Vec<(Vec<IOp>, bool)> = Vec::new();
                let mut all_ops: Vec<IOp> = Vec::new();
                let mut spread_vals: Vec<Value<'a>> = Vec::new();
                for element in &list.elements {
                    match element {
                        ArrayExpressionElement::SpreadElement(s) => {
                            has_spread = true;
                            let mut val = Value::Unknown;
                            let ops = x.capture(|y| {
                                val = y.eval(&s.argument);
                            });
                            all_ops.extend(ops);
                            spread_vals.push(val);
                        }
                        ArrayExpressionElement::Elision(_) => {
                            items.push(Value::Undefined);
                        }
                        other => match other.as_expression() {
                            Some(e) => {
                                let prev_ran_async = x.ran_async;
                                x.ran_async = false;
                                let mut item = Value::Unknown;
                                let elem_ops = x.capture(|y| {
                                    y.awaited = true;
                                    item = y.eval(e);
                                });
                                let elem_ran_async = x.ran_async;
                                x.ran_async = prev_ran_async || elem_ran_async;
                                // An async element with zero DB statements turns throws
                                // into rejected promises rather than throwing before
                                // concurrent siblings start (#100 R1 #7).
                                let kept = if elem_ran_async && statements(&elem_ops) == 0 {
                                    Vec::new()
                                } else {
                                    elem_ops
                                };
                                all_ops.extend(kept.iter().cloned());
                                elem_entries.push((kept, elem_ran_async));
                                items.push(item);
                            }
                            None => items.push(Value::Unknown),
                        },
                    }
                }
                ((has_spread, items, elem_entries, spread_vals), all_ops)
            });
            let reaches_db = items.iter().any(|v| self.value_reaches_db_in_ctx(v))
                || spread_vals.iter().any(|v| self.value_reaches_db_in_ctx(v));
            let has_summary_arg = !self.summarizing.is_empty()
                && (items.iter().any(|v| self.has_summary_arg(v))
                    || spread_vals.iter().any(|v| self.has_summary_arg(v)));

            if matches!(prop, "all" | "allSettled") && !has_spread && !reaches_db && ops_read_only {
                let active: Vec<&Vec<IOp>> = elem_entries
                    .iter()
                    .filter(|(ops, _)| statements(ops) > 0)
                    .map(|(ops, _)| ops)
                    .collect();
                if prop == "allSettled" {
                    // `Promise.allSettled` never rejects on async promise
                    // rejections and wraps elements in `{ status, value/reason }`.
                    // With every element proven read-only and a conservative
                    // `Value::Unknown` result, only synchronous non-DB control
                    // flow before settling remains observable.
                    for (ops, ran_async) in &elem_entries {
                        if !ran_async && statements(ops) == 0 {
                            self.block.extend(ops.iter().cloned());
                        }
                    }
                    if !active.is_empty() {
                        self.clock += 1;
                    }
                    return if has_summary_arg {
                        Value::SummaryArg
                    } else {
                        Value::Unknown
                    };
                }
                if active.len() <= 1 {
                    self.block.extend(all_ops);
                    if !active.is_empty() {
                        self.clock += 1;
                    }
                    return Value::Array(Rc::new(items));
                }
                if active.len() <= MAX_CONCURRENT_READS
                    && active.iter().all(|ops| statements(ops) == 1)
                {
                    for (ops, _) in &elem_entries {
                        if statements(ops) == 0 {
                            self.block.extend(ops.iter().cloned());
                        }
                    }
                    let perms = permutations(&active);
                    let site = self.site(call.span);
                    self.block.extend(chain_opaque(&site, perms));
                    self.clock += 1;
                    return Value::Array(Rc::new(items));
                }
            }

            // `race`, `any`, `allSettled` (when not provably read-only), and
            // dynamic spreads settle/swallow rejections or run with unmodeled
            // concurrency even at a single DB statement; raw/unmodeled DB calls
            // may invoke mutating SQL functions without emitting tracked ops.
            let limit = if matches!(prop, "race" | "any" | "allSettled") || has_spread {
                1
            } else {
                2
            };
            if has_raw_or_unknown_db || statements(&all_ops) >= limit {
                self.havoc_all(
                    call.span,
                    format!(
                        "database statements that run concurrently (`Promise.{prop}`): their order is not modeled, anything may happen to tracked rows here"
                    ),
                );
            } else {
                self.uncovered.extend(new_uncovered);
                self.block.extend(all_ops);
            }
            if reaches_db {
                self.havoc_all(
                    call.span,
                    format!(
                        "passes database access to `Promise.{prop}`, which the extractor cannot follow: anything may happen to tracked rows here"
                    ),
                );
            }
            return if has_summary_arg {
                Value::SummaryArg
            } else {
                Value::Unknown
            };
        }

        let mut args = Vec::new();
        let ops = self.capture(|x| {
            args = x.eval_args(&call.arguments);
        });
        // `race`, `any`, and `allSettled` settle or swallow rejections while
        // statements run.
        let limit = if matches!(prop, "race" | "any" | "allSettled") {
            1
        } else {
            2
        };
        if statements(&ops) >= limit {
            self.havoc_all(
                call.span,
                format!(
                    "database statements that run concurrently (`Promise.{prop}`): their order is not modeled, anything may happen to tracked rows here"
                ),
            );
        } else {
            self.block.extend(ops);
        }
        if args.iter().any(|a| self.value_reaches_db_in_ctx(a)) {
            self.havoc_all(
                call.span,
                format!(
                    "passes database access to `Promise.{prop}`, which the extractor cannot follow: anything may happen to tracked rows here"
                ),
            );
        }
        if !self.summarizing.is_empty() && args.iter().any(|a| self.has_summary_arg(a)) {
            Value::SummaryArg
        } else {
            Value::Unknown
        }
    }
    /// A call on a value chosen at run time that may reach the database.
    fn reaching_call(&mut self, call: &'a CallExpression<'a>, alts: &[Value<'a>]) -> Value<'a> {
        self.reaching_call_method(call, alts, None)
    }
    fn reaching_call_method(
        &mut self,
        call: &'a CallExpression<'a>,
        alts: &[Value<'a>],
        prop: Option<&str>,
    ) -> Value<'a> {
        let args = self.eval_args(&call.arguments);
        if !self.summarizing.is_empty() {
            for id in super::bind::collect_mutable_ids_dedup(&args) {
                self.taint_summary_escaped_mutable(id);
            }
            if prop.is_some_and(|p| {
                matches!(
                    p,
                    "push" | "unshift" | "splice" | "fill" | "copyWithin" | "set" | "add"
                )
            }) && args.iter().any(|a| self.value_reaches_db_in_ctx(a))
            {
                self.taint_target_object(&Value::Reaching(Rc::new(Vec::new())), None);
            }
        }
        self.call_havoc(call.span);
        self.mark_sites(&call.callee);
        for alt in alts {
            self.mark_value_sites(alt);
        }
        self.havoc_all(
            call.span,
            "calls code the extractor cannot pin down (chosen at run time, or held by a parameter of an entry point of generic mode) that may reach the database: anything may happen to tracked rows here",
        );
        Value::Unknown
    }
    /// `f.bind(thisArg, ...)`, `f.call(thisArg, ...)`, `f.apply(thisArg, [...])`.
    fn function_method(
        &mut self,
        call: &'a CallExpression<'a>,
        f: &Rc<Func<'a>>,
        prop: &str,
    ) -> Value<'a> {
        let (args, spread_tail) = self.eval_args_spread(&call.arguments);
        // `fn.{bind,call,apply}(...unknownSpread)`: cannot track exact `thisArg`
        // or bound arity, so collapse the whole class (#66 review round 2).
        if let Some((_, ref tail)) = spread_tail {
            for a in &args {
                self.make_dirty(a);
            }
            self.make_dirty(tail);
            let mut alts = Vec::new();
            let fv = Value::Func(f.clone());
            if self.value_reaches_db_in_ctx(&fv) {
                alts.push(fv);
            }
            for a in &args {
                if self.value_reaches_db_in_ctx(a) {
                    alts.push(a.clone());
                }
            }
            if self.value_reaches_db_in_ctx(tail) {
                alts.push(tail.clone());
            }
            let has_arg = !self.summarizing.is_empty()
                && (self.has_summary_arg(tail) || args.iter().any(|a| self.has_summary_arg(a)));
            if prop == "bind" {
                return if alts.is_empty() {
                    if has_arg {
                        Value::SummaryArg
                    } else {
                        Value::Unknown
                    }
                } else {
                    Value::Reaching(Rc::new(alts))
                };
            }
            if has_arg {
                self.summary_lost = true;
            }
            if !alts.is_empty() {
                for alt in &alts {
                    self.mark_value_sites(alt);
                }
                self.havoc_all(
                    call.span,
                    "calls code the extractor cannot pin down (chosen at run time, or held by a parameter of an entry point of generic mode) that may reach the database: anything may happen to tracked rows here",
                );
            }
            return Value::Unknown;
        }
        let this = match f.kind {
            FuncKind::Arrow(_) => f.this.clone(),
            FuncKind::Function(_) if f.this_bound => f.this.clone(),
            FuncKind::Function(_) => args.first().cloned().unwrap_or(Value::Undefined),
        };
        let rest: Vec<Value<'a>> = args.iter().skip(1).cloned().collect();
        let mut bound = f.bound.clone();
        if prop == "bind" {
            bound.extend(rest.iter().cloned());
        }
        let rebound = Rc::new(Func {
            file: f.file,
            kind: f.kind,
            this,
            lexical_via: f.lexical_via.clone(),
            name: f.name.clone(),
            home: f.home,
            bound,
            env: f.env.clone(),
            this_bound: f.this_bound || prop == "bind",
        });
        match prop {
            "bind" => Value::Func(rebound),
            "call" => {
                self.call_resolved(call.span, rebound.key());
                let rest_spread = spread_tail.map(|(idx, v)| (idx.saturating_sub(1), v));
                self.call_func_with_spread(&rebound, rest, rest_spread, call.span)
            }
            _ => {
                self.call_resolved(call.span, rebound.key());
                let (list, apply_spread) = match args.get(1) {
                    Some(Value::Array(items)) if spread_tail.is_none() => (items.to_vec(), None),
                    Some(Value::Null | Value::Undefined) | None if spread_tail.is_none() => {
                        (Vec::new(), None)
                    }
                    Some(other) => {
                        self.make_dirty(other);
                        if self.value_reaches_db_in_ctx(other) {
                            let reaching = Value::Reaching(Rc::new(vec![other.clone()]));
                            (vec![reaching.clone(); 8], Some((0, reaching)))
                        } else if self.has_summary_arg(other) {
                            (vec![Value::SummaryArg; 8], Some((0, Value::SummaryArg)))
                        } else {
                            (vec![Value::Unknown; 8], Some((0, Value::Unknown)))
                        }
                    }
                    None => match spread_tail {
                        Some((_, tail)) => {
                            self.make_dirty(&tail);
                            if self.value_reaches_db_in_ctx(&tail) {
                                (vec![tail.clone(); 8], Some((0, tail)))
                            } else if self.has_summary_arg(&tail) {
                                (vec![Value::SummaryArg; 8], Some((0, Value::SummaryArg)))
                            } else {
                                (vec![Value::Unknown; 8], Some((0, Value::Unknown)))
                            }
                        }
                        None => (vec![Value::Unknown; 8], Some((0, Value::Unknown))),
                    },
                };
                self.call_func_with_spread(&rebound, list, apply_spread, call.span)
            }
        }
    }
    /// `super.method(...)`: the parent of the class that declares the running method.
    fn super_call(&mut self, call: &'a CallExpression<'a>, prop: &str) -> Value<'a> {
        let home = self.frame().home;
        let this = self.frame().this.clone();
        // `super.m(...)` inside an object literal method (no declaring class)
        // or on a receiver whose prototype may be anything: havoc.
        if home.is_none() || matches!(this, Value::Reaching(_)) {
            self.eval_args(&call.arguments);
            self.havoc_all(
                call.span,
                format!("`super.{prop}` on an object whose prototype the extractor cannot pin down: anything may happen to tracked rows here"),
            );
            return Value::Unknown;
        }
        let parent = home.and_then(|home| self.super_class(home));
        let mut class = parent;
        while let Some(c) = class {
            for element in &c.class.body.body {
                if let ClassElement::MethodDefinition(m) = element
                    && !m.r#static
                    && m.kind == MethodDefinitionKind::Method
                    && m.value.body.is_some()
                    && m.key.is_specific_static_name(prop)
                {
                    let f = class_method(c, &m.value, this, Some(prop));
                    return self.call_value(call, f);
                }
            }
            class = self.super_class(c);
        }
        let reaches = match parent {
            Some(p) => {
                let this = self.frame().this.clone();
                self.parent_reaches_db(p, &this)
            }
            None => false,
        };
        self.eval_args(&call.arguments);
        if reaches {
            self.havoc_all(
                call.span,
                format!("`super.{prop}` the extractor cannot find: anything may happen to tracked rows here"),
            );
        }
        Value::Unknown
    }
    pub(super) fn mark_arg_sites(&mut self, args: &'a [Argument<'a>]) {
        for arg in args {
            if let Some(e) = arg.as_expression() {
                self.mark_sites(e);
            }
        }
    }
    pub(crate) fn run_transaction(
        &mut self,
        callback: &Rc<Func<'a>>,
        isolation: Isolation,
        wrapper: Option<String>,
        site: ops::Site,
        span: Span,
    ) -> Value<'a> {
        let id = self.fresh_id();
        self.txs.push(id);
        let mut value = Value::Unknown;
        let body =
            self.capture(|x| value = x.call_func(callback, vec![Value::Db(Handle::Tx(id))], span));
        self.txs.pop();
        self.emit(IOp::Tx {
            isolation,
            wrapper,
            site,
            body,
        });
        value
    }
    /// Dispatches `client.<model>.<method>(args)` after evaluating arguments
    /// once, expanding any bounded `Value::CondObj` trees (from conditional
    /// spreads in `data` / `where`, #100) into `IOp::If` branches, and lifting
    /// top-level `AND` compare-and-set / parent-relation filters so the
    /// data-access layer preserves them (#100).
    fn dispatch_model_call(
        &mut self,
        call: &'a CallExpression<'a>,
        h: Handle,
        model: usize,
        method: &str,
    ) -> Value<'a> {
        let args = self.eval_args(&call.arguments);
        let mut budget = MAX_COND_LEAVES;
        self.expand_model_call(call, h, model, method, args, &mut budget)
    }
    fn expand_model_call(
        &mut self,
        call: &'a CallExpression<'a>,
        h: Handle,
        model: usize,
        method: &str,
        mut args: Vec<Value<'a>>,
        budget: &mut usize,
    ) -> Value<'a> {
        if let Some((cond, site, then_args, else_args)) = split_first_cond_in_args(&args, 0) {
            if *budget >= 2 {
                *budget -= 1;
                let mut tv = Value::Unknown;
                let then = self.capture(|x| {
                    tv = x.expand_model_call(call, h, model, method, then_args, budget);
                });
                let mut ev = Value::Unknown;
                let otherwise = self.capture(|x| {
                    ev = x.expand_model_call(call, h, model, method, else_args, budget);
                });
                if !then.is_empty() || !otherwise.is_empty() {
                    self.emit(IOp::If {
                        cond,
                        site,
                        then,
                        otherwise,
                    });
                }
                return self.merge(tv, ev);
            }
            // Branch budget exhausted: collapse remaining conditional objects
            // (preserving closed key sets when every leaf is a non-opaque `Obj`,
            // falling back to `Unknown` otherwise, #200).
            args = args
                .into_iter()
                .map(|a| self.collapse_cond_in_value(a))
                .collect();
        }
        args = args.into_iter().map(unwrap_cond_leaves).collect();
        self.lift_where_and_filters(model, &mut args);
        self.pre_eval_args = Some(args);
        let data = self.p.data;
        let out = data.model_call(self, call, h, model, method);
        self.pre_eval_args = None;
        out
    }
    /// Lifts unambiguous top-level `AND` compare-and-set (`status: row.status`)
    /// and parent relation filters (`order: { status: ACTIVE }`, plus its FK)
    /// onto `where`'s top-level properties (while keeping `AND` intact so
    /// `status_filter`, `num_filter`, `where_exact`, `where_only_names_row`,
    /// and `lookups_by_set_later` remain conservative/exact, #100).
    fn lift_where_and_filters(&self, model: usize, args: &mut [Value<'a>]) {
        let Some(entity) = self.model_entity[model] else {
            return;
        };
        let Some(Value::Object(opts)) = args.first() else {
            return;
        };
        if opts.opaque {
            return;
        }
        let t = &self.p.data.table;
        let where_key = &t.args.r#where;
        let Value::Object(w) = opts.get(where_key) else {
            return;
        };
        if w.opaque || matches!(w.get(&t.filter.and), Value::Undefined) {
            return;
        }
        let mut clauses: Vec<Rc<Obj<'a>>> = Vec::new();
        collect_and_clauses(&w, &t.filter.and, &mut clauses, 0);
        if clauses.is_empty() {
            return;
        }
        let mut lifted: Vec<(String, Value<'a>)> = Vec::new();
        // 1. Compare-and-set (`status: current.status` or `{ equals: current.status }`).
        if let Some(status_field) = self.ents[entity].status_field.as_deref()
            && matches!(w.get(status_field), Value::Undefined)
        {
            for clause in &clauses {
                let raw = clause.get(status_field);
                let inner = match &raw {
                    Value::Object(o) if !o.opaque && o.props.len() == 1 => o.get(&t.filter.equals),
                    other => other.clone(),
                };
                if let Value::Status(bind) = inner
                    && self.binds[bind].entity == Some(entity)
                {
                    lifted.push((status_field.to_owned(), raw));
                    break;
                }
            }
        }
        // 2. Parent relation filters (`relation: { ... }`) and their FK values.
        let schema_model = &self.p.schema.models[self.ents[entity].model];
        for (fk, target, _) in schema_model.relations() {
            let Some(relation) = schema_model.relation_field(&fk.name) else {
                continue;
            };
            if !self
                .ents
                .iter()
                .any(|e| self.p.schema.models[e.model].name == target)
            {
                continue;
            }
            if matches!(w.get(relation), Value::Undefined) {
                for clause in &clauses {
                    if let Value::Object(rel_obj) = clause.get(relation)
                        && !rel_obj.opaque
                        && !rel_obj.has(&t.filter.is_not)
                    {
                        lifted.push((relation.to_owned(), Value::Object(rel_obj)));
                        break;
                    }
                }
            }
            if matches!(w.get(&fk.name), Value::Undefined) {
                for clause in &clauses {
                    let raw = clause.get(&fk.name);
                    let named = match &raw {
                        Value::Object(o) if !o.opaque && o.props.len() == 1 => {
                            o.get(&t.filter.equals)
                        }
                        other => other.clone(),
                    };
                    if name_of(&named).is_some() {
                        lifted.push((fk.name.clone(), raw));
                        break;
                    }
                }
            }
        }
        if lifted.is_empty() {
            return;
        }
        let mut new_w = (*w).clone();
        new_w.props.extend(lifted);
        let mut new_opts = (**opts).clone();
        new_opts
            .props
            .push((where_key.clone(), Value::Object(Rc::new(new_w))));
        args[0] = Value::Object(Rc::new(new_opts));
    }
}

fn collect_and_clauses<'a>(obj: &Obj<'a>, and_key: &str, out: &mut Vec<Rc<Obj<'a>>>, depth: u32) {
    if depth > 6 {
        return;
    }
    match obj.get(and_key) {
        Value::Object(inner) if !inner.opaque => {
            out.push(inner.clone());
            collect_and_clauses(&inner, and_key, out, depth + 1);
        }
        Value::Array(items) => {
            for item in items.iter() {
                if let Value::Object(inner) = item
                    && !inner.opaque
                {
                    out.push(inner.clone());
                    collect_and_clauses(inner, and_key, out, depth + 1);
                }
            }
        }
        _ => {}
    }
}

/// Finds the first `Value::CondObj` inside `args` (up to depth 6) and returns
/// `(cond, site, then_args, else_args)`.
#[allow(clippy::type_complexity)]
fn split_first_cond_in_args<'a>(
    args: &[Value<'a>],
    depth: u32,
) -> Option<(ICond, ops::Site, Vec<Value<'a>>, Vec<Value<'a>>)> {
    let mut visited = HashMap::new();
    for (i, arg) in args.iter().enumerate() {
        if let Some((cond, site, tv, ev)) = split_first_cond(arg, depth, &mut visited) {
            let mut then_args = args.to_vec();
            let mut else_args = args.to_vec();
            then_args[i] = tv;
            else_args[i] = ev;
            return Some((cond, site, then_args, else_args));
        }
    }
    None
}

#[allow(clippy::type_complexity)]
fn split_first_cond<'a>(
    v: &Value<'a>,
    depth: u32,
    visited: &mut HashMap<(u8, usize), u32>,
) -> Option<(ICond, ops::Site, Value<'a>, Value<'a>)> {
    if depth > 6 {
        return None;
    }
    match v {
        Value::CondObj(c) => match c.as_ref() {
            CondObj::Leaf(leaf) => {
                let plain = CondObj::leaf_to_value(leaf);
                // Recurse into leaf's inner values in case a nested CondObj exists.
                split_first_cond(&plain, depth + 1, visited)
            }
            CondObj::Branch {
                cond,
                site,
                then,
                otherwise,
            } => {
                let tv = match then.as_ref() {
                    CondObj::Leaf(leaf) => CondObj::leaf_to_value(leaf),
                    _ => Value::CondObj(then.clone()),
                };
                let ev = match otherwise.as_ref() {
                    CondObj::Leaf(leaf) => CondObj::leaf_to_value(leaf),
                    _ => Value::CondObj(otherwise.clone()),
                };
                Some((cond.clone(), site.clone(), tv, ev))
            }
        },
        Value::Object(o) => {
            let key = (0, Rc::as_ptr(o) as usize);
            if visited.get(&key).is_some_and(|&d| d <= depth) {
                return None;
            }
            for (i, (k, pv)) in o.props.iter().enumerate() {
                // Skip a property shadowed by a later entry with the same key.
                if o.props[i + 1..].iter().any(|(k2, _)| k2 == k) {
                    continue;
                }
                if let Some((cond, site, tv, ev)) = split_first_cond(pv, depth + 1, visited) {
                    let mut then_o = (**o).clone();
                    let mut else_o = (**o).clone();
                    then_o.props[i].1 = tv;
                    else_o.props[i].1 = ev;
                    return Some((
                        cond,
                        site,
                        Value::Object(Rc::new(then_o)),
                        Value::Object(Rc::new(else_o)),
                    ));
                }
            }
            visited.insert(key, depth);
            None
        }
        Value::Array(items) => {
            let key = (1, Rc::as_ptr(items) as usize);
            if visited.get(&key).is_some_and(|&d| d <= depth) {
                return None;
            }
            for (i, iv) in items.iter().enumerate() {
                if let Some((cond, site, tv, ev)) = split_first_cond(iv, depth + 1, visited) {
                    let mut then_items = (**items).clone();
                    let mut else_items = (**items).clone();
                    then_items[i] = tv;
                    else_items[i] = ev;
                    return Some((
                        cond,
                        site,
                        Value::Array(Rc::new(then_items)),
                        Value::Array(Rc::new(else_items)),
                    ));
                }
            }
            visited.insert(key, depth);
            None
        }
        _ => None,
    }
}

fn unwrap_cond_leaves<'a>(v: Value<'a>) -> Value<'a> {
    if !value_contains(&v, &|x| matches!(x, Value::CondObj(_))) {
        return v;
    }
    // Borrow `v` for the entire rewrite so every `Rc` address in `memo` stays
    // alive until `memo` is dropped (no pointer-reuse ABA).
    fn walk<'a>(v: &Value<'a>, memo: &mut HashMap<(u8, usize), Value<'a>>) -> Value<'a> {
        match v {
            Value::CondObj(c) => {
                let key = (0, Rc::as_ptr(c) as usize);
                if let Some(cached) = memo.get(&key) {
                    return cached.clone();
                }
                let out = match c.as_ref() {
                    CondObj::Leaf(leaf) => {
                        let lv = CondObj::leaf_to_value(leaf);
                        walk(&lv, memo)
                    }
                    CondObj::Branch { .. } => Value::Unknown,
                };
                memo.insert(key, out.clone());
                out
            }
            Value::Object(o) => {
                let key = (1, Rc::as_ptr(o) as usize);
                if let Some(cached) = memo.get(&key) {
                    return cached.clone();
                }
                let mut next = (**o).clone();
                next.props = o
                    .props
                    .iter()
                    .map(|(k, pv)| (k.clone(), walk(pv, memo)))
                    .collect();
                let out = Value::Object(Rc::new(next));
                memo.insert(key, out.clone());
                out
            }
            Value::Array(items) => {
                let key = (2, Rc::as_ptr(items) as usize);
                if let Some(cached) = memo.get(&key) {
                    return cached.clone();
                }
                let out = Value::Array(Rc::new(items.iter().map(|x| walk(x, memo)).collect()));
                memo.insert(key, out.clone());
                out
            }
            other => other.clone(),
        }
    }
    walk(&v, &mut HashMap::new())
}

impl<'p, 'a> Extractor<'p, 'a> {
    /// Collapses any remaining `Value::CondObj` inside `v` when the model-call
    /// expansion budget is exhausted: preserves a closed (`!opaque`) `Obj`
    /// when every leaf is a non-opaque `Obj` (#200), else collapses to
    /// `Value::Unknown`.
    fn collapse_cond_in_value(&mut self, v: Value<'a>) -> Value<'a> {
        if !value_contains(&v, &|x| matches!(x, Value::CondObj(_))) {
            return v;
        }
        // Borrow `v` for the entire rewrite so every `Rc` address in `memo` stays
        // alive until `memo` is dropped (no pointer-reuse ABA).
        fn walk<'p, 'a>(
            ex: &mut Extractor<'p, 'a>,
            v: &Value<'a>,
            memo: &mut HashMap<(u8, usize), Value<'a>>,
        ) -> Value<'a> {
            match v {
                Value::CondObj(c) => {
                    let key = (0, Rc::as_ptr(c) as usize);
                    if let Some(cached) = memo.get(&key) {
                        return cached.clone();
                    }
                    let out = match ex.collapse_cond_tree_to_obj(c) {
                        Some(mut collapsed) => {
                            collapsed.props = collapsed
                                .props
                                .into_iter()
                                .map(|(k, pv)| (k, walk(ex, &pv, memo)))
                                .collect();
                            Value::Object(Rc::new(collapsed))
                        }
                        None => Value::Unknown,
                    };
                    memo.insert(key, out.clone());
                    out
                }
                Value::Object(o) => {
                    let key = (1, Rc::as_ptr(o) as usize);
                    if let Some(cached) = memo.get(&key) {
                        return cached.clone();
                    }
                    let mut next = (**o).clone();
                    next.props = o
                        .props
                        .iter()
                        .map(|(k, pv)| (k.clone(), walk(ex, pv, memo)))
                        .collect();
                    let out = Value::Object(Rc::new(next));
                    memo.insert(key, out.clone());
                    out
                }
                Value::Array(items) => {
                    let key = (2, Rc::as_ptr(items) as usize);
                    if let Some(cached) = memo.get(&key) {
                        return cached.clone();
                    }
                    let out =
                        Value::Array(Rc::new(items.iter().map(|x| walk(ex, x, memo)).collect()));
                    memo.insert(key, out.clone());
                    out
                }
                other => other.clone(),
            }
        }
        walk(self, &v, &mut HashMap::new())
    }

    /// True when `func` is a non-async, side-effect-free single-expression
    /// callback (such as `(a, b) => a.seq - b.seq` or `(x) => x.amount > 0`)
    /// that performs no calls, assignments, or getter reads.
    fn is_pure_single_expr_callback(&self, func: &Rc<Func<'a>>) -> bool {
        if !func.bound.is_empty() {
            return false;
        }
        let expr = match func.kind {
            FuncKind::Arrow(a) => {
                if a.r#async
                    || a.params.rest.is_some()
                    || a.params.items.iter().any(|p| p.initializer.is_some())
                {
                    return false;
                }
                match &a.body {
                    ArrowFunctionBody::FunctionBody(body) => match body.statements.as_slice() {
                        [Statement::ReturnStatement(r)] => match &r.argument {
                            Some(e) => e,
                            None => return false,
                        },
                        _ => return false,
                    },
                    other => match other.as_expression() {
                        Some(e) => e,
                        None => return false,
                    },
                }
            }
            FuncKind::Function(f) => {
                if f.r#async
                    || f.generator
                    || f.params.rest.is_some()
                    || f.params.items.iter().any(|p| p.initializer.is_some())
                {
                    return false;
                }
                match f.body.as_ref().map(|b| b.statements.as_slice()) {
                    Some([Statement::ReturnStatement(r)]) => match &r.argument {
                        Some(e) => e,
                        None => return false,
                    },
                    _ => return false,
                }
            }
        };
        self.expr_is_pure_callback_expr(expr)
    }

    fn expr_is_pure_callback_expr(&self, expr: &'a Expression<'a>) -> bool {
        match strip_parens(expr) {
            Expression::Identifier(_)
            | Expression::StringLiteral(_)
            | Expression::NumericLiteral(_)
            | Expression::BooleanLiteral(_)
            | Expression::NullLiteral(_)
            | Expression::BigIntLiteral(_) => true,
            Expression::StaticMemberExpression(m) => {
                !self.writes.accessor(m.property.name.as_str())
                    && self.expr_is_pure_callback_expr(&m.object)
            }
            Expression::ChainExpression(c) => match &c.expression {
                oxc_ast::ast::ChainElement::StaticMemberExpression(m) => {
                    !self.writes.accessor(m.property.name.as_str())
                        && self.expr_is_pure_callback_expr(&m.object)
                }
                _ => false,
            },
            Expression::UnaryExpression(u) => {
                !matches!(u.operator, oxc_ast::ast::UnaryOperator::Delete)
                    && self.expr_is_pure_callback_expr(&u.argument)
            }
            Expression::BinaryExpression(b) => {
                self.expr_is_pure_callback_expr(&b.left)
                    && self.expr_is_pure_callback_expr(&b.right)
            }
            Expression::LogicalExpression(l) => {
                self.expr_is_pure_callback_expr(&l.left)
                    && self.expr_is_pure_callback_expr(&l.right)
            }
            Expression::ConditionalExpression(c) => {
                self.expr_is_pure_callback_expr(&c.test)
                    && self.expr_is_pure_callback_expr(&c.consequent)
                    && self.expr_is_pure_callback_expr(&c.alternate)
            }
            Expression::CallExpression(c) => {
                !c.optional
                    && c.arguments.len() == 1
                    && c.arguments[0]
                        .as_expression()
                        .is_some_and(|a| self.expr_is_pure_callback_expr(a))
                    && (self.is_global(&c.callee, "Boolean") || self.is_global(&c.callee, "Number"))
            }
            _ => false,
        }
    }

    fn eval_pure_array_quantifier(
        &mut self,
        items: &[Value<'a>],
        pred: &Rc<Func<'a>>,
        is_every: bool,
        span: Span,
    ) -> Option<bool> {
        for (idx, item) in items.iter().enumerate() {
            let uncovered_before = self.uncovered.len();
            let untracked_before = self.untracked_writes.len();
            let mut res = Value::Unknown;
            let ops = self.capture(|x| {
                res = x.call_func(
                    pred,
                    vec![
                        item.clone(),
                        Value::Num(idx as f64),
                        Value::Array(Rc::new(items.to_vec())),
                    ],
                    span,
                );
            });
            if !ops.is_empty()
                || self.uncovered.len() != uncovered_before
                || self.untracked_writes.len() != untracked_before
            {
                return None;
            }
            let matched = truthy_concrete(&res)?;
            if is_every && !matched {
                return Some(false);
            }
            if !is_every && matched {
                return Some(true);
            }
        }
        Some(is_every)
    }

    fn eval_pure_array_filter(
        &mut self,
        items: &[Value<'a>],
        pred: &Rc<Func<'a>>,
        span: Span,
    ) -> Option<Vec<Value<'a>>> {
        let mut out = Vec::with_capacity(items.len());
        for (idx, item) in items.iter().enumerate() {
            let uncovered_before = self.uncovered.len();
            let untracked_before = self.untracked_writes.len();
            let mut res = Value::Unknown;
            let ops = self.capture(|x| {
                res = x.call_func(
                    pred,
                    vec![
                        item.clone(),
                        Value::Num(idx as f64),
                        Value::Array(Rc::new(items.to_vec())),
                    ],
                    span,
                );
            });
            if !ops.is_empty()
                || self.uncovered.len() != uncovered_before
                || self.untracked_writes.len() != untracked_before
            {
                return None;
            }
            if truthy_concrete(&res)? {
                out.push(item.clone());
            }
        }
        Some(out)
    }

    fn eval_pure_array_sort(
        &mut self,
        items: &[Value<'a>],
        cmp: &Rc<Func<'a>>,
        span: Span,
    ) -> Option<Value<'a>> {
        if items.len() <= 1 {
            return Some(Value::Array(Rc::new(items.to_vec())));
        }
        let mut exact_pairs = true;
        let mut order: Vec<usize> = (0..items.len()).collect();
        // Probe all unordered pairs to ensure comparator never throws/emits ops
        // and collect concrete orderings when available.
        let mut cmp_results: HashMap<(usize, usize), f64> = HashMap::new();
        for i in 0..items.len() {
            for j in 0..items.len() {
                if i == j {
                    continue;
                }
                let uncovered_before = self.uncovered.len();
                let untracked_before = self.untracked_writes.len();
                let mut res = Value::Unknown;
                let ops = self.capture(|x| {
                    res = x.call_func(cmp, vec![items[i].clone(), items[j].clone()], span);
                });
                if !ops.is_empty()
                    || self.uncovered.len() != uncovered_before
                    || self.untracked_writes.len() != untracked_before
                {
                    return None;
                }
                if let Value::Num(n) = res
                    && n.is_finite()
                {
                    cmp_results.insert((i, j), n);
                } else {
                    exact_pairs = false;
                }
            }
        }
        if exact_pairs {
            order.sort_by(|&a, &b| {
                if a == b {
                    std::cmp::Ordering::Equal
                } else {
                    cmp_results
                        .get(&(a, b))
                        .copied()
                        .unwrap_or(0.0)
                        .total_cmp(&0.0)
                }
            });
            let sorted: Vec<Value<'a>> = order.into_iter().map(|i| items[i].clone()).collect();
            return Some(Value::Array(Rc::new(sorted)));
        }
        // Sound over-approximation for small arrays (`len <= 3`): every
        // permutation of `items` as a `Value::OneOf`.
        Some(one_of(value_permutations(items)))
    }
}

fn is_concrete_pure_value(v: &Value<'_>) -> bool {
    match v {
        Value::Bool(_) | Value::Num(_) | Value::Str(_) | Value::Null | Value::Undefined => true,
        Value::Array(items) => items.iter().all(is_concrete_pure_value),
        _ => false,
    }
}

fn truthy_concrete(v: &Value<'_>) -> Option<bool> {
    match v {
        Value::Bool(b) => Some(*b),
        Value::Null | Value::Undefined => Some(false),
        Value::Num(n) => Some(*n != 0.0 && !n.is_nan()),
        Value::Str(s) => Some(!s.is_empty()),
        Value::Object(_) | Value::Array(_) | Value::Instance(_) | Value::Func(_) => Some(true),
        _ => None,
    }
}

fn value_permutations<'a>(items: &[Value<'a>]) -> Vec<Value<'a>> {
    let arr = |v: Vec<Value<'a>>| Value::Array(Rc::new(v));
    match items {
        [] => vec![arr(Vec::new())],
        [a] => vec![arr(vec![a.clone()])],
        [a, b] => vec![
            arr(vec![a.clone(), b.clone()]),
            arr(vec![b.clone(), a.clone()]),
        ],
        [a, b, c] => vec![
            arr(vec![a.clone(), b.clone(), c.clone()]),
            arr(vec![a.clone(), c.clone(), b.clone()]),
            arr(vec![b.clone(), a.clone(), c.clone()]),
            arr(vec![b.clone(), c.clone(), a.clone()]),
            arr(vec![c.clone(), a.clone(), b.clone()]),
            arr(vec![c.clone(), b.clone(), a.clone()]),
        ],
        _ => unreachable!("value_permutations called with at most 3 items"),
    }
}

/// What a key missing from a table may still find: the members of
/// `Object.prototype`, and those of the functions among them (`constructor`
/// is `Object`, with its static methods; the others have
/// `Function.prototype`'s).
const BUILTIN_MEMBERS: [&str; 43] = [
    "__defineGetter__",
    "__defineSetter__",
    "__lookupGetter__",
    "__lookupSetter__",
    "__proto__",
    "constructor",
    "hasOwnProperty",
    "isPrototypeOf",
    "propertyIsEnumerable",
    "toLocaleString",
    "toString",
    "valueOf",
    "apply",
    "arguments",
    "bind",
    "call",
    "caller",
    "length",
    "name",
    "prototype",
    "assign",
    "create",
    "defineProperties",
    "defineProperty",
    "entries",
    "freeze",
    "fromEntries",
    "getOwnPropertyDescriptor",
    "getOwnPropertyDescriptors",
    "getOwnPropertyNames",
    "getOwnPropertySymbols",
    "getPrototypeOf",
    "groupBy",
    "hasOwn",
    "is",
    "isExtensible",
    "isFrozen",
    "isSealed",
    "keys",
    "preventExtensions",
    "seal",
    "setPrototypeOf",
    "values",
];

/// Alternatives in a [`callee_set`] past this many are too many to follow:
/// the value stays one the code chose at run time (havoc when called).
pub(crate) const MAX_CALLEES: usize = 8;

/// The values a run-time choice among `values` may give, as one value: a
/// `OneOf` of every candidate, when each is exactly known (a project
/// function, instance, class or object literal, or a nullish value a
/// fallback replaces) and there are at most [`MAX_CALLEES`] of them. `None`
/// when one candidate is anything else: the set would leave out a target.
pub(super) fn callee_set<'a>(values: &[Value<'a>]) -> Option<Value<'a>> {
    fn flatten<'a>(v: &Value<'a>, out: &mut Vec<Value<'a>>) -> bool {
        match v {
            Value::OneOf(alts) => alts.iter().all(|a| flatten(a, out)),
            // Not an object literal: a method of one is called with `this`
            // unknown (#66 review round 2); a table of them is split instead.
            Value::Func(_)
            | Value::Instance(_)
            | Value::Class(_)
            | Value::Undefined
            | Value::Null => {
                out.push(v.clone());
                true
            }
            _ => false,
        }
    }
    let mut flat = Vec::new();
    if !values.iter().all(|v| flatten(v, &mut flat)) {
        return None;
    }
    // Code to run: a function, an instance, a class, a strategy object.
    // A choice among data stays what it was.
    let code = |v: &Value<'_>| matches!(v, Value::Func(_) | Value::Instance(_) | Value::Class(_));
    if !flat.iter().any(code) {
        return None;
    }
    let set = one_of(flat);
    match &set {
        Value::OneOf(alts) if alts.len() > MAX_CALLEES => None,
        _ => Some(set),
    }
}

/// One of `values`: the value itself when there is one, else a `OneOf`.
pub(crate) fn one_of(mut values: Vec<Value<'_>>) -> Value<'_> {
    let mut distinct: Vec<Value<'_>> = Vec::new();
    let mut flat = Vec::new();
    for v in values.drain(..) {
        match v {
            Value::OneOf(alts) => flat.extend(alts.iter().cloned()),
            v => flat.push(v),
        }
    }
    for v in flat {
        if !distinct.iter().any(|d| d.same(&v)) {
            distinct.push(v);
        }
    }
    match distinct.len() {
        0 => Value::Unknown,
        1 => distinct.pop().unwrap_or(Value::Unknown),
        _ => Value::OneOf(Rc::new(distinct)),
    }
}

/// The formal parameters of a function or arrow function.
pub(super) fn func_params<'a>(kind: FuncKind<'a>) -> &'a oxc_ast::ast::FormalParameters<'a> {
    match kind {
        FuncKind::Function(f) => &f.params,
        FuncKind::Arrow(a) => &a.params,
    }
}

/// All `k!` sequential orderings of `branches` (`k <= 3`).
fn permutations(branches: &[&Vec<IOp>]) -> Vec<Vec<IOp>> {
    match branches {
        [] => vec![Vec::new()],
        [a] => vec![(*a).clone()],
        [a, b] => vec![
            a.iter().chain(b.iter()).cloned().collect(),
            b.iter().chain(a.iter()).cloned().collect(),
        ],
        [a, b, c] => vec![
            a.iter().chain(b.iter()).chain(c.iter()).cloned().collect(),
            a.iter().chain(c.iter()).chain(b.iter()).cloned().collect(),
            b.iter().chain(a.iter()).chain(c.iter()).cloned().collect(),
            b.iter().chain(c.iter()).chain(a.iter()).cloned().collect(),
            c.iter().chain(a.iter()).chain(b.iter()).cloned().collect(),
            c.iter().chain(b.iter()).chain(a.iter()).cloned().collect(),
        ],
        _ => unreachable!("permutations called with at most 3 branches"),
    }
}

/// Statements in `ops`, counting a loop that reaches the database as many
/// and a pure loop over already-fetched rows as zero (#100).
fn statements(ops: &[IOp]) -> usize {
    ops.iter()
        .map(|op| match op {
            IOp::If {
                then, otherwise, ..
            } => statements(then) + statements(otherwise),
            IOp::Block { body, .. } => statements(body),
            IOp::ForEach { body, .. } => {
                if statements(body) > 0 {
                    2
                } else {
                    0
                }
            }
            IOp::Throw { .. } | IOp::Exit(_) => 0,
            _ => 1,
        })
        .sum()
}
