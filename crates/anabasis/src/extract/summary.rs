//! Write summaries (#125): what a method started with `void` may write.
//!
//! `void this.notifications.paymentChanged(id)` starts database work that
//! nobody waits for, typically in a hook queued to run after a commit. When
//! it runs, relative to what follows, is not modeled, so the work stays a
//! havoc at the call. Following it statement by statement pulls whole
//! subsystems into the slice; a havoc of every entity breaks every promise.
//! The summary keeps the havoc and narrows what it may touch: for each
//! tracked entity, either anything (it may create or delete rows of it,
//! or the extractor lost track) or only the tracked fields the reachable
//! writes set, on rows that exist (`ir::Op::Havoc::fields`).
//!
//! A summary belongs to the method, not to the call: it is computed once,
//! by running the method with every argument an unknown value, which the
//! extractor follows as it follows a process input. So it is used only
//! where every argument is data the database cannot be reached through (a
//! callback or a service handed in would be one the run never called).
//! Methods that start each other with `void` (a hook that retries the
//! delivery that queued it) need one pass: a summary is the union of the
//! writes its body reaches, and with unknown arguments a method started
//! again runs the same body, so a `void` of a method still being computed
//! adds nothing to that method's own summary and stands for nothing there.
//! A method in between, computed while an outer one was still open, lacks
//! that one's writes: it is used in that pass but not kept.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::rc::Rc;

use oxc_ast::ast::{CallExpression, Expression, NewExpression, Statement};
use oxc_ast_visit::{Visit, walk};
use oxc_span::Span;

use super::ops::IOp;
use super::value::{CondLeaf, CondObj, Func, FuncKind, Obj, TPart, Value};
use super::{Extractor, Frame};

/// Pure built-in data methods that cannot invoke callbacks or mutate shared
/// state when no project code writes or defines an accessor of that name (#131).
const PURE_DATA_METHODS: [&str; 25] = [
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
    "substring",
    "toFixed",
    "toISOString",
    "toLowerCase",
    "toString",
    "toUpperCase",
    "trim",
    "trimEnd",
    "trimStart",
    "valueOf",
];

/// Built-in higher-order / timer / promise APIs that invoke a callback passed
/// as an argument (#131 R2 #4).
const CALLBACK_BUILTINS: [&str; 24] = [
    "setTimeout",
    "setInterval",
    "setImmediate",
    "queueMicrotask",
    "nextTick",
    "Promise",
    "then",
    "catch",
    "finally",
    "forEach",
    "map",
    "filter",
    "flatMap",
    "reduce",
    "reduceRight",
    "find",
    "findIndex",
    "findLast",
    "findLastIndex",
    "some",
    "every",
    "sort",
    "replace",
    "replaceAll",
];

/// For each entity the work may change: `None` for anything, else the
/// tracked fields it may set on rows that exist.
pub(crate) type Summary = BTreeMap<usize, Option<BTreeSet<String>>>;

/// What tells summaries apart: the method, the class of `this`, and
/// whether the container built that instance.
pub(crate) type SummaryKey = (usize, usize, bool);

impl<'p, 'a> Extractor<'p, 'a> {
    /// `void <call>`: outside every transaction, a method that reaches the
    /// database is replaced by its summary; anything else is followed and,
    /// when it runs statements, made a havoc of every entity.
    pub(crate) fn eval_void_call(&mut self, call: &'a CallExpression<'a>) {
        if self.pure > 0 {
            return;
        }
        // `void fn(...).catch((err) => { logger.error(...); })`: when the
        // rejection handler does not reach the database, `Promise.prototype.catch`
        // and `Promise.prototype.then` are untouched, and either no project code
        // defines `.catch` or `fn` resolves exclusively to untouched `async`
        // functions (guaranteed to return a native Promise), summarize the inner
        // detached call directly instead of falling back to havoc.
        if !self.writes.writes_builtin("catch")
            && !self.writes.writes_builtin("then")
            && !self.writes.writes_builtin("Promise")
            && !self.writes.symbol_tampered
            && let Some(member) = super::interp::strip_parens(&call.callee).as_member_expression()
            && super::interp::prop_name(member) == Some("catch")
            && call.arguments.len() <= 1
            && !call
                .arguments
                .iter()
                .any(|a| matches!(a, oxc_ast::ast::Argument::SpreadElement(_)))
            && let oxc_ast::ast::Expression::CallExpression(inner) =
                super::interp::strip_parens(member.object())
            && (!self.writes.defines_method("catch") || self.call_always_returns_promise(inner))
            && call
                .arguments
                .first()
                .and_then(|a| a.as_expression())
                .is_none_or(|cb| !self.expr_reaches_db_in_ctx(cb, true))
        {
            self.eval_void_call(inner);
            return;
        }
        if !self.txs.is_empty() || self.ambient.is_some() {
            // Started inside a transaction, the work may run in it (an
            // ambient client follows the async context) or after it.
            self.eval_call(call, false);
            return;
        }
        // Every alternative of the callee (`a ? x : y`, several providers)
        // that a summary can stand for joins it; the others run as before,
        // and a `void` inside one keeps its own.
        let start = self.block.len();
        let saved = (
            self.summarize_at.replace((self.file(), call.span)),
            self.summarized.take(),
        );
        let prev_ran_async = std::mem::replace(&mut self.ran_async, false);
        self.eval_call_inner(call);
        let call_ran_async = self.ran_async;
        self.ran_async = prev_ran_async || call_ran_async;
        let summary = self.summarized.take();
        (self.summarize_at, self.summarized) = saved;
        self.detach_unawaited(start, false, call_ran_async, call.span);
        if let Some(summary) = summary {
            self.emit_summary(&summary, call.span);
        }
    }

