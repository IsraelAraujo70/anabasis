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

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::rc::Rc;

use oxc_ast::ast::{CallExpression, Expression};
use oxc_span::Span;

use super::ops::IOp;
use super::value::{Func, FuncKind, Value};
use super::{Extractor, Frame};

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

    /// The summary of the method a `void` call starts, when it can stand for
    /// the call: a class method, unbound, on an injected instance, called
    /// with data only, that may reach the database.
    pub(crate) fn detached_summary(
        &mut self,
        func: &Rc<Func<'a>>,
        args: &[Value<'a>],
        span: Span,
    ) -> Option<Summary> {
        let key = summary_key(func)?;
        if !args.iter().all(|a| self.plain_data(a)) {
            return None;
        }
        if !self.func_reaches_db(func) {
            return None;
        }
        Some(self.summary_of(func, key, span))
    }

    fn summary_of(&mut self, func: &Rc<Func<'a>>, key: SummaryKey, span: Span) -> Summary {
        if let Some(s) = self.summaries.get(&key) {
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
            self.summaries.insert(key, summary.clone());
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
            std::mem::take(&mut self.tries),
            self.summarize_at.take(),
            std::mem::take(&mut self.process_db),
            self.pre_eval_args.take(),
            std::mem::replace(&mut self.ran_async, false),
        );
        let ops = self.capture(|x| {
            x.call_func(func, vec![Value::Unknown; params], span);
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
            tries,
            summarize_at,
            saved_process_db,
            saved_pre_eval_args,
            saved_ran_async,
        ) = saved;
        self.ambient = ambient;
        self.ambient_ctx = ambient_ctx;
        self.ambient_store = ambient_store;
        self.ambient_pending = ambient_pending;
        self.ambient_body_depth = ambient_body_depth;
        self.txs = txs;
        self.choices = choices;
        self.loops = loops;
        self.ambient_loops = ambient_loops;
        self.tries = tries;
        self.summarize_at = summarize_at;
        self.pre_eval_args = saved_pre_eval_args;
        self.ran_async = saved_ran_async;
        let detached_db = std::mem::replace(&mut self.process_db, saved_process_db);
        if detached_db.written_any_prop
            || !detached_db.written_props.is_empty()
            || !detached_db.containers.is_empty()
        {
            self.summary_lost = true;
            if detached_db.written_any_prop {
                self.shared_db.any_prop = true;
            }
            self.shared_db.props.extend(detached_db.written_props);
        }
        self.frames = frames;
        ops
    }

    /// While a summary is computed: a call or `new` the extractor does not
    /// follow, whose callee comes from the method's own values (a parameter,
    /// a local, `this`, a computed key, the result of a call) rather than a
    /// global or a module's binding, may be anything an argument chose (a
    /// handler picked from a table, a class or callback handed in): the
    /// summary is then anything.
    pub(crate) fn note_lost_callee(&mut self, callee: &'a Expression<'a>) {
        // The ambient wrapper's own body, whose shape the extractor checked:
        // its `work()` and the hooks of its queue are followed elsewhere.
        if self.summarizing.is_empty()
            || self.summary_lost
            || self.ambient_body_depth == Some(self.frames.len())
        {
            return;
        }
        let mut e = super::interp::strip_parens(callee);
        let lost = loop {
            match e {
                Expression::StaticMemberExpression(m) => e = super::interp::strip_parens(&m.object),
                Expression::ComputedMemberExpression(m) => {
                    if !matches!(
                        m.expression,
                        Expression::StringLiteral(_) | Expression::NumericLiteral(_)
                    ) {
                        break true;
                    }
                    e = super::interp::strip_parens(&m.object);
                }
                Expression::Identifier(id) => {
                    let file = self.file();
                    break self.symbol_of(file, id).is_some_and(|s| {
                        let scoping = self.p.files[file].semantic.scoping();
                        scoping.symbol_scope_id(s) != scoping.root_scope_id()
                    });
                }
                _ => break true,
            }
        };
        self.summary_lost |= lost;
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
    fn plain_data(&self, v: &Value<'_>) -> bool {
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
                | Value::Missing
                | Value::Undefined
                | Value::Null
                | Value::Bool(_)
                | Value::Num(_)
                | Value::Str(_)
                | Value::Template(_)
                | Value::Name(_)
                | Value::Status(_)
                | Value::Row(_)
                | Value::Count(_)
                | Value::Enum(_) => true,
                Value::Array(items) => {
                    if !seen.insert((0, Rc::as_ptr(items) as usize)) {
                        return true;
                    }
                    items.iter().all(|item| walk(item, seen))
                }
                Value::Object(o) => {
                    if !seen.insert((1, Rc::as_ptr(o) as usize)) {
                        return true;
                    }
                    !o.opaque && o.props.iter().all(|(_, v)| walk(v, seen))
                }
                Value::CondObj(c) => walk_cond(c, seen),
                _ => false,
            }
        }
        walk(v, &mut std::collections::HashSet::new())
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