    /// Whether `call` resolves purely to one or more untouched `async` project
    /// functions (which ECMAScript guarantees return a native `Promise`, never
    /// a custom `{ catch() {} }` object or synchronous throw).
    pub(super) fn call_always_returns_promise(
        &mut self,
        call: &'a oxc_ast::ast::CallExpression<'a>,
    ) -> bool {
        if self.writes.builtin_proto_written || self.writes.symbol_tampered {
            return false;
        }
        let callee_expr = super::interp::strip_parens(&call.callee);
        if let Some(member) = callee_expr.as_member_expression() {
            let Some(prop) = super::interp::prop_name(member) else {
                return false;
            };
            if self.writes.writes_prop_or_field_static(prop) || self.writes.accessor(prop) {
                return false;
            }
        } else if let oxc_ast::ast::Expression::Identifier(id) = callee_expr {
            if let Some(sym) = self.symbol_of(self.file(), id) {
                let scoping = self.p.files[self.file()].semantic.scoping();
                if scoping.symbol_is_mutated(sym) || scoping.symbol_redeclarations(sym).len() > 1 {
                    return false;
                }
            }
        } else {
            return false;
        }
        fn is_async_value(v: &Value<'_>) -> bool {
            match v {
                Value::Func(f) => match f.kind {
                    super::value::FuncKind::Function(func) => func.r#async,
                    super::value::FuncKind::Arrow(arrow) => arrow.r#async,
                },
                Value::OneOf(alts) => !alts.is_empty() && alts.iter().all(is_async_value),
                _ => false,
            }
        }
        self.pure += 1;
        let callee = self.eval(&call.callee);
        self.pure -= 1;
        is_async_value(&callee)
    }

    /// The summary of the method a `void` call starts, when it can stand for
    /// the call: a class method, unbound, on an injected instance, called
    /// with data only, that may reach the database.
    pub(crate) fn detached_summary(
        &mut self,
        func: &Rc<Func<'a>>,
        args: &[Value<'a>],
        spread_tail: Option<&Value<'a>>,
        span: Span,
    ) -> Option<Summary> {
        // Inside an outer summary that already wrote `SummaryArg` into shared
        // state, inline nested `void` calls instead of isolating/caching them
        // with empty `summary_arg_*` sets (#131 R2 #8c).
        if !self.summarizing.is_empty()
            && (!self.summary_arg_globals.is_empty()
                || !self.summary_arg_fields.is_empty()
                || !self.summary_arg_containers.is_empty())
        {
            return None;
        }
        let key = summary_key(func)?;
        if !args.iter().all(|a| self.plain_data(a))
            || !spread_tail.is_none_or(|t| self.plain_data(t))
        {
            return None;
        }
        if !self.func_reaches_db(func) {
            return None;
        }
        Some(self.summary_of(func, key, span))
    }

    fn summary_of(&mut self, func: &Rc<Func<'a>>, key: SummaryKey, span: Span) -> Summary {
        if !self.summary_shared_probe
            && let Some(s) = self.summaries.get(&key)
        {
            return s.clone();
        }
        if let Some(i) = self.summarizing.iter().position(|k| *k == key) {
            self.summary_read = self.summary_read.min(i);
            return Summary::new();
        }
        let depth = self.summarizing.len();
        self.summarizing.push(key);
        let outer_read = std::mem::replace(&mut self.summary_read, usize::MAX);
        let outer_lost = std::mem::take(&mut self.summary_lost);
        let ops = self.run_detached(func, span);
        let mut summary = Summary::new();
        self.summarize_ops(&ops, &mut summary);
        // It called code it lost track of, which an argument may have
        // chosen: anything, as a `void` was before.
        if std::mem::replace(&mut self.summary_lost, outer_lost) {
            for entity in 0..self.ents.len() {
                join(&mut summary, entity, None);
            }
        }
        let lowest = self.summary_read;
        self.summarizing.pop();
        // One that read a method still open further out lacks its writes.
        if lowest >= depth {
            if !self.summary_shared_probe {
                self.summaries.insert(key, summary.clone());
            }
            self.summary_read = outer_read;
        } else {
            self.summary_read = outer_read.min(lowest);
        }
        summary
    }

    /// The method's operations with unknown arguments, as they run detached:
    /// outside every transaction, with no choice of a lookup split made, and
    /// on a stack of its own (a method reads no caller's locals, and a
    /// function the caller is in is no recursion of the method).
    fn run_detached(&mut self, func: &Rc<Func<'a>>, span: Span) -> Vec<IOp> {
        let params = match func.kind {
            FuncKind::Function(f) => f.params.items.len(),
            FuncKind::Arrow(a) => a.params.items.len(),
        };
        let exit = self.fresh_id();
        let frames = std::mem::replace(
            &mut self.frames,
            vec![Frame {
                file: func.file,
                locals: HashMap::new(),
                env: None,
                this: Value::Undefined,
                via: Rc::new(Vec::new()),
                exit,
                returns: Vec::new(),
                func: 0,
                breakables: Vec::new(),
                home: None,
            }],
        );
        let saved_shared_db = (!self.summary_shared_probe).then(|| self.shared_db.clone());
        let saved_summaries = (!self.summary_shared_probe && self.summarizing.len() == 1)
            .then(|| self.summaries.clone());
        let saved = (
            self.ambient.take(),
            self.ambient_ctx.take(),
            self.ambient_store.take(),
            self.ambient_pending.take(),
            self.ambient_body_depth.take(),
            std::mem::take(&mut self.txs),
            std::mem::take(&mut self.choices),
            std::mem::take(&mut self.loops),
            std::mem::take(&mut self.ambient_loops),
            std::mem::replace(&mut self.current_loop, 0),
            std::mem::take(&mut self.tries),
            self.summarize_at.take(),
            std::mem::take(&mut self.process_db),
            std::mem::take(&mut self.summary_arg_containers),
            std::mem::take(&mut self.summary_escaped_mutables),
            std::mem::take(&mut self.summary_arg_globals),
            std::mem::take(&mut self.summary_arg_fields),
            self.pre_eval_args.take(),
            std::mem::replace(&mut self.ran_async, false),
            std::mem::replace(&mut self.after_commit_depth, 0),
            std::mem::take(&mut self.primitive_names),
        );
        let ops = self.capture(|x| {
            x.call_func_with_spread(
                func,
                vec![Value::SummaryArg; params],
                Some((params, Value::SummaryArg)),
                span,
            );
        });
        let (
            ambient,
            ambient_ctx,
            ambient_store,
            ambient_pending,
            ambient_body_depth,
            txs,
            choices,
            loops,
            ambient_loops,
            saved_current_loop,
            tries,
            summarize_at,
            saved_process_db,
            saved_summary_arg_containers,
            saved_summary_escaped_mutables,
            saved_summary_arg_globals,
            saved_summary_arg_fields,
            saved_pre_eval_args,
            saved_ran_async,
            saved_after_commit_depth,
            saved_primitive_names,
        ) = saved;
        self.primitive_names = saved_primitive_names;
        self.after_commit_depth = saved_after_commit_depth;
        self.ambient = ambient;
        self.ambient_ctx = ambient_ctx;
        self.ambient_store = ambient_store;
        self.ambient_pending = ambient_pending;
        self.ambient_body_depth = ambient_body_depth;
        self.txs = txs;
        self.choices = choices;
        self.loops = loops;
        self.ambient_loops = ambient_loops;
        self.current_loop = saved_current_loop;
        self.tries = tries;
        self.summarize_at = summarize_at;
        self.summary_arg_containers = saved_summary_arg_containers;
        self.summary_escaped_mutables = saved_summary_escaped_mutables;
        self.summary_arg_globals = saved_summary_arg_globals;
        self.summary_arg_fields = saved_summary_arg_fields;
        self.pre_eval_args = saved_pre_eval_args;
        self.ran_async = saved_ran_async;
        let detached_db = std::mem::replace(&mut self.process_db, saved_process_db);
        self.frames = frames;
        if let Some(saved_shared) = saved_shared_db {
            let shared_changed = self.shared_db != saved_shared;
            let detached_wrote = detached_db.written_any_prop
                || !detached_db.written_props.is_empty()
                || !detached_db.containers.is_empty();
            if detached_wrote || shared_changed {
                self.summary_lost = true;
            }
            if self.summarizing.len() == 1 {
                self.shared_db = saved_shared;
                if detached_wrote || shared_changed {
                    // Pass 1 ran under temporary detached `process_db` and/or
                    // class-tainted `shared_db` mutations; discard taint,
                    // module-value, and nested-summary caches populated under
                    // that state before running Pass 2 or returning to other
                    // entry points (#205).
                    if let Some(prev_summaries) = saved_summaries {
                        self.summaries = prev_summaries;
                    }
                    self.fn_taint.clear();
                    self.class_taint.clear();
                    self.class_taint_with_classes.clear();
                    self.class_static_taint.clear();
                    self.summary_module_values.clear();
                }
                if shared_changed {
                    // Only genuine (non-class) DB writes to shared state or
                    // caller-argument properties propagate into global
                    // `shared_db`; class-only and process-local mutable writes
                    // stay confined to this summary's havoc (#205).
                    self.probe_detached_real_shared(func, span);
                }
            }
        }
        ops
    }

    /// Re-runs `func` detached without class-constructor taint so only genuine
    /// DB writes to shared state or caller-argument properties promote into
    /// global `self.shared_db` (#205).
    fn probe_detached_real_shared(&mut self, func: &Rc<Func<'a>>, span: Span) {
        let saved_ents = self.ents.clone();
        let saved_uncovered = self.uncovered.clone();
        let saved_visited = self.visited.clone();
        let saved_callees = self.callees.clone();
        let saved_marked = self.marked.clone();
        let saved_dirty = self.dirty.clone();
        let saved_wanted = self.wanted.clone();
        let saved_untracked_len = self.untracked_writes.len();
        let saved_binds_len = self.binds.len();
        let saved_lost_queues = self.lost_queues.clone();
        let saved_moved_keys = self.moved_keys.clone();
        let saved_parent_locks = self.parent_locks.clone();
        let saved_summary_lost = self.summary_lost;
        let saved_summary_read = self.summary_read;
        let saved_clock = self.clock;
        let saved_after_commit = std::mem::take(&mut self.after_commit);

        self.summary_shared_probe = true;
        let _ = self.run_detached(func, span);
        self.summary_shared_probe = false;
        self.fn_taint.clear();
        self.class_taint.clear();
        self.class_taint_with_classes.clear();
        self.class_static_taint.clear();

        self.ents = saved_ents;
        self.uncovered = saved_uncovered;
        self.visited = saved_visited;
        self.callees = saved_callees;
        self.marked = saved_marked;
        self.dirty = saved_dirty;
        self.wanted = saved_wanted;
        self.untracked_writes.truncate(saved_untracked_len);
        self.binds.truncate(saved_binds_len);
        self.lost_queues = saved_lost_queues;
        self.moved_keys = saved_moved_keys;
        self.parent_locks = saved_parent_locks;
        self.summary_lost = saved_summary_lost;
        self.summary_read = saved_summary_read;
        self.clock = saved_clock;
        self.after_commit = saved_after_commit;
    }

    /// Whether `v` is or contains a [`Value::SummaryArg`] or a mutable
    /// container tainted with one in the current detached summary run (#131).
    pub(crate) fn has_summary_arg(&self, v: &Value<'_>) -> bool {
        if self.summarizing.is_empty() {
            return false;
        }
        fn walk_cond(
            c: &CondObj<'_>,
            arg_containers: &HashSet<u32>,
            seen: &mut HashSet<(u8, usize)>,
        ) -> bool {
            if !seen.insert((5, std::ptr::from_ref(c) as usize)) {
                return false;
            }
            match c {
                CondObj::Leaf(CondLeaf::Obj(o)) => walk_obj(o, arg_containers, seen),
                CondObj::Leaf(_) => false,
                CondObj::Branch {
                    then, otherwise, ..
                } => {
                    walk_cond(then, arg_containers, seen)
                        || walk_cond(otherwise, arg_containers, seen)
                }
            }
        }
        fn walk_obj(
            o: &Rc<Obj<'_>>,
            arg_containers: &HashSet<u32>,
            seen: &mut HashSet<(u8, usize)>,
        ) -> bool {
            if !seen.insert((1, Rc::as_ptr(o) as usize)) {
                return false;
            }
            o.props.iter().any(|(_, pv)| walk(pv, arg_containers, seen))
        }
        fn walk(
            v: &Value<'_>,
            arg_containers: &HashSet<u32>,
            seen: &mut HashSet<(u8, usize)>,
        ) -> bool {
            match v {
                Value::SummaryArg => true,
                Value::Mutable(id) => arg_containers.contains(id),
                Value::Template(parts) => {
                    if !seen.insert((0, Rc::as_ptr(parts) as usize)) {
                        return false;
                    }
                    parts.iter().any(|p| match p {
                        TPart::Text(_) => false,
                        TPart::Value(inner) => walk(inner, arg_containers, seen),
                    })
                }
                Value::Object(o) => walk_obj(o, arg_containers, seen),
                Value::CondObj(c) => walk_cond(c, arg_containers, seen),
                Value::Array(items) => {
                    if !seen.insert((2, Rc::as_ptr(items) as usize)) {
                        return false;
                    }
                    items.iter().any(|item| walk(item, arg_containers, seen))
                }
                Value::Guarded {
                    value, fallback, ..
                } => walk(value, arg_containers, seen) || walk(fallback, arg_containers, seen),
                Value::OneOf(alts) => {
                    if !seen.insert((3, Rc::as_ptr(alts) as usize)) {
                        return false;
                    }
                    alts.iter().any(|alt| walk(alt, arg_containers, seen))
                }
                Value::Reaching(alts) => {
                    if !seen.insert((4, Rc::as_ptr(alts) as usize)) {
                        return false;
                    }
                    alts.iter().any(|alt| walk(alt, arg_containers, seen))
                }
                Value::Decimal(inner) => {
                    if !seen.insert((6, Rc::as_ptr(inner) as usize)) {
                        return false;
                    }
                    walk(inner, arg_containers, seen)
                }
                Value::Instance(inst) => {
                    if !seen.insert((7, Rc::as_ptr(inst) as usize)) {
                        return false;
                    }
                    inst.fields.as_ref().is_some_and(|fields| {
                        fields.values().any(|fv| walk(fv, arg_containers, seen))
                    })
                }
                Value::Func(f) => {
                    if !seen.insert((8, Rc::as_ptr(f) as usize)) {
                        return false;
                    }
                    walk(&f.this, arg_containers, seen)
                        || f.bound.iter().any(|b| walk(b, arg_containers, seen))
                        || f.env.as_ref().is_some_and(|env| {
                            env.values().any(|ev| walk(ev, arg_containers, seen))
                        })
                }
                _ => false,
            }
        }
        walk(v, &self.summary_arg_containers, &mut HashSet::new())
    }

    /// While a summary is computed: checks whether an unfollowed call's callee
    /// or receiver was chosen by an argument (or uses dynamic invocation like
    /// `eval` / `Function` / `Reflect.{apply,construct}`). External library
    /// calls (`fetch`, `res.json()`, `response.text()`, injected library
    /// loggers) whose callee is neither argument-chosen nor DB-reaching keep a
    /// field-level summary (#131).
    ///
    /// Returns `true` when the call is a pure built-in data method on an
    /// argument-derived receiver (e.g. `action.trim()`), so the caller keeps
    /// propagating `Value::SummaryArg` to its return value.
    pub(crate) fn note_lost_call(
        &mut self,
        call: &'a CallExpression<'a>,
        member: Option<(&'a Expression<'a>, &str)>,
        callee_or_recv: Option<&Value<'a>>,
        args: &[Value<'a>],
    ) -> bool {
        // The ambient wrapper's own body, whose shape the extractor checked:
        // its `work()` and the hooks of its queue are followed elsewhere.
        if self.summarizing.is_empty() || self.ambient_body_depth == Some(self.frames.len()) {
            return false;
        }
        if self.is_global(&call.callee, "eval") || self.is_global(&call.callee, "Function") {
            self.summary_lost = true;
            return false;
        }
        if self.callee_has_db_module_init(&call.callee) {
            self.summary_lost = true;
            return false;
        }
        if args.iter().any(|a| self.value_has_risky_func(a))
            || callee_or_recv.is_some_and(|c| self.value_has_risky_func(c))
        {
            self.summary_lost = true;
            return false;
        }
        if let Some((obj_expr, prop)) = member {
            if matches!(prop, "apply" | "construct") && self.is_global(obj_expr, "Reflect") {
                self.summary_lost = true;
                return false;
            }
            if prop == "constructor" && matches!(callee_or_recv, Some(Value::Func(_))) {
                self.summary_lost = true;
                return false;
            }
            if matches!(prop, "call" | "apply" | "bind")
                && args.first().is_some_and(|a| self.has_summary_arg(a))
            {
                self.summary_lost = true;
                return false;
            }
            if CALLBACK_BUILTINS.contains(&prop) && args.iter().any(|a| self.has_summary_arg(a)) {
                self.summary_lost = true;
                return false;
            }
            let Some(recv) = callee_or_recv else {
                self.summary_lost = true;
                return false;
            };
            if self.has_summary_arg(recv) {
                if PURE_DATA_METHODS.contains(&prop)
                    && !self.writes.writes(prop)
                    && !self.writes.accessor(prop)
                    && !self.writes.defines_method(prop)
                    && !self.prop_db_written(prop)
                    && args.iter().all(|a| self.plain_data(a))
                {
                    return true;
                }
                self.summary_lost = true;
            }
            return false;
        }
        if CALLBACK_BUILTINS
            .iter()
            .any(|g| self.is_global(&call.callee, g))
            && args.iter().any(|a| self.has_summary_arg(a))
        {
            self.summary_lost = true;
            return false;
        }
        if callee_or_recv.is_none_or(|c| self.has_summary_arg(c)) {
            self.summary_lost = true;
        }
        false
    }

    /// While a summary is computed: an unfollowed `new` whose constructor is
    /// `Function`, derived from an argument, or passes a risky closure or
    /// `SummaryArg` callback to `Promise` makes the summary anything (#131).
    pub(crate) fn note_lost_new(
        &mut self,
        n: &'a NewExpression<'a>,
        callee: &Value<'a>,
        args: &[Value<'a>],
    ) {
        if self.summarizing.is_empty()
            || self.summary_lost
            || self.ambient_body_depth == Some(self.frames.len())
        {
            return;
        }
        if self.is_global(&n.callee, "Function")
            || self.has_summary_arg(callee)
            || self.callee_has_db_module_init(&n.callee)
            || args.iter().any(|a| self.value_has_risky_func(a))
            || (self.is_global(&n.callee, "Promise")
                && args.iter().any(|a| self.has_summary_arg(a)))
        {
            self.summary_lost = true;
        }
    }

    /// Whether `callee` references a module-level `const` initialized by a
    /// call expression that reaches the database (e.g. `const reg = makeRegistry()`
    /// where `eval_pure` could not execute the call).
    fn callee_has_db_module_init(&mut self, callee: &Expression<'a>) -> bool {
        let mut cur = super::interp::strip_parens(callee);
        loop {
            match cur {
                Expression::StaticMemberExpression(m) => {
                    cur = super::interp::strip_parens(&m.object)
                }
                Expression::ComputedMemberExpression(m) => {
                    cur = super::interp::strip_parens(&m.object)
                }
                Expression::CallExpression(c) => cur = super::interp::strip_parens(&c.callee),
                Expression::AwaitExpression(a) => cur = super::interp::strip_parens(&a.argument),
                Expression::ChainExpression(c) => match &c.expression {
                    oxc_ast::ast::ChainElement::CallExpression(c) => {
                        cur = super::interp::strip_parens(&c.callee)
                    }
                    oxc_ast::ast::ChainElement::TSNonNullExpression(t) => {
                        cur = super::interp::strip_parens(&t.expression)
                    }
                    other => match other.as_member_expression() {
                        Some(m) => cur = super::interp::strip_parens(m.object()),
                        None => return false,
                    },
                },
                Expression::Identifier(id) => {
                    let Some((df, ds)) = self.declaration_through_barrels(self.file(), id) else {
                        return false;
                    };
                    let scoping = self.p.files[df].semantic.scoping();
                    if scoping.symbol_scope_id(ds) != scoping.root_scope_id() {
                        return false;
                    }
                    let oxc_ast::AstKind::VariableDeclarator(d) =
                        self.p.files[df].semantic.symbol_declaration(ds).kind()
                    else {
                        return false;
                    };
                    let Some(init) = &d.init else {
                        return false;
                    };
                    let prev_file = self.file();
                    if df != prev_file {
                        self.frames.push(Frame {
                            file: df,
                            locals: HashMap::new(),
                            env: None,
                            this: Value::Unknown,
                            via: Rc::new(Vec::new()),
                            exit: 0,
                            returns: Vec::new(),
                            func: 0,
                            breakables: Vec::new(),
                            home: None,
                        });
                    }
                    let reaches = self.expr_reaches_db_in_ctx(init, false);
                    if df != prev_file {
                        self.frames.pop();
                    }
                    return reaches;
                }
                _ => return false,
            }
        }
    }

    /// Marks `id` and every linked mutable container alias as tainted by a
    /// `Value::SummaryArg` inside the current detached summary run (#131).
    pub(crate) fn taint_summary_arg_mutable(&mut self, id: u32) {
        if self.summarizing.is_empty() {
            return;
        }
        let mut stack = vec![id];
        while let Some(cur) = stack.pop() {
            if !self.summary_arg_containers.insert(cur) {
                continue;
            }
            if let Some(peers) = self.process_db.container_links.get(&cur) {
                stack.extend(peers.iter().copied());
            }
        }
    }

    /// Marks `id` and every linked mutable container alias as escaped via an
    /// external call or constructor inside the current detached summary run so
    /// later genuine DB writes promote into `shared_db` (#205).
    pub(crate) fn taint_summary_escaped_mutable(&mut self, id: u32) {
        if self.summarizing.is_empty() {
            return;
        }
        let mut stack = vec![id];
        while let Some(cur) = stack.pop() {
            if !self.summary_escaped_mutables.insert(cur) {
                continue;
            }
            if let Some(peers) = self.process_db.container_links.get(&cur) {
                stack.extend(peers.iter().copied());
            }
        }
    }

    /// While a summary is computed: an unfollowed tagged template whose tag is
    /// a project function, derived from an argument, or reaches the database,
    /// or whose interpolated expressions reach the database, makes the summary
    /// anything (#131).
    pub(crate) fn note_lost_tagged(&mut self, tag: &Value<'a>, params: &[Value<'a>]) {
        if self.summarizing.is_empty()
            || self.summary_lost
            || self.ambient_body_depth == Some(self.frames.len())
        {
            return;
        }
        if matches!(tag, Value::Func(_))
            || self.has_summary_arg(tag)
            || self.value_reaches_db_in_ctx(tag)
            || self.value_has_risky_func(tag)
            || params
                .iter()
                .any(|p| self.value_reaches_db_in_ctx(p) || self.value_has_risky_func(p))
        {
            self.summary_lost = true;
        }
    }

    /// Whether `v` holds a `Value::Func` whose unfollowed body performs dynamic
    /// code execution (`import()`, `eval`, `Function`, `Reflect.{apply,construct}`,
    /// DB module init) or invokes something referencing a `Value::SummaryArg`
    /// (#131 R2 #4).
    pub(crate) fn value_has_risky_func(&mut self, v: &Value<'a>) -> bool {
        if self.summarizing.is_empty() {
            return false;
        }
        let mut seen = HashSet::new();
        self.value_has_risky_func_inner(v, &mut seen, 0)
    }

    fn value_has_risky_func_inner(
        &mut self,
        v: &Value<'a>,
        seen: &mut HashSet<(u8, usize)>,
        depth: u32,
    ) -> bool {
        if depth > 16 {
            return false;
        }
        match v {
            Value::Func(f) => {
                let ptr = Rc::as_ptr(f) as usize;
                if !seen.insert((0, ptr)) {
                    return false;
                }
                let f = f.clone();
                if f.bound
                    .iter()
                    .any(|b| self.value_has_risky_func_inner(b, seen, depth + 1))
                {
                    return true;
                }
                self.func_body_summary_risk(&f)
            }
            Value::Array(items) => {
                if !seen.insert((1, Rc::as_ptr(items) as usize)) {
                    return false;
                }
                let items = items.clone();
                items
                    .iter()
                    .any(|i| self.value_has_risky_func_inner(i, seen, depth + 1))
            }
            Value::Guarded {
                value, fallback, ..
            } => {
                let value = value.clone();
                let fallback = fallback.clone();
                self.value_has_risky_func_inner(&value, seen, depth + 1)
                    || self.value_has_risky_func_inner(&fallback, seen, depth + 1)
            }
            Value::Object(o) => {
                if !seen.insert((2, Rc::as_ptr(o) as usize)) {
                    return false;
                }
                let o = o.clone();
                o.props
                    .iter()
                    .any(|(_, pv)| self.value_has_risky_func_inner(pv, seen, depth + 1))
            }
            Value::OneOf(alts) => {
                if !seen.insert((3, Rc::as_ptr(alts) as usize)) {
                    return false;
                }
                let alts = alts.clone();
                alts.iter()
                    .any(|a| self.value_has_risky_func_inner(a, seen, depth + 1))
            }
            Value::Instance(inst) => {
                if !seen.insert((4, Rc::as_ptr(inst) as usize)) {
                    return false;
                }
                let inst = inst.clone();
                inst.fields.as_ref().is_some_and(|fields| {
                    fields
                        .values()
                        .any(|fv| self.value_has_risky_func_inner(fv, seen, depth + 1))
                })
            }
            Value::Reaching(alts) => {
                if !seen.insert((5, Rc::as_ptr(alts) as usize)) {
                    return false;
                }
                let alts = alts.clone();
                alts.iter()
                    .any(|a| self.value_has_risky_func_inner(a, seen, depth + 1))
            }
            _ => false,
        }
    }

    fn func_body_summary_risk(&mut self, f: &Rc<Func<'a>>) -> bool {
        self.frames.push(Frame {
            file: f.file,
            locals: HashMap::new(),
            env: f.env.clone(),
            this: f.this.clone(),
            via: Rc::new(Vec::new()),
            exit: 0,
            returns: Vec::new(),
            func: f.key(),
            breakables: Vec::new(),
            home: f.home,
        });
        let mut scan = SummaryRiskScan {
            ex: self,
            dynamic: false,
            refs_arg: false,
            invokes: false,
        };
        match f.kind {
            FuncKind::Function(func) => {
                if let Some(body) = &func.body {
                    scan.visit_function_body(body);
                }
            }
            FuncKind::Arrow(arrow) => match &arrow.body {
                oxc_ast::ast::ArrowFunctionBody::FunctionBody(body) => {
                    scan.visit_function_body(body);
                }
                other => {
                    if let Some(e) = other.as_expression() {
                        scan.visit_expression(e);
                    }
                }
            },
        }
        let lost = scan.dynamic || (scan.refs_arg && scan.invokes);
        self.frames.pop();
        lost
    }

    /// Scans an unmodeled statement (`for`, `for..in`, `while`, `do..while`,
    /// fallback `try`) during summary computation for dynamic code execution
    /// (`import()`, `eval`, `Function`, `Reflect.{apply,construct}`, DB module
    /// initializers) or invocations referencing a `Value::SummaryArg` (#131).
    /// Returns `(lost, refs_summary_arg)`.
    pub(crate) fn stmt_summary_risk(&mut self, stmt: &'a Statement<'a>) -> (bool, bool) {
        let mut scan = SummaryRiskScan {
            ex: self,
            dynamic: false,
            refs_arg: false,
            invokes: false,
        };
        scan.visit_statement(stmt);
        (
            scan.dynamic || (scan.refs_arg && scan.invokes),
            scan.refs_arg,
        )
    }

    /// Propagates `Value::SummaryArg` to a non-`Mutable` receiver/target
    /// expression (module binding, local binding, or `this.<field>`, #131 R2 #9b).
    pub(crate) fn taint_summary_arg_expr_target(&mut self, expr: &'a Expression<'a>) {
        if self.summarizing.is_empty() {
            return;
        }
        match super::interp::strip_parens(expr) {
            Expression::Identifier(id) => {
                let file = self.file();
                let Some(sym) = self.symbol_of(file, id) else {
                    return;
                };
                let scoping = self.p.files[file].semantic.scoping();
                if scoping.symbol_scope_id(sym) == scoping.root_scope_id() {
                    self.summary_arg_globals.insert((file, sym));
                    if let Some(d) = self.declaration_through_barrels(file, id) {
                        self.summary_arg_globals.insert(d);
                    }
                } else {
                    for frame in self.frames.iter_mut().rev() {
                        if frame.file == file && frame.locals.contains_key(&sym) {
                            match frame.locals.get(&sym) {
                                Some(Value::Reaching(_)) => {}
                                Some(Value::Mutable(mid)) => {
                                    let mid = *mid;
                                    self.taint_summary_arg_mutable(mid);
                                }
                                _ => {
                                    frame.locals.insert(sym, Value::SummaryArg);
                                }
                            }
                            break;
                        }
                    }
                }
            }
            Expression::StaticMemberExpression(s)
                if matches!(
                    super::interp::strip_parens(&s.object),
                    Expression::ThisExpression(_)
                ) =>
            {
                self.summary_arg_fields
                    .insert(s.property.name.as_str().to_owned());
            }
            Expression::PrivateFieldExpression(p)
                if matches!(
                    super::interp::strip_parens(&p.object),
                    Expression::ThisExpression(_)
                ) =>
            {
                self.summary_arg_fields.insert(format!("#{}", p.field.name));
            }
            _ => {}
        }
    }

    /// Adds to `out` what `ops` may write.
    fn summarize_ops(&self, ops: &[IOp], out: &mut Summary) {
        for op in ops {
            match op {
                IOp::Write {
                    entity,
                    to,
                    set,
                    sets,
                    ..
                } => {
                    let status = to.as_ref().and(self.ents[*entity].status_field.clone());
                    let fields = status
                        .into_iter()
                        .chain(set.iter().map(|(f, _)| f.clone()))
                        .chain(sets.iter().cloned())
                        .collect();
                    join(out, *entity, Some(fields));
                }
                IOp::Havoc { entity, fields, .. } => {
                    join(
                        out,
                        *entity,
                        fields.as_ref().map(|f| f.iter().cloned().collect()),
                    );
                }
                // New rows: counts, messages, a row that was absent.
                IOp::Create { entity, .. } => join(out, *entity, None),
                // An insert of a model the IR may not hold, a call a promise
                // counts: what a havoc of every entity stood for before.
                IOp::Claim { .. } | IOp::Call { .. } => {
                    for entity in 0..self.ents.len() {
                        join(out, entity, None);
                    }
                }
                IOp::If {
                    then, otherwise, ..
                } => {
                    self.summarize_ops(then, out);
                    self.summarize_ops(otherwise, out);
                }
                IOp::Tx { body, .. } | IOp::ForEach { body, .. } | IOp::Block { body, .. } => {
                    self.summarize_ops(body, out)
                }
                // Reads and asks change nothing; a lock left out only adds
                // interleavings.
                IOp::Read { .. }
                | IOp::ReadMany { .. }
                | IOp::Aggregate { .. }
                | IOp::LockRow { .. }
                | IOp::LockKey { .. }
                | IOp::Ask { .. }
                | IOp::Throw { .. }
                | IOp::Exit(_) => {}
            }
        }
    }

    /// The havocs a summary stands for, at the `void` call. An entity it
    /// may do anything to is a havoc as before; one it only sets fields of
    /// is a havoc of those fields. Only the fields the IR tracks are
    /// named, so the timing the model does not follow is noted only when
    /// one is.
    fn emit_summary(&mut self, summary: &Summary, span: Span) {
        let mut touched = Vec::new();
        for (entity, fields) in summary {
            let name = self.ents[*entity].name.clone();
            match fields {
                None => {
                    self.ents[*entity].generated.clear();
                    self.ents[*entity].set_later.clear();
                    self.moved_keys.insert((*entity, None));
                    touched.push(format!("anything on {name} rows"));
                    let site = self.site(span);
                    self.emit(IOp::Havoc {
                        entity: *entity,
                        fields: None,
                        site,
                    });
                }
                Some(fields) => {
                    touched.extend(fields.iter().map(|f| format!("{name}.{f}")));
                    let site = self.site(span);
                    self.emit(IOp::Havoc {
                        entity: *entity,
                        fields: Some(fields.iter().cloned().collect()),
                        site,
                    });
                }
            }
        }
        if !touched.is_empty() {
            self.uncover(
                span,
                format!(
                    "database work started with `void`, whose promise nobody awaits: when it runs is not modeled, so it may write {} at any moment",
                    touched.join(", ")
                ),
            );
        }
    }
}

impl<'p, 'a> Extractor<'p, 'a> {
    /// A value no database work can be reached through: what an argument must
    /// be for a summary computed with unknown arguments to stand for the call.
    pub(crate) fn plain_data(&self, v: &Value<'_>) -> bool {
        fn walk_cond(
            c: &super::value::CondObj<'_>,
            seen: &mut std::collections::HashSet<(u8, usize)>,
        ) -> bool {
            let ptr = std::ptr::from_ref(c) as usize;
            if !seen.insert((2, ptr)) {
                return true;
            }
            match c {
                super::value::CondObj::Leaf(super::value::CondLeaf::Obj(o)) => {
                    let optr = Rc::as_ptr(o) as usize;
                    if !seen.insert((1, optr)) {
                        return true;
                    }
                    !o.opaque && o.props.iter().all(|(_, v)| walk(v, seen))
                }
                super::value::CondObj::Leaf(_) => true,
                super::value::CondObj::Branch {
                    then, otherwise, ..
                } => walk_cond(then, seen) && walk_cond(otherwise, seen),
            }
        }
        fn walk(v: &Value<'_>, seen: &mut std::collections::HashSet<(u8, usize)>) -> bool {
            match v {
                Value::Unknown
                | Value::SummaryArg
                | Value::Missing
                | Value::Undefined
                | Value::Null
                | Value::Bool(_)
                | Value::Num(_)
                | Value::Number(_)
                | Value::Decimal(_)
                | Value::Time(_)
                | Value::DefinedScalar
                | Value::RandomId
                | Value::Str(_)
                | Value::Template(_)
                | Value::Name(_)
                | Value::Status(_)
                | Value::Row(_)
                | Value::Count(_)
                | Value::Cond(_)
                | Value::Enum(_) => true,
                Value::Array(items) => {
                    if !seen.insert((0, Rc::as_ptr(items) as usize)) {
                        return true;
                    }
                    items.iter().all(|item| walk(item, seen))
                }
                Value::OneOf(alts) => {
                    if !seen.insert((3, Rc::as_ptr(alts) as usize)) {
                        return true;
                    }
                    alts.iter().all(|alt| walk(alt, seen))
                }
                Value::Object(o) => {
                    if !seen.insert((1, Rc::as_ptr(o) as usize)) {
                        return true;
                    }
                    !o.opaque && o.props.iter().all(|(_, v)| walk(v, seen))
                }
                Value::CondObj(c) => walk_cond(c, seen),
                Value::Guarded {
                    value, fallback, ..
                } => walk(value, seen) && walk(fallback, seen),
                _ => false,
            }
        }
        walk(v, &mut std::collections::HashSet::new())
    }
}

struct SummaryRiskScan<'e, 'p, 'a> {
    ex: &'e mut Extractor<'p, 'a>,
    dynamic: bool,
    refs_arg: bool,
    invokes: bool,
}

impl<'a> Visit<'a> for SummaryRiskScan<'_, '_, 'a> {
    fn visit_import_expression(&mut self, it: &oxc_ast::ast::ImportExpression<'a>) {
        self.dynamic = true;
        walk::walk_import_expression(self, it);
    }
    fn visit_call_expression(&mut self, it: &CallExpression<'a>) {
        self.invokes = true;
        if self.ex.is_global(&it.callee, "eval")
            || self.ex.is_global(&it.callee, "Function")
            || self.ex.callee_has_db_module_init(&it.callee)
        {
            self.dynamic = true;
        }
        if let Some(m) = super::interp::strip_parens(&it.callee).as_member_expression()
            && let Some(prop) = super::interp::prop_name(m)
            && matches!(prop, "apply" | "construct")
            && self.ex.is_global(m.object(), "Reflect")
        {
            self.dynamic = true;
        }
        walk::walk_call_expression(self, it);
    }
    fn visit_new_expression(&mut self, it: &NewExpression<'a>) {
        self.invokes = true;
        if self.ex.is_global(&it.callee, "Function")
            || self.ex.callee_has_db_module_init(&it.callee)
        {
            self.dynamic = true;
        }
        walk::walk_new_expression(self, it);
    }
    fn visit_tagged_template_expression(
        &mut self,
        it: &oxc_ast::ast::TaggedTemplateExpression<'a>,
    ) {
        self.invokes = true;
        walk::walk_tagged_template_expression(self, it);
    }
    fn visit_throw_statement(&mut self, it: &oxc_ast::ast::ThrowStatement<'a>) {
        self.invokes = true;
        walk::walk_throw_statement(self, it);
    }
    fn visit_assignment_expression(&mut self, it: &oxc_ast::ast::AssignmentExpression<'a>) {
        self.invokes = true;
        walk::walk_assignment_expression(self, it);
    }
    fn visit_for_in_statement(&mut self, it: &oxc_ast::ast::ForInStatement<'a>) {
        if !matches!(
            it.left,
            oxc_ast::ast::ForStatementLeft::VariableDeclaration(_)
        ) {
            self.invokes = true;
        }
        walk::walk_for_in_statement(self, it);
    }
    fn visit_for_of_statement(&mut self, it: &oxc_ast::ast::ForOfStatement<'a>) {
        if !matches!(
            it.left,
            oxc_ast::ast::ForStatementLeft::VariableDeclaration(_)
        ) {
            self.invokes = true;
        }
        walk::walk_for_of_statement(self, it);
    }
    fn visit_static_member_expression(&mut self, it: &oxc_ast::ast::StaticMemberExpression<'a>) {
        if matches!(
            super::interp::strip_parens(&it.object),
            Expression::ThisExpression(_)
        ) && self
            .ex
            .summary_arg_fields
            .contains(it.property.name.as_str())
        {
            self.refs_arg = true;
        }
        walk::walk_static_member_expression(self, it);
    }
    fn visit_private_field_expression(&mut self, it: &oxc_ast::ast::PrivateFieldExpression<'a>) {
        if matches!(
            super::interp::strip_parens(&it.object),
            Expression::ThisExpression(_)
        ) && self
            .ex
            .summary_arg_fields
            .contains(&format!("#{}", it.field.name))
        {
            self.refs_arg = true;
        }
        walk::walk_private_field_expression(self, it);
    }
    fn visit_computed_member_expression(
        &mut self,
        it: &oxc_ast::ast::ComputedMemberExpression<'a>,
    ) {
        if matches!(
            super::interp::strip_parens(&it.object),
            Expression::ThisExpression(_)
        ) && !self.ex.summary_arg_fields.is_empty()
        {
            self.refs_arg = true;
        }
        walk::walk_computed_member_expression(self, it);
    }
    fn visit_identifier_reference(&mut self, it: &oxc_ast::ast::IdentifierReference<'a>) {
        let v = self.ex.lookup(it);
        if self.ex.has_summary_arg(&v) {
            self.refs_arg = true;
        }
    }
}

/// `None` absorbs: anything on an entity includes every field of it.
pub(crate) fn join(out: &mut Summary, entity: usize, fields: Option<BTreeSet<String>>) {
    let entry = out.entry(entity).or_insert_with(|| Some(BTreeSet::new()));
    match (entry.as_mut(), fields) {
        (Some(have), Some(more)) => have.extend(more),
        (Some(_), None) => *entry = None,
        (None, _) => {}
    }
}

/// The key of a method a summary may stand for: a method of a class,
/// unbound, on an instance with no field set by `new` (its dependencies
/// come from the constructor's types, the same at every call). A closure
/// or a nested function reads the caller's locals, which a summary of the
/// function alone cannot know.
fn summary_key(func: &Func<'_>) -> Option<SummaryKey> {
    let FuncKind::Function(_) = func.kind else {
        return None;
    };
    func.home?;
    if !func.bound.is_empty() || func.lexical_via.is_some() || func.env.is_some() {
        return None;
    }
    match &func.this {
        Value::Instance(inst) if inst.fields.is_none() => {
            Some((func.key(), inst.class.key(), inst.container))
        }
        _ => None,
    }
}
