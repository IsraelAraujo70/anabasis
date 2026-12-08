//! The call layer of the table-driven data-access layer: model calls
//! (`client.order.update(...)`) and the client's own methods (transactions,
//! raw SQL), read through the [`Table`]. It walks the interpreter's values
//! and emits the generic operations through it. Only [`super::TableAccess`]
//! calls it.

use std::collections::BTreeSet;
use std::rc::Rc;

use oxc_ast::ast::{
    Argument, ArrayExpression, ArrayExpressionElement, CallExpression, Expression,
    ObjectPropertyKind,
};
use oxc_span::Span;

use super::dto::{ExprCtx, PayloadKeys};
use super::{ClientEffect, Effect, Table};
use crate::extract::interp::{key_name, lower_first, strip_parens};
use crate::extract::ops::{BindId, Filter, ICond, IOp, IRelated, IRow, IUpdate, IVal, Name};
use crate::extract::value::{Handle, Obj, RowVal, Value, name_of};
use crate::extract::{BindKind, Extractor};
use crate::ir::{CmpOp, CreateStatus, Isolation, OnConflict, OnNoMatch, To, Where};
use crate::project::FileId;

impl<'p, 'a> Extractor<'p, 'a> {
    /// A method of the client itself: a transaction, raw SQL, and the rest.
    pub(super) fn client_call(
        &mut self,
        t: &Table,
        call: &'a CallExpression<'a>,
        h: Handle,
        method: &str,
    ) -> Value<'a> {
        match t.client_effect(method) {
            Some(ClientEffect::Transaction) => self.transaction(t, call, h, method),
            Some(ClientEffect::RawTemplate) => {
                self.visited.insert((self.file(), call.span.start));
                let is_query = method.contains("query") || method.contains("Query");
                let args = self.eval_args(&call.arguments);
                match args.first() {
                    Some(Value::Sql(sql)) if !sql.dynamic => {
                        let sql = sql.clone();
                        self.raw_sql(call.span, h, &sql.text, &sql.params, is_query)
                    }
                    _ => {
                        self.havoc_all(
                            call.span,
                            "raw SQL the extractor cannot read: anything may happen to tracked rows here",
                        );
                        Value::Unknown
                    }
                }
            }
            Some(ClientEffect::RawText) => {
                self.visited.insert((self.file(), call.span.start));
                let is_query = method.contains("query") || method.contains("Query");
                let args = self.eval_args(&call.arguments);
                match args.split_first() {
                    Some((Value::Str(text), params)) => {
                        let text = text.clone();
                        self.raw_sql(call.span, h, &text, params, is_query)
                    }
                    _ => {
                        self.havoc_all(
                            call.span,
                            "raw SQL built at run time: anything may happen to tracked rows here",
                        );
                        Value::Unknown
                    }
                }
            }
            Some(ClientEffect::Extension) => {
                self.eval_args(&call.arguments);
                self.uncover(
                    call.span,
                    format!(
                        "a {} client extension: queries through it are modeled as plain queries, without the extension's hooks",
                        t.name
                    ),
                );
                Value::Db(h)
            }
            Some(ClientEffect::Inert) => Value::Unknown,
            None if t.reserved(method) => {
                self.eval_args(&call.arguments);
                self.havoc_all(
                    call.span,
                    format!(
                        "the {} client method `{method}` is not modeled: anything may happen to tracked rows here",
                        t.name
                    ),
                );
                Value::Unknown
            }
            None => self.unknown_call(call, None),
        }
    }

    /// `method(callback, options?)`, which opens a transaction.
    fn transaction(
        &mut self,
        t: &Table,
        call: &'a CallExpression<'a>,
        h: Handle,
        method: &str,
    ) -> Value<'a> {
        let site = self.site(call.span);
        if let Some(Argument::ArrayExpression(list)) = call.arguments.first() {
            return self.batch_transaction(call, h, method, list);
        }
        let args = self.eval_args(&call.arguments);
        let db = self.p.database;
        let isolation = match args.get(1) {
            None | Some(Value::Undefined) => db.default_isolation(),
            Some(Value::Object(opts)) => match opts.get(&t.transaction.isolation) {
                Value::Undefined => db.default_isolation(),
                Value::Str(level) => db.provided_isolation(t.isolation(&level)),
                _ => Isolation::Unknown,
            },
            Some(_) => Isolation::Unknown,
        };
        if !self.txs.is_empty() {
            for arg in &call.arguments {
                if let Some(e) = arg.as_expression() {
                    self.mark_sites(e);
                }
            }
            self.havoc_all(
                call.span,
                format!(
                    "a `{method}` started inside another transaction runs on its own connection and commits on its own: not modeled, anything may happen to tracked rows here"
                ),
            );
            return Value::Unknown;
        }
        if h != Handle::Client {
            self.havoc_all(
                call.span,
                format!(
                    "`{method}` on a transaction client: anything may happen to tracked rows here"
                ),
            );
            return Value::Unknown;
        }
        if let Some((work, false)) = self.ambient_pending.clone() {
            // The ambient wrapper's transaction: its callback hands the
            // transaction client to async-local storage and runs `work`.
            self.ambient_pending = Some((work.clone(), true));
            return self.ambient_transaction(&work, isolation, site, call.span);
        }
        match args.first() {
            Some(Value::Func(callback)) => {
                let callback = callback.clone();
                self.run_transaction(&callback, isolation, None, site, call.span)
            }
            _ => {
                self.havoc_all(
                    call.span,
                    format!(
                        "a `{method}` callback the extractor cannot follow: anything may happen to tracked rows here"
                    ),
                );
                Value::Unknown
            }
        }
    }

    /// Batch `$transaction([...], options?)`: when called on the plain client
    /// outside any transaction and every element performs only pure reads (no
    /// writes, creates, deletes, locks, claims, nested transactions, havocs,
    /// raw-SQL writes/locks, spreads, elisions, or DB-reaching escapes), emit
    /// the reads in array order and return the result tuple (#60). Otherwise
    /// fail closed with havoc.
    fn batch_transaction(
        &mut self,
        call: &'a CallExpression<'a>,
        h: Handle,
        method: &str,
        list: &'a ArrayExpression<'a>,
    ) -> Value<'a> {
        let can_be_readonly = self.txs.is_empty()
            && h == Handle::Client
            && self.ambient_pending.is_none()
            && call.arguments.len() <= 2
            && !matches!(call.arguments.get(1), Some(Argument::SpreadElement(_)));
        let (
            (has_spread_or_elision, items, extra_vals, opts_has_ops),
            all_ops,
            ops_read_only,
            _,
            _,
        ) = self.with_read_only_check(|x| {
            let mut has_spread_or_elision = false;
            let mut items: Vec<Value<'a>> = Vec::new();
            let mut all_ops: Vec<IOp> = Vec::new();
            let mut extra_vals: Vec<Value<'a>> = Vec::new();
            for element in &list.elements {
                match element {
                    ArrayExpressionElement::SpreadElement(s) => {
                        has_spread_or_elision = true;
                        let mut v = Value::Unknown;
                        let ops = x.capture(|y| v = y.eval(&s.argument));
                        all_ops.extend(ops);
                        extra_vals.push(v);
                    }
                    ArrayExpressionElement::Elision(_) => {
                        has_spread_or_elision = true;
                    }
                    other => match other.as_expression() {
                        Some(e) => {
                            let mut item = Value::Unknown;
                            let ops = x.capture(|y| {
                                y.awaited = true;
                                item = y.eval(e);
                            });
                            all_ops.extend(ops);
                            items.push(item);
                        }
                        None => has_spread_or_elision = true,
                    },
                }
            }
            let mut opts_ops: Vec<IOp> = Vec::new();
            for arg in call.arguments.iter().skip(1) {
                let mut v = Value::Unknown;
                let ops = x.capture(|y| match arg {
                    Argument::SpreadElement(s) => v = y.eval(&s.argument),
                    other => {
                        if let Some(e) = other.as_expression() {
                            v = y.eval(e);
                        }
                    }
                });
                opts_ops.extend(ops);
                extra_vals.push(v);
            }
            let opts_has_ops = !opts_ops.is_empty();
            all_ops.extend(opts_ops);
            (
                (has_spread_or_elision, items, extra_vals, opts_has_ops),
                all_ops,
            )
        });
        let reaches_db = items.iter().any(|v| self.value_reaches_db_in_ctx(v))
            || extra_vals.iter().any(|v| self.value_reaches_db_in_ctx(v));
        if can_be_readonly
            && !has_spread_or_elision
            && !opts_has_ops
            && !reaches_db
            && ops_read_only
        {
            let had_ops = !all_ops.is_empty();
            self.block.extend(all_ops);
            if had_ops {
                self.clock += 1;
            }
            return Value::Array(Rc::new(items));
        }
        self.havoc_all(
            call.span,
            format!(
                "a batch `{method}([...])` is not modeled: anything may happen to tracked rows here"
            ),
        );
        if !self.summarizing.is_empty()
            && (items.iter().any(|v| self.has_summary_arg(v))
                || extra_vals.iter().any(|v| self.has_summary_arg(v)))
        {
            Value::SummaryArg
        } else {
            Value::Unknown
        }
    }

    /// `client.<model>.<method>(args)`.
    pub(super) fn model_call(
        &mut self,
        t: &Table,
        call: &'a CallExpression<'a>,
        h: Handle,
        model: usize,
        method: &str,
    ) -> Value<'a> {
        self.visited.insert((self.file(), call.span.start));
        let args = self.eval_args(&call.arguments);
        let arg = args.first().map_or(Value::Undefined, omit_missing);
        let opts = match &arg {
            Value::Object(o) => Some(o.clone()),
            _ => None,
        };
        let get = |key: &str| opts.as_ref().map_or(Value::Unknown, |o| o.get(key));
        let span = call.span;
        let m = t.model_method(method);
        let keys = &t.args;

        let Some(entity) = self.model_entity[model] else {
            // An untracked model: only writes nested into tracked ones matter,
            // and an insert that skips a duplicate key (an idempotency marker).
            if m.effect == Effect::CreateMany
                && let Some(op) =
                    self.claim(model, &get(&keys.data), &get(&keys.skip_duplicates), span)
            {
                let IOp::Claim { bind, .. } = &op else {
                    unreachable!("claim makes a claim")
                };
                let bind = *bind;
                self.emit(op);
                return Value::WriteResult(bind);
            }
            if !m.effect.reads() {
                let at = self.loc(span);
                let name = self.p.schema.models[model].name.clone();
                self.untracked_writes.push((name, at));
                // `ON UPDATE CASCADE` carries a new value of a referenced
                // column into every child's foreign key.
                let data = match m.effect {
                    Effect::Update => Some(get(&keys.data)),
                    Effect::Upsert => Some(get(&keys.update)),
                    _ => None,
                };
                if let Some(data) = data {
                    self.parent_rekeyed_at(model, Some(&data), Some(span), None);
                }
                if m.effect == Effect::Delete {
                    self.cascade_delete(model, span, None);
                }
            }
            if m.nested_writes && !m.effect.reads() {
                for key in [&keys.data, &keys.create, &keys.update] {
                    let expr = self.call_arg_prop_expr(call, key);
                    self.nested_writes(t, span, model, &get(key), expr);
                }
            }
            return Value::Unknown;
        };
        if !self.handle_ok(h) {
            let name = self.entity_name(entity).to_owned();
            self.havoc(
                entity,
                span,
                format!(
                    "a statement on {name} that runs outside the transaction around it (it uses the client, not the transaction): not modeled, anything may happen to {name} rows here"
                ),
            );
            return Value::Unknown;
        }
        let site = self.site(span);
        let name = self.entity_name(entity).to_owned();
        let w = get(&keys.r#where);
        self.lookups_by_set_later(t, entity, m.unique_where, &w);
        let plain = |arg: &Value<'a>| match arg {
            Value::Object(o) if !o.opaque => o
                .props
                .iter()
                .all(|(k, _)| keys.plain.iter().any(|p| p == k)),
            _ => false,
        };
        match m.effect {
            Effect::Read => {
                let (row, filter) = self.analyze_where(t, entity, &w);
                let mut matches = self.num_filter(t, entity, &w);
                matches.extend(self.rel_filter(t, entity, &w));
                // Only a read of no unique field can find one row among
                // several: then whether it finds one matters.
                // `skip`, `cursor`, `take` and anything unknown may make it
                // return nothing although a row matches.
                let exact = row == IRow::All
                    && plain(&arg)
                    && !self.ents[entity].rels.is_empty()
                    && self.where_exact(t, entity, &w, &matches);
                let (has_status, nums) = self.selected(t, entity, &arg);
                let base = self
                    .pending_name
                    .take()
                    .unwrap_or_else(|| lower_first(&name));
                let bind = self.new_bind(BindKind::Read, Some(entity), Some(base), None);
                self.binds[bind].whole_row = whole_row(t, &arg);
                // Only a read that throws when it finds nothing: a missing
                // row's foreign key is null, and a lock by it locks nothing.
                self.binds[bind].row = m.throws.then(|| row.clone());
                let on_no_match = if m.throws {
                    OnNoMatch::Throw
                } else {
                    OnNoMatch::Noop
                };
                self.emit(IOp::Read {
                    entity,
                    row: row.clone(),
                    filter,
                    matches,
                    exact,
                    bind,
                    on_no_match,
                    site,
                });
                Value::Row(Rc::new(RowVal {
                    bind,
                    entity,
                    row,
                    has_status,
                    nums,
                    written_epoch: self.process_db.written_epoch,
                    created_fields: None,
                }))
            }
            Effect::ReadMany => {
                let (_, filter) = self.analyze_where(t, entity, &w);
                let mut matches = self.num_filter(t, entity, &w);
                matches.extend(self.rel_filter(t, entity, &w));
                // `skip`, `cursor`, `take`, `distinct` and anything unknown
                // may leave out a row that matches.
                let exact = (matches!(arg, Value::Undefined) || plain(&arg))
                    && !self.ents[entity].rels.is_empty()
                    && self.where_exact(t, entity, &w, &matches);
                let (has_status, nums) = self.selected(t, entity, &arg);
                let base = self
                    .pending_name
                    .take()
                    .unwrap_or_else(|| lower_first(&name));
                let bind = self.new_bind(BindKind::ReadMany, Some(entity), Some(base), None);
                self.binds[bind].whole_row = whole_row(t, &arg);
                self.emit(IOp::ReadMany {
                    entity,
                    filter,
                    matches,
                    exact,
                    bind,
                    site,
                });
                Value::Rows {
                    bind,
                    entity,
                    has_status,
                    nums,
                }
            }
            Effect::Count | Effect::Aggregate => {
                self.count_rows(t, entity, method, m.effect, &arg, site)
            }
            Effect::OpaqueRead => Value::Unknown,
            Effect::Create => {
                let data_expr = self.call_arg_prop_expr(call, &keys.data);
                let data_val = get(&keys.data);
                let has_select = !matches!(get(&keys.select), Value::Undefined);
                let base = self
                    .pending_name
                    .take()
                    .unwrap_or_else(|| lower_first(&name));
                let bind = self.new_bind(BindKind::Create, Some(entity), Some(base), None);
                self.create_row(
                    t,
                    entity,
                    model,
                    &data_val,
                    data_expr,
                    OnConflict::Throw,
                    m.nested_writes,
                    Some(bind),
                    span,
                    site,
                );
                if has_select {
                    Value::Unknown
                } else {
                    let created_fields = match self.created_row_value(model, &data_val, false) {
                        Value::Object(o) => Some(o),
                        _ => None,
                    };
                    let (has_status, nums) = self.selected(t, entity, &arg);
                    Value::Row(Rc::new(RowVal {
                        bind,
                        entity,
                        row: IRow::All,
                        has_status,
                        nums,
                        written_epoch: self.process_db.written_epoch,
                        created_fields,
                    }))
                }
            }
            // Rows written out in the call: one create each, in order (the
            // library inserts them in one statement; no other run sees part of it,
            // and a row whose key is taken fails it whole unless skipped).
            Effect::CreateMany => {
                let data_val = get(&keys.data);
                let conflict = on_conflict(&get(&keys.skip_duplicates));
                match (&data_val, conflict) {
                    (_, Some(on_conflict)) if let Some(rows) = literal_rows(&data_val) => {
                        for data in rows {
                            self.create_row(
                                t,
                                entity,
                                model,
                                &data,
                                None,
                                on_conflict,
                                m.nested_writes,
                                None,
                                span,
                                site.clone(),
                            );
                        }
                    }
                    (Value::OneOf(alts), Some(on_conflict))
                        if !alts.is_empty()
                            && alts.len() <= 8
                            && alts.iter().all(|a| literal_rows(a).is_some()) =>
                    {
                        let alts = alts.clone();
                        self.alternatives(span, &alts, |x, alt| {
                            if let Some(rows) = literal_rows(&alt) {
                                for data in rows {
                                    x.create_row(
                                        t,
                                        entity,
                                        model,
                                        &data,
                                        None,
                                        on_conflict,
                                        m.nested_writes,
                                        None,
                                        span,
                                        site.clone(),
                                    );
                                }
                            }
                            Value::Unknown
                        });
                    }
                    (Value::Mutable(id), Some(on_conflict))
                        if let Some(Some(elems)) = self.process_db.pushed_arrays.get(id)
                            && elems.iter().all(|e| matches!(e, Value::Object(_))) =>
                    {
                        let elems = elems.clone();
                        if !elems.is_empty() {
                            let bind = self.new_bind(
                                BindKind::Element,
                                Some(entity),
                                Some("item".to_owned()),
                                None,
                            );
                            let body = self.capture(|x| {
                                x.alternatives(span, &elems, |x, data| {
                                    x.create_row(
                                        t,
                                        entity,
                                        model,
                                        &data,
                                        None,
                                        on_conflict,
                                        m.nested_writes,
                                        None,
                                        span,
                                        site.clone(),
                                    );
                                    Value::Unknown
                                });
                            });
                            self.emit(IOp::ForEach {
                                source: None,
                                bind,
                                site,
                                body,
                            });
                        }
                    }
                    _ => self.havoc(
                        entity,
                        span,
                        format!("`{method}` on {name} is not modeled: anything may happen to {name} rows here"),
                    ),
                }
                Value::Unknown
            }
            Effect::Update => {
                let (row, filter) = self.analyze_where(t, entity, &w);
                let same_as = self.compare_and_set(t, entity, &filter, &w);
                let matches = self.num_filter(t, entity, &w);
                let related = self.related_filters(t, entity, &w);
                let data = get(&keys.data);
                self.parent_rekeyed_at(model, Some(&data), Some(span), None);
                if m.nested_writes {
                    let data_expr = self.call_arg_prop_expr(call, &keys.data);
                    self.nested_writes(t, span, model, &data, data_expr);
                }
                self.note_moved_keys(entity, &data);
                let to = self.data_status(t, entity, &data, span);
                let mut set = self.data_nums(t, entity, &data, span);
                set.extend(self.data_rels(t, entity, &data, span));
                let sets = self.sets_later(entity, &data);
                // A lease asks every write of its row whose run lost it.
                if to.is_none()
                    && set.is_empty()
                    && sets.is_empty()
                    && self.ents[entity].times.is_empty()
                {
                    // It changes nothing tracked, but it locks the row it
                    // names until the transaction ends when nothing in its
                    // `where` can keep it from matching (`queue.update({
                    // where: { id }, data: { lastClaimAt } })`): a lock that
                    // serializes it with the other writers of that row.
                    if matches!(row, IRow::Unique { value: Some(_), .. })
                        && filter == Where::Any
                        && same_as.is_none()
                        && matches.is_empty()
                        && related.is_empty()
                        && self.where_only_names_row(&w)
                        && data_surely_sets(t, call)
                    {
                        self.emit(IOp::LockRow {
                            entity,
                            row,
                            throws: m.throws,
                            site,
                        });
                    }
                    return Value::Unknown;
                }
                if to.is_some() || !set.is_empty() {
                    self.want_filter_fields(t, entity, &w);
                }
                let filter = if same_as.is_some() {
                    Where::Any
                } else {
                    filter
                };
                let base = self.pending_name.take().unwrap_or_else(|| "result".into());
                let bind = self.new_bind(BindKind::Write, Some(entity), Some(base), None);
                let on_no_match = if m.throws {
                    OnNoMatch::Throw
                } else {
                    OnNoMatch::Noop
                };
                self.emit(IOp::Write {
                    entity,
                    row,
                    filter,
                    matches,
                    to,
                    set,
                    sets,
                    same_as,
                    related,
                    on_no_match,
                    bind,
                    site,
                });
                if m.throws {
                    let has_select = !matches!(get(&keys.select), Value::Undefined);
                    let updated = self.updated_row_value(t, model, &w, &data, has_select);
                    if !matches!(updated, Value::Unknown) {
                        return updated;
                    }
                }
                Value::WriteResult(bind)
            }
            Effect::Upsert => {
                let (row, filter) = self.analyze_where(t, entity, &w);
                let matches = self.num_filter(t, entity, &w);
                let create = get(&keys.create);
                let update = get(&keys.update);
                self.created_with(entity, &create);
                self.parent_rekeyed_at(model, Some(&update), Some(span), None);
                if m.nested_writes {
                    let create_expr = self.call_arg_prop_expr(call, &keys.create);
                    let update_expr = self.call_arg_prop_expr(call, &keys.update);
                    self.nested_writes(t, span, model, &create, create_expr);
                    self.nested_writes(t, span, model, &update, update_expr);
                }
                self.note_moved_keys(entity, &update);
                let status = match self.data_status(t, entity, &create, span) {
                    None => CreateStatus::Default,
                    Some(To::State(s)) => CreateStatus::State(s),
                    Some(To::Unknown) => CreateStatus::Unknown,
                };
                let mut set = self.create_nums(t, entity, &create, span);
                set.extend(self.create_rels(t, entity, &create, span));
                let tags = self.create_tags(entity, &create);
                let create_op = IOp::Create {
                    entity,
                    status,
                    set,
                    tags,
                    // A row its `where` finds is updated, not created: on its
                    // own key the create part never fails, it is skipped.
                    on_conflict: OnConflict::Skip,
                    bind: None,
                    site: site.clone(),
                };
                let to = self.data_status(t, entity, &update, span);
                let mut set = self.data_nums(t, entity, &update, span);
                if to.is_some() || !set.is_empty() {
                    self.want_filter_fields(t, entity, &w);
                }
                set.extend(self.data_rels(t, entity, &update, span));
                let sets = self.sets_later(entity, &update);
                let leased = !self.ents[entity].times.is_empty();
                match (to, set) {
                    (None, set) if set.is_empty() && sets.is_empty() && !leased => {
                        self.emit(create_op)
                    }
                    (to, set) => {
                        let bind = self.new_bind(
                            BindKind::Write,
                            Some(entity),
                            Some("result".into()),
                            None,
                        );
                        self.emit(IOp::If {
                            cond: ICond::Opaque,
                            site: site.clone(),
                            then: vec![create_op],
                            otherwise: vec![IOp::Write {
                                entity,
                                row,
                                filter,
                                matches,
                                to,
                                set,
                                sets,
                                same_as: None,
                                related: Vec::new(),
                                on_no_match: OnNoMatch::Noop,
                                bind,
                                site,
                            }],
                        });
                    }
                }
                Value::Unknown
            }
            Effect::Delete => {
                self.havoc(
                    entity,
                    span,
                    format!("deleting {name} rows is not modeled: anything may happen to {name} rows here"),
                );
                self.cascade_delete(model, span, None);
                Value::Unknown
            }
            Effect::Unmodeled => {
                self.havoc(
                    entity,
                    span,
                    format!("`{method}` on {name} is not modeled: anything may happen to {name} rows here"),
                );
                Value::Unknown
            }
        }
    }

    /// `count({ where })` or `aggregate({ where, _sum: { field: true } })`
    /// of the rows of `entity`: a number the IR names when the whole filter
    /// is in it (the status, and tracked fields and relations compared with
    /// values it can name) and the sum is of one tracked integer field.
    /// Anything else is a number nobody knows, which only makes the tests on
    /// it opaque.
    fn count_rows(
        &mut self,
        t: &Table,
        entity: usize,
        method: &str,
        effect: Effect,
        arg: &Value<'a>,
        site: crate::extract::ops::Site,
    ) -> Value<'a> {
        let opts = match arg {
            Value::Object(o) if !o.opaque => o.clone(),
            Value::Undefined => Rc::new(Obj {
                props: Vec::new(),
                opaque: false,
                absent: Vec::new(),
            }),
            _ => return Value::Unknown,
        };
        let mut sum = None;
        for (key, value) in &opts.props {
            match key {
                k if *k == t.args.r#where => {}
                k if effect == Effect::Aggregate && *k == t.args.sum => {
                    let Value::Object(fields) = value else {
                        return Value::Unknown;
                    };
                    match fields.props.as_slice() {
                        [(field, Value::Bool(true))]
                            if !fields.opaque
                                && self.ents[entity].nums.contains(field)
                                && !self.ents[entity].enums.contains_key(field) =>
                        {
                            sum = Some(field.clone());
                        }
                        _ => return Value::Unknown,
                    }
                }
                _ => return Value::Unknown,
            }
        }
        if effect == Effect::Aggregate && sum.is_none() {
            return Value::Unknown;
        }
        let w = opts.get(&t.args.r#where);
        let (_, filter) = self.analyze_where(t, entity, &w);
        let mut matches = self.num_filter(t, entity, &w);
        matches.extend(self.rel_filter(t, entity, &w));
        if !self.where_exact(t, entity, &w, &matches) {
            return Value::Unknown;
        }
        let base = self
            .pending_name
            .take()
            .unwrap_or_else(|| method.to_owned());
        let bind = self.new_bind(BindKind::Aggregate, Some(entity), Some(base), None);
        self.emit(IOp::Aggregate {
            entity,
            filter,
            matches,
            sum: sum.clone(),
            bind,
            site,
        });
        match sum {
            None => Value::Name(Name::bind(bind)),
            // `paid._sum.amount` is null over no rows: the number only once
            // `?? 0` turns that into 0 (`interp`), a value nobody knows before.
            Some(field) => {
                let total = Value::Name(Name::bind(bind).child(&t.args.sum).child(&field));
                Value::Object(Rc::new(Obj {
                    props: vec![(
                        t.args.sum.clone(),
                        Value::Object(Rc::new(Obj {
                            props: vec![(field, total)],
                            opaque: false,
                            absent: Vec::new(),
                        })),
                    )],
                    opaque: false,
                    absent: Vec::new(),
                }))
            }
        }
    }

    /// Converts a `Value::Instance` of a verified plain data class into a
    /// non-opaque `Value::Object` holding its concrete constructor fields.
    fn instance_as_data_value(&mut self, data: &Value<'a>) -> Option<Value<'a>> {
        let Value::Instance(inst) = data else {
            return None;
        };
        let fields = inst.fields.as_ref()?;
        if !self.is_plain_data_class(inst.class) {
            return None;
        }
        let mut props: Vec<(String, Value<'a>)> =
            fields.iter().map(|(k, v)| (k.clone(), v.clone())).collect();
        props.sort_by(|a, b| a.0.cmp(&b.0));
        Some(Value::Object(Rc::new(crate::extract::value::Obj {
            props,
            opaque: false,
            absent: Vec::new(),
        })))
    }

    fn field_from_data(&self, data: &Value<'a>, key: &str) -> Value<'a> {
        match data {
            Value::Object(obj) => obj.get(key),
            Value::CondObj(tree) => {
                use crate::extract::value::{CondLeaf, CondObj};
                fn collect<'a>(tree: &CondObj<'a>, key: &str, out: &mut Vec<Value<'a>>) -> bool {
                    match tree {
                        CondObj::Leaf(CondLeaf::Obj(o)) => {
                            out.push(o.get(key));
                            true
                        }
                        CondObj::Leaf(_) => false,
                        CondObj::Branch {
                            then, otherwise, ..
                        } => collect(then, key, out) && collect(otherwise, key, out),
                    }
                }
                let mut vals = Vec::new();
                if collect(tree, key, &mut vals)
                    && !vals.is_empty()
                    && vals[1..].iter().all(|v| v.same(&vals[0]))
                {
                    vals.swap_remove(0)
                } else {
                    Value::Unknown
                }
            }
            _ => Value::Unknown,
        }
    }

    /// Returns an opaque object carrying the model's written scalar fields
    /// (plus provably defined `@id` and enum `@default` fields) when `create`
    /// has no `select` clause.
    fn created_row_value(&mut self, model: usize, data: &Value<'a>, has_select: bool) -> Value<'a> {
        if has_select {
            return Value::Unknown;
        }
        let inst_obj = self.instance_as_data_value(data);
        let data = inst_obj.as_ref().unwrap_or(data);
        let mut props = Vec::new();
        for f in &self.p.schema.models[model].fields {
            if f.list || f.relation.is_some() {
                continue;
            }
            let raw = self.field_from_data(data, &f.name);
            let val = if let Some(v) = self.scalar_column_value(f, &raw) {
                Some(v)
            } else if matches!(raw, Value::Undefined) || (f.id && !f.optional) {
                if f.id && !f.optional && f.default.is_some() {
                    Some(Value::DefinedScalar)
                } else if matches!(raw, Value::Undefined)
                    && let Some(def) = f.default.as_deref()
                    && let Some(enum_def) = self.p.schema.enum_def(&f.ty)
                    && enum_def.values.iter().any(|(v, _)| v == def.trim())
                {
                    Some(Value::Str(def.trim().to_owned()))
                } else {
                    None
                }
            } else {
                None
            };
            if let Some(v) = val {
                props.push((f.name.clone(), v));
            }
        }
        if props.is_empty() {
            return Value::Unknown;
        }
        Value::Object(Rc::new(crate::extract::value::Obj {
            props,
            opaque: true,
            absent: Vec::new(),
        }))
    }

    /// Returns an opaque object carrying scalar fields explicitly set by a
    /// singular `update` (`m.throws`) when `select` is absent, plus scalar
    /// `@id` from `where` when not overwritten by `data`.
    fn updated_row_value(
        &mut self,
        t: &Table,
        model: usize,
        where_val: &Value<'a>,
        data: &Value<'a>,
        has_select: bool,
    ) -> Value<'a> {
        if has_select {
            return Value::Unknown;
        }
        let inst_obj = self.instance_as_data_value(data);
        let data = inst_obj.as_ref().unwrap_or(data);
        let mut props = Vec::new();
        for f in &self.p.schema.models[model].fields {
            if f.list || f.relation.is_some() {
                continue;
            }
            let raw = match self.field_from_data(data, &f.name) {
                Value::Object(inner)
                    if !inner.opaque
                        && inner.props.len() == 1
                        && inner.props[0].0 == t.write.set =>
                {
                    inner.props[0].1.clone()
                }
                other => other,
            };
            if let Some(v) = self.scalar_column_value(f, &raw) {
                props.push((f.name.clone(), v));
            } else if f.id
                && !f.optional
                && matches!(raw, Value::Undefined)
                && let Value::Object(wo) = where_val
                && let Some(v) = self.scalar_column_value(f, &wo.get(&f.name))
            {
                props.push((f.name.clone(), v));
            }
        }
        if props.is_empty() {
            return Value::Unknown;
        }
        Value::Object(Rc::new(crate::extract::value::Obj {
            props,
            opaque: true,
            absent: Vec::new(),
        }))
    }

    /// Normalizes a written scalar value for a model column, preserving
    /// `DefinedScalar` for `RandomId` and wrapping decimal string/numeric
    /// literals in `Value::Decimal` for `Decimal` columns (matching Prisma's
    /// returned row representation).
    fn scalar_column_value(
        &self,
        f: &crate::adapter::prisma::schema::FieldDef,
        v: &Value<'a>,
    ) -> Option<Value<'a>> {
        let is_decimal = f.ty == "Decimal";
        match v {
            Value::RandomId => Some(Value::DefinedScalar),
            Value::DefinedScalar => Some(Value::DefinedScalar),
            Value::Str(s) => {
                if is_decimal {
                    Some(Value::Decimal(Rc::new(Value::Str(s.clone()))))
                } else {
                    Some(Value::Str(s.clone()))
                }
            }
            Value::Num(n) => {
                if is_decimal {
                    Some(Value::Decimal(Rc::new(Value::Num(*n))))
                } else {
                    Some(Value::Num(*n))
                }
            }
            Value::Bool(b) => Some(Value::Bool(*b)),
            Value::Null if f.optional => Some(Value::Null),
            Value::Decimal(d) => Some(Value::Decimal(d.clone())),
            Value::Number(n) => {
                if is_decimal {
                    Some(Value::Decimal(Rc::new(Value::Number(n.clone()))))
                } else {
                    Some(Value::Number(n.clone()))
                }
            }
            Value::Status(b) => Some(Value::Status(*b)),
            Value::Name(n) if !self.changed(n) => {
                if is_decimal {
                    Some(Value::Decimal(Rc::new(Value::Name(n.clone()))))
                } else {
                    Some(Value::Name(n.clone()))
                }
            }
            _ => None,
        }
    }

    /// Under contract H3 (honest declared TypeScript types), returns `true`
    /// when `expr` is an object literal whose properties and typed spreads
    /// provably omit owning relation `rel_name` while supplying every required
    /// scalar foreign-key field in `fk_fields` (e.g. `{ ...partyModel, id: uuidv7() }`
    /// where `partyModel: PartyModel` declares required `orderId: string` and no
    /// `order` relation or index signature).
    fn data_expr_has_typed_unchecked_fk(
        &self,
        file: FileId,
        expr: &'a Expression<'a>,
        rel_name: &str,
        fk_fields: &[String],
    ) -> bool {
        let Expression::ObjectExpression(obj) = strip_parens(expr) else {
            return false;
        };
        let mut supplied_fks: BTreeSet<String> = BTreeSet::new();
        for prop in &obj.properties {
            match prop {
                ObjectPropertyKind::ObjectProperty(p) => {
                    let Some(k) = key_name(&p.key) else {
                        return false;
                    };
                    if k == rel_name {
                        return false;
                    }
                    if fk_fields.iter().any(|fk| fk == &k) {
                        supplied_fks.insert(k);
                    }
                }
                ObjectPropertyKind::SpreadProperty(s) => {
                    let Expression::Identifier(id) = strip_parens(&s.argument) else {
                        return false;
                    };
                    let Some(fks) = self.typed_flat_model_spread_fks(file, id, rel_name, fk_fields)
                    else {
                        return false;
                    };
                    supplied_fks.extend(fks);
                }
                ObjectPropertyKind::MethodProperty(_) => return false,
            }
        }
        fk_fields.iter().all(|fk| supplied_fks.contains(fk))
    }

    /// True when `expr` is an object literal that explicitly sets every foreign
    /// key in `fk_fields` (after any spread, so no later spread can overwrite
    /// it with `undefined`) to a non-optional scalar expression (literal or a
    /// binding typed `string`/`number`/`bigint`). In Prisma, supplying a
    /// defined scalar FK selects the unchecked input type, which forbids
    /// passing the owning relation field alongside it.
    fn data_expr_explicitly_sets_defined_fks(
        &self,
        file: FileId,
        expr: &'a Expression<'a>,
        fk_fields: &[String],
    ) -> bool {
        let Expression::ObjectExpression(obj) = strip_parens(expr) else {
            return false;
        };
        let last_spread_idx = obj
            .properties
            .iter()
            .rposition(|p| matches!(p, ObjectPropertyKind::SpreadProperty(_)));
        let mut supplied: BTreeSet<String> = BTreeSet::new();
        for (idx, prop) in obj.properties.iter().enumerate() {
            if last_spread_idx.is_some_and(|si| idx < si) {
                continue;
            }
            if let ObjectPropertyKind::ObjectProperty(p) = prop
                && let Some(k) = key_name(&p.key)
                && fk_fields.iter().any(|fk| fk == &k)
                && self.expr_is_required_scalar_ts(file, &p.value)
            {
                supplied.insert(k);
            }
        }
        fk_fields.iter().all(|fk| supplied.contains(fk))
    }

    fn expr_is_required_scalar_ts(&self, file: FileId, expr: &'a Expression<'a>) -> bool {
        match strip_parens(expr) {
            Expression::StringLiteral(_)
            | Expression::NumericLiteral(_)
            | Expression::BigIntLiteral(_)
            | Expression::TemplateLiteral(_) => true,
            Expression::Identifier(id) => {
                let sem = &self.p.files[file].semantic;
                let Some(sym) = id
                    .reference_id
                    .get()
                    .and_then(|r| sem.scoping().get_reference(r).symbol_id())
                else {
                    return false;
                };
                match sem.symbol_declaration(sym).kind() {
                    oxc_ast::AstKind::FormalParameter(p) if !p.optional => p
                        .type_annotation
                        .as_deref()
                        .is_some_and(|ta| is_required_scalar_ts_type(&ta.type_annotation)),
                    oxc_ast::AstKind::VariableDeclarator(v) => v
                        .type_annotation
                        .as_deref()
                        .is_some_and(|ta| is_required_scalar_ts_type(&ta.type_annotation)),
                    _ => false,
                }
            }
            _ => false,
        }
    }

    fn typed_flat_model_spread_fks(
        &self,
        file: FileId,
        id: &'a oxc_ast::ast::IdentifierReference<'a>,
        rel_name: &str,
        fk_fields: &[String],
    ) -> Option<Vec<String>> {
        let sem = &self.p.files[file].semantic;
        let sym = sem
            .scoping()
            .get_reference(id.reference_id.get()?)
            .symbol_id()?;
        let decl_node = sem.scoping().symbol_declaration(sym);
        let nodes = sem.nodes();
        let type_ann = match nodes.kind(decl_node) {
            oxc_ast::AstKind::FormalParameter(p) => p.type_annotation.as_ref(),
            oxc_ast::AstKind::VariableDeclarator(v) => v.type_annotation.as_ref(),
            _ => None,
        }?;
        let oxc_ast::ast::TSType::TSTypeReference(tr) = &type_ann.type_annotation else {
            return None;
        };
        let oxc_ast::ast::TSTypeName::IdentifierReference(ty_id) = &tr.type_name else {
            return None;
        };
        let ty_sym = sem
            .scoping()
            .get_reference(ty_id.reference_id.get()?)
            .symbol_id()?;
        let (tf, tsym) = self.resolve_type_decl_through_imports(file, ty_sym, 0)?;
        let tsem = &self.p.files[tf].semantic;
        let mut found_fks = Vec::new();
        match tsem.symbol_declaration(tsym).kind() {
            oxc_ast::AstKind::Class(c) => {
                if c.heritage.is_some() {
                    return None;
                }
                for el in &c.body.body {
                    match el {
                        oxc_ast::ast::ClassElement::PropertyDefinition(p) if !p.r#static => {
                            let name = key_name(&p.key)?;
                            if name == rel_name {
                                return None;
                            }
                            if !p.optional
                                && fk_fields.iter().any(|fk| fk == &name)
                                && p.type_annotation.as_ref().is_some_and(|ta| {
                                    is_required_scalar_ts_type(&ta.type_annotation)
                                })
                            {
                                found_fks.push(name);
                            }
                        }
                        oxc_ast::ast::ClassElement::TSIndexSignature(_) => return None,
                        _ => {}
                    }
                }
            }
            oxc_ast::AstKind::TSInterfaceDeclaration(iface) => {
                if !iface.extends.is_empty() {
                    return None;
                }
                for sig in &iface.body.body {
                    match sig {
                        oxc_ast::ast::TSSignature::TSPropertySignature(p) => {
                            let name = key_name(&p.key)?;
                            if name == rel_name {
                                return None;
                            }
                            if !p.optional
                                && fk_fields.iter().any(|fk| fk == &name)
                                && p.type_annotation.as_ref().is_some_and(|ta| {
                                    is_required_scalar_ts_type(&ta.type_annotation)
                                })
                            {
                                found_fks.push(name);
                            }
                        }
                        oxc_ast::ast::TSSignature::TSIndexSignature(_) => return None,
                        _ => {}
                    }
                }
            }
            _ => return None,
        }
        Some(found_fks)
    }

    pub(crate) fn resolve_type_decl_through_imports(
        &self,
        file: FileId,
        symbol: oxc_semantic::SymbolId,
        depth: u32,
    ) -> Option<(FileId, oxc_semantic::SymbolId)> {
        if depth > 12 {
            return None;
        }
        if let Some(imp) = self.p.files[file].imports.get(&symbol) {
            let target = self.p.resolve(file, &imp.specifier)?;
            let key = match &imp.name {
                crate::project::ImportName::Named(n) => n.as_str(),
                crate::project::ImportName::Default => "default",
                crate::project::ImportName::Namespace => return None,
            };
            return self.resolve_export_through_barrels(target, key, depth + 1);
        }
        Some((file, symbol))
    }

    fn resolve_export_through_barrels(
        &self,
        file: FileId,
        key: &str,
        depth: u32,
    ) -> Option<(FileId, oxc_semantic::SymbolId)> {
        if depth > 12 {
            return None;
        }
        if let Some(exp) = self.p.files[file].exports.get(key) {
            return match exp {
                crate::project::Export::Local(s) => {
                    self.resolve_type_decl_through_imports(file, *s, depth + 1)
                }
                crate::project::Export::From { specifier, name } => {
                    let next = self.p.resolve(file, specifier.as_str())?;
                    let nkey = match name {
                        crate::project::ImportName::Named(n) => n.as_str(),
                        crate::project::ImportName::Default => "default",
                        crate::project::ImportName::Namespace => return None,
                    };
                    self.resolve_export_through_barrels(next, nkey, depth + 1)
                }
            };
        }
        for star in &self.p.files[file].star_exports {
            if let Some(next) = self.p.resolve(file, star)
                && let Some(found) = self.resolve_export_through_barrels(next, key, depth + 1)
            {
                return Some(found);
            }
        }
        None
    }

    /// True when `v` is provably a defined non-`undefined` scalar value at run
    /// time (literal, generated ID, or a non-optional scalar column on a
    /// database row bind).
    fn definitely_defined_scalar(&self, v: &Value<'a>) -> bool {
        match v {
            Value::Str(_)
            | Value::Num(_)
            | Value::Bool(_)
            | Value::RandomId
            | Value::DefinedScalar
            | Value::Decimal(_)
            | Value::Number(_) => true,
            Value::Name(crate::extract::ops::Name {
                root: crate::extract::ops::Root::Bind(bind),
                path,
            }) => {
                let Some(entity) = self.binds.get(*bind).and_then(|b| b.entity) else {
                    return false;
                };
                let [field_name] = path.as_slice() else {
                    return false;
                };
                self.p
                    .schema
                    .model(&self.ents[entity].name)
                    .and_then(|m| m.fields.iter().find(|f| f.name == *field_name))
                    .is_some_and(|f| !f.optional && !f.list && f.relation.is_none())
            }
            _ => false,
        }
    }

    /// One row created with `data`, as `create` or an element of `createMany`.
    #[allow(clippy::too_many_arguments)]
    fn create_row(
        &mut self,
        t: &Table,
        entity: usize,
        model: usize,
        data: &Value<'a>,
        data_expr: Option<ExprCtx<'a>>,
        on_conflict: OnConflict,
        nested_writes: bool,
        bind: Option<crate::extract::ops::BindId>,
        span: Span,
        site: crate::extract::ops::Site,
    ) {
        let inst_obj = self.instance_as_data_value(data);
        let data = inst_obj.as_ref().unwrap_or(data);
        self.created_with(entity, data);
        if nested_writes {
            self.nested_writes(t, span, model, data, data_expr);
        }
        let status = match self.data_status(t, entity, data, span) {
            None => CreateStatus::Default,
            Some(To::State(s)) => CreateStatus::State(s),
            Some(To::Unknown) => CreateStatus::Unknown,
        };
        let mut set = self.create_nums(t, entity, data, span);
        set.extend(self.create_rels(t, entity, data, span));
        let tags = self.create_tags(entity, data);
        self.emit(IOp::Create {
            entity,
            status,
            set,
            tags,
            on_conflict,
            bind,
            site,
        });
    }

    /// `createMany({ data: [{ key: v }], skipDuplicates: true })` of one row
    /// that gives every field of one unique key of the model: a claim on
    /// that key. Anything else is not one (`None`).
    fn claim(
        &mut self,
        model: usize,
        data: &Value<'a>,
        skip: &Value<'a>,
        span: Span,
    ) -> Option<IOp> {
        if !matches!(skip, Value::Bool(true)) {
            return None;
        }
        let row = match data {
            Value::Array(items) if items.len() == 1 => items[0].clone(),
            Value::Object(_) => data.clone(),
            _ => return None,
        };
        let Value::Object(obj) = row else {
            return None;
        };
        if obj.opaque {
            return None;
        }
        let def = &self.p.schema.models[model];
        let unique = def
            .unique_fields()
            .find(|f| !matches!(obj.get(&f.name), Value::Undefined))?;
        let key = vec![(unique.name.clone(), name_of(&obj.get(&unique.name)))];
        let name = def.name.clone();
        let base = self.pending_name.take().unwrap_or_else(|| "claimed".into());
        let bind = self.new_bind(BindKind::Claim, None, Some(base), None);
        Some(IOp::Claim {
            model: name,
            key,
            bind,
            site: self.site(span),
        })
    }

    /// The text fields a delivery filters on that a create's `data` sets to
    /// a literal (or a constant holding one).
    fn create_tags(&self, entity: usize, data: &Value<'a>) -> Vec<(String, String)> {
        let Value::Object(obj) = data else {
            return Vec::new();
        };
        self.ents[entity]
            .tags
            .iter()
            .filter_map(|f| match obj.get(f) {
                Value::Str(s) => Some((f.clone(), s)),
                _ => None,
            })
            .collect()
    }

    /// The row a `where` names and what it says about the status.
    fn analyze_where(&self, t: &Table, entity: usize, w: &Value<'a>) -> (IRow, Where) {
        let Value::Object(obj) = w else {
            return (IRow::All, Where::Any);
        };
        let model = &self.p.schema.models[self.ents[entity].model];
        let mut row = IRow::All;
        for field in model.unique_fields() {
            let value = match obj.get(&field.name) {
                Value::Object(inner) if inner.has(&t.filter.equals) => inner.get(&t.filter.equals),
                other => other,
            };
            match value {
                Value::Undefined | Value::Null | Value::Object(_) | Value::Array(_) => continue,
                other => {
                    row = IRow::Unique {
                        field: field.name.clone(),
                        value: name_of(&other),
                    };
                    break;
                }
            }
        }
        if self.ents[entity].status_field.is_none() {
            return (row, Where::Any);
        }
        let (filter, _) = self.status_filter(t, entity, obj);
        (row, filter.to_where(&self.ents[entity].states))
    }

    /// Whether a `where` has one key, the unique field that names the row:
    /// nothing else in it can keep the row from matching.
    fn where_only_names_row(&self, w: &Value<'a>) -> bool {
        matches!(w, Value::Object(o) if !o.opaque && o.props.len() == 1)
    }

    /// What a `where` says about tracked numeric fields: comparisons every
    /// row it matches satisfies. Only its top level and `AND` are read; a
    /// filter left out only matches more rows.
    fn num_filter(&self, t: &Table, entity: usize, w: &Value<'a>) -> Vec<(String, CmpOp, IVal)> {
        let mut out = Vec::new();
        if let Value::Object(obj) = w {
            self.num_filter_in(t, entity, obj, &mut out);
        }
        out
    }

    /// A write of a promised entity that changes the status or a tracked
    /// field: the `Int` fields its `where` tests that are not tracked yet
    /// (top level and `AND`, as `num_filter` reads them) decide what the
    /// promise sees, so the next extraction tracks them.
    fn want_filter_fields(&mut self, t: &Table, entity: usize, w: &Value<'a>) {
        if !self.ents[entity].promised {
            return;
        }
        let model = &self.p.schema.models[self.ents[entity].model];
        let mut found = BTreeSet::new();
        let mut stack = vec![w.clone()];
        while let Some(v) = stack.pop() {
            let Value::Object(obj) = v else { continue };
            for f in &model.fields {
                if f.ty == "Int"
                    && !f.optional
                    && !f.list
                    && !self.ents[entity].nums.contains(&f.name)
                    && obj.props.iter().any(|(k, _)| *k == f.name)
                {
                    found.insert(f.name.clone());
                }
            }
            match obj.get(&t.filter.and) {
                Value::Array(items) => stack.extend(items.iter().cloned()),
                other => stack.push(other),
            }
        }
        if !found.is_empty() {
            let name = self.ents[entity].name.clone();
            self.wanted.entry(name).or_default().extend(found);
        }
    }

    fn num_filter_in(
        &self,
        t: &Table,
        entity: usize,
        obj: &Obj<'a>,
        out: &mut Vec<(String, CmpOp, IVal)>,
    ) {
        let f = &t.filter;
        for field in &self.ents[entity].nums {
            match obj.get(field) {
                Value::Undefined => {}
                Value::Object(o) => {
                    if o.opaque {
                        continue;
                    }
                    let mut effective: Vec<(&str, &Value<'a>)> = Vec::new();
                    for (key, value) in &o.props {
                        effective.retain(|(k, _)| *k != key.as_str());
                        effective.push((key.as_str(), value));
                    }
                    for (key, value) in effective {
                        let op = match key {
                            k if k == f.equals => CmpOp::Eq,
                            k if k == f.not => CmpOp::Ne,
                            k if k == f.lt => CmpOp::Lt,
                            k if k == f.lte => CmpOp::Le,
                            k if k == f.gt => CmpOp::Gt,
                            k if k == f.gte => CmpOp::Ge,
                            _ => continue,
                        };
                        if let Some(v) = self.field_val(entity, field, value) {
                            out.push((field.clone(), op, v));
                        }
                    }
                }
                other => {
                    if let Some(v) = self.field_val(entity, field, &other) {
                        out.push((field.clone(), CmpOp::Eq, v));
                    }
                }
            }
        }
        match obj.get(&f.and) {
            Value::Object(inner) => self.num_filter_in(t, entity, &inner, out),
            Value::Array(items) => {
                for item in items.iter() {
                    if let Value::Object(inner) = item {
                        self.num_filter_in(t, entity, inner, out);
                    }
                }
            }
            _ => {}
        }
    }

    /// What a `where` says about the rows the written row relates to through
    /// a single-field foreign key (`queue: { status: ACTIVE }`, or the same
    /// under `is`), at the top level: the related entity's status and
    /// tracked numbers. The related row is the one the foreign key names in
    /// the same `where` (`queueId`), else `"?"`. A filter on a model that is
    /// not an entity, or one it cannot read, is left out: it only matches
    /// more rows.
    fn related_filters(&self, t: &Table, entity: usize, w: &Value<'a>) -> Vec<IRelated> {
        let f = &t.filter;
        let mut out = Vec::new();
        let Value::Object(obj) = w else {
            return out;
        };
        if obj.opaque {
            return out;
        }
        let model = &self.p.schema.models[self.ents[entity].model];
        for (fk, target, referenced) in model.relations() {
            let Some(relation) = model.relation_field(&fk.name) else {
                continue;
            };
            let Some(other) = self
                .ents
                .iter()
                .position(|e| self.p.schema.models[e.model].name == target)
            else {
                continue;
            };
            let inner = match obj.get(relation) {
                Value::Object(o) if !o.opaque && o.props.len() == 1 && o.has(&f.is) => o.get(&f.is),
                Value::Object(o) if !o.opaque && !o.has(&f.is) && !o.has(&f.is_not) => {
                    Value::Object(o)
                }
                _ => continue,
            };
            let (_, filter) = self.analyze_where(t, other, &inner);
            let matches = self.num_filter(t, other, &inner);
            if filter == Where::Any && matches.is_empty() {
                continue;
            }
            let named = match obj.get(&fk.name) {
                Value::Object(o) if !o.opaque && o.props.len() == 1 => o.get(&f.equals),
                v => v,
            };
            let row = IRow::Unique {
                field: referenced.to_owned(),
                value: name_of(&named),
            };
            out.push(IRelated {
                entity: other,
                fk: fk.name.clone(),
                row,
                filter,
                matches,
            });
        }
        out
    }

    /// What a `where` says about relations: a plain value or `equals`, at
    /// the top level. A filter left out only matches more rows.
    fn rel_filter(&self, t: &Table, entity: usize, w: &Value<'a>) -> Vec<(String, CmpOp, IVal)> {
        let mut out = Vec::new();
        let Value::Object(obj) = w else {
            return out;
        };
        for (field, _) in &self.ents[entity].rels {
            let value = match obj.get(field) {
                Value::Object(inner) if !inner.opaque && inner.props.len() == 1 => {
                    inner.get(&t.filter.equals)
                }
                other => other,
            };
            if let Some(v) = self.rel_val(&value) {
                out.push((field.clone(), CmpOp::Eq, v));
            }
        }
        out
    }

    /// Whether `where` says nothing but what `filter` and `matches` keep: its
    /// keys are the status (read exactly), and fields every one of whose
    /// conditions is in `matches`.
    fn where_exact(
        &self,
        t: &Table,
        entity: usize,
        w: &Value<'a>,
        matches: &[(String, CmpOp, IVal)],
    ) -> bool {
        let Value::Object(obj) = w else {
            return matches!(w, Value::Undefined);
        };
        if obj.opaque {
            return false;
        }
        let ent = &self.ents[entity];
        obj.props.iter().all(|(key, value)| {
            if ent.status_field.as_deref() == Some(key.as_str()) {
                return self.status_atom(t, entity, value).1;
            }
            let kept = matches.iter().filter(|(f, ..)| f == key).count();
            match value {
                Value::Object(inner) => !inner.opaque && kept == inner.props.len() && kept > 0,
                _ => kept == 1,
            }
        })
    }

    /// A value naming a row of another entity, as the IR can name it: an
    /// input, a relation or unique field of a read, or a field of an
    /// element of a list the IR does not track.
    pub(crate) fn rel_val(&self, v: &Value<'a>) -> Option<IVal> {
        let Value::Name(name) = v else {
            return None;
        };
        match &name.root {
            crate::extract::ops::Root::Param(_) => Some(IVal::Name(name.clone())),
            crate::extract::ops::Root::Bind(b) => match self.binds[*b].entity {
                Some(e) => match name.path.as_slice() {
                    [field]
                        if self.ents[e].rels.iter().any(|(f, _)| f == field)
                            || self.p.schema.models[self.ents[e].model]
                                .unique_fields()
                                .any(|u| u.name == *field) =>
                    {
                        Some(IVal::Name(name.clone()))
                    }
                    _ => None,
                },
                None if self.binds[*b].kind == BindKind::Element => Some(IVal::Name(name.clone())),
                None => None,
            },
        }
    }

    /// What `data` sets relation `field` to: the foreign key itself, or the
    /// relation field (`seat: { connect: { id } }`, the id it connects;
    /// anything else there, `disconnect` or a nested create, is unknown).
    /// `None` when `data` leaves it alone.
    fn rel_data(&self, t: &Table, entity: usize, field: &str, data: &Value<'a>) -> Option<IVal> {
        let w = &t.write;
        let o = match data {
            Value::Undefined => return None,
            Value::Object(o) if !o.opaque => o,
            _ => return Some(IVal::Unknown),
        };
        let model = &self.p.schema.models[self.ents[entity].model];
        if let Some(rel) = model.relation_field(field) {
            match o.get(rel) {
                Value::Undefined => {}
                Value::Object(r) if !r.opaque && r.props.len() == 1 => {
                    // `connect` by the id the foreign key references.
                    let id = match r.get(&w.connect) {
                        Value::Object(c)
                            if !c.opaque && c.props.len() == 1 && c.props[0].0 == w.connect_by =>
                        {
                            Some(c.props[0].1.clone())
                        }
                        _ => None,
                    };
                    return Some(id.and_then(|v| self.rel_val(&v)).unwrap_or(IVal::Unknown));
                }
                _ => return Some(IVal::Unknown),
            }
        }
        match o.get(field) {
            Value::Undefined => None,
            Value::Object(inner) if !inner.opaque && inner.props.len() == 1 => {
                Some(self.rel_val(&inner.get(&w.set)).unwrap_or(IVal::Unknown))
            }
            other => Some(self.rel_val(&other).unwrap_or(IVal::Unknown)),
        }
    }

    /// The value a create gives each relation: what `data` says.
    fn create_rels(
        &mut self,
        t: &Table,
        entity: usize,
        data: &Value<'a>,
        span: Span,
    ) -> Vec<(String, IVal)> {
        let mut out = Vec::new();
        for (field, _) in self.ents[entity].rels.clone() {
            let val = self
                .rel_data(t, entity, &field, data)
                .unwrap_or(IVal::Unknown);
            if val == IVal::Unknown {
                self.uncover_value(entity, &field, span);
            }
            out.push((field, val));
        }
        out
    }

    /// What a write's `data` sets each relation it touches to.
    fn data_rels(
        &mut self,
        t: &Table,
        entity: usize,
        data: &Value<'a>,
        span: Span,
    ) -> Vec<(String, IUpdate)> {
        let mut out = Vec::new();
        for (field, _) in self.ents[entity].rels.clone() {
            let Some(val) = self.rel_data(t, entity, &field, data) else {
                continue;
            };
            if val == IVal::Unknown {
                self.uncover_value(entity, &field, span);
            }
            out.push((field, IUpdate::Set(val)));
        }
        out
    }

    /// The status filter of a `where`, and whether it is exact: an inexact
    /// filter matches at least the rows the real one does, so it must never
    /// be negated.
    fn status_filter(&self, t: &Table, entity: usize, obj: &Obj<'a>) -> (Filter, bool) {
        let words = &t.filter;
        let field = self.ents[entity]
            .status_field
            .as_deref()
            .expect("a status filter of an entity with a status");
        let (mut filter, mut exact) = self.status_atom(t, entity, &obj.get(field));
        if obj.opaque {
            exact = false;
        }
        let and = |filter: &mut Filter, exact: &mut bool, (f, e): (Filter, bool)| {
            *filter = std::mem::replace(filter, Filter::Any).and(f);
            *exact &= e;
        };
        match obj.get(&words.and) {
            Value::Object(inner) => and(
                &mut filter,
                &mut exact,
                self.status_filter(t, entity, &inner),
            ),
            Value::Array(items) => {
                for item in items.iter() {
                    match item {
                        Value::Object(inner) => and(
                            &mut filter,
                            &mut exact,
                            self.status_filter(t, entity, inner),
                        ),
                        _ => exact = false,
                    }
                }
            }
            Value::Undefined => {}
            _ => exact = false,
        }
        match obj.get(&words.or) {
            Value::Array(items) => {
                let mut any = None::<Filter>;
                let mut all_exact = true;
                for item in items.iter() {
                    let (f, e) = match item {
                        Value::Object(inner) => self.status_filter(t, entity, inner),
                        _ => (Filter::Any, false),
                    };
                    all_exact &= e;
                    any = Some(match any {
                        Some(acc) => acc.or(f),
                        None => f,
                    });
                }
                if let Some(any) = any {
                    and(&mut filter, &mut exact, (any, all_exact));
                }
            }
            Value::Undefined => {}
            _ => exact = false,
        }
        match obj.get(&words.negate) {
            // Negates only an exact filter on the status alone.
            Value::Object(inner)
                if !inner.opaque && inner.props.iter().all(|(k, _)| k == field) =>
            {
                let (f, e) = self.status_filter(t, entity, &inner);
                if e {
                    and(&mut filter, &mut exact, (f.negate(), true));
                } else {
                    exact = false;
                }
            }
            Value::Undefined => {}
            _ => exact = false,
        }
        (filter, exact)
    }

    /// What one status filter value (`'PAID'`, `{ in: [...] }`, ...) allows,
    /// and whether that is exact.
    fn status_atom(&self, t: &Table, entity: usize, v: &Value<'a>) -> (Filter, bool) {
        let words = &t.filter;
        let states = &self.ents[entity].states;
        let set = |items: &[Value<'a>]| -> Option<BTreeSet<String>> {
            items
                .iter()
                .map(|i| {
                    i.as_str()
                        .filter(|s| states.iter().any(|x| x == s))
                        .map(str::to_owned)
                })
                .collect()
        };
        match v {
            Value::Undefined => (Filter::Any, true),
            Value::Str(s) if states.contains(s) => (Filter::In([s.clone()].into()), true),
            Value::Str(_) => (Filter::In(BTreeSet::new()), true),
            Value::Object(o) if !o.opaque => {
                // A later property overrides an earlier one with the same key.
                let mut effective: Vec<(&str, &Value<'a>)> = Vec::new();
                for (key, value) in &o.props {
                    effective.retain(|(k, _)| *k != key.as_str());
                    effective.push((key.as_str(), value));
                }
                let mut f = Filter::Any;
                let mut exact = true;
                for (key, value) in effective {
                    let (atom, e) = match (key, value) {
                        (k, v) if k == words.equals => self.status_atom(t, entity, v),
                        (k, Value::Array(items)) if k == words.r#in => match set(items) {
                            Some(s) => (Filter::In(s), true),
                            None => (Filter::Any, false),
                        },
                        (k, Value::Array(items)) if k == words.not_in => match set(items) {
                            Some(s) => (Filter::NotIn(s), true),
                            None => (Filter::Any, false),
                        },
                        (k, Value::Str(s)) if k == words.not => {
                            (Filter::NotIn([s.clone()].into()), true)
                        }
                        (k, inner @ Value::Object(_)) if k == words.not => {
                            match self.status_atom(t, entity, inner) {
                                (inner, true) => (inner.negate(), true),
                                (_, false) => (Filter::Any, false),
                            }
                        }
                        _ => (Filter::Any, false),
                    };
                    f = f.and(atom);
                    exact &= e;
                }
                (f, exact)
            }
            _ => (Filter::Any, false),
        }
    }

    /// Whether the rows a read returns carry the status, and which tracked
    /// numeric fields they carry.
    fn selected(&self, t: &Table, entity: usize, arg: &Value<'a>) -> (bool, Rc<BTreeSet<String>>) {
        let ent = &self.ents[entity];
        let status = ent
            .status_field
            .as_deref()
            .is_some_and(|f| selects(t, arg, f));
        let nums = ent
            .nums
            .iter()
            .chain(&ent.times)
            .filter(|f| selects(t, arg, f))
            .cloned()
            .collect();
        (status, Rc::new(nums))
    }

    /// The value a create gives each tracked numeric field: what `data`
    /// says, else the schema's `@default`.
    fn create_nums(
        &mut self,
        t: &Table,
        entity: usize,
        data: &Value<'a>,
        span: Span,
    ) -> Vec<(String, IVal)> {
        let mut out = Vec::new();
        for field in self.ents[entity].nums.clone() {
            let value = match data {
                Value::Object(o) => o.get(&field),
                Value::Undefined => Value::Undefined,
                _ => Value::Unknown,
            };
            let val = match value {
                Value::Undefined => {
                    let model = &self.p.schema.models[self.ents[entity].model];
                    // A missing required value makes the library refuse the create:
                    // any value covers it.
                    match model.field(&field).and_then(|f| f.default.as_deref()) {
                        Some(d) => match self.ents[entity].enums.get(&field) {
                            Some(values) => {
                                let other = self.ents[entity].other_labels.get(&field);
                                let raw = if other.is_some() {
                                    d.trim().trim_matches('"')
                                } else {
                                    d.trim()
                                };
                                if values.iter().any(|v| v == raw)
                                    && other.map(String::as_str) != Some(raw)
                                {
                                    IVal::Label(raw.to_owned())
                                } else if let Some(sentinel) = other {
                                    IVal::Label(sentinel.clone())
                                } else {
                                    IVal::Unknown
                                }
                            }
                            None => match crate::ir::parse_decimal(d.trim().trim_matches('"')) {
                                Some(crate::ir::Val::Int(n)) => IVal::Int(n),
                                Some(crate::ir::Val::Dec { dec }) => IVal::Dec(dec),
                                _ => IVal::Unknown,
                            },
                        },
                        None => IVal::Unknown,
                    }
                }
                other => self
                    .field_write_val(entity, &field, &other)
                    .unwrap_or(IVal::Unknown),
            };
            if val == IVal::Unknown {
                self.uncover_value(entity, &field, span);
            }
            out.push((field, val));
        }
        for field in self.ents[entity].times.clone() {
            let value = match data {
                Value::Object(o) => o.get(&field),
                Value::Undefined => Value::Undefined,
                _ => Value::Unknown,
            };
            let val = match value {
                Value::Undefined => {
                    let model = &self.p.schema.models[self.ents[entity].model];
                    let def = model.field(&field).expect("a field of the model");
                    match def.default.as_deref().map(str::trim) {
                        _ if def.updated_at => IVal::Now,
                        Some("now()") => IVal::Now,
                        None if def.optional => IVal::Null,
                        _ => IVal::Unknown,
                    }
                }
                other => time_val(t, &other),
            };
            if val == IVal::Unknown {
                self.uncover_time(entity, &field, span);
            }
            out.push((field, val));
        }
        out
    }

    fn uncover_time(&mut self, entity: usize, field: &str, span: Span) {
        let name = self.entity_name(entity).to_owned();
        self.uncover(
            span,
            format!(
                "a value of {name}.{field} other than the clock or null: modeled as any instant, which may be the clock: any run, this one included, or none may hold the lease"
            ),
        );
    }

    /// What a write's `data` does to each tracked numeric field it touches.
    fn data_nums(
        &mut self,
        t: &Table,
        entity: usize,
        data: &Value<'a>,
        span: Span,
    ) -> Vec<(String, IUpdate)> {
        let w = &t.write;
        let mut out = Vec::new();
        for field in self.ents[entity].nums.clone() {
            let update = match data {
                Value::Undefined => continue,
                Value::Object(o) => match o.get(&field) {
                    Value::Undefined => continue,
                    Value::Object(inner) if !inner.opaque && inner.props.len() == 1 => {
                        let (key, v) = &inner.props[0];
                        let val = match key {
                            k if *k == w.set => self.field_write_val(entity, &field, v),
                            _ if self.ents[entity].enums.contains_key(&field) => None,
                            _ => self.field_write_val(entity, &field, v),
                        }
                        .unwrap_or(IVal::Unknown);
                        match (key, val) {
                            (_, IVal::Unknown) => IUpdate::Set(IVal::Unknown),
                            (k, val) if *k == w.set => IUpdate::Set(val),
                            (k, val) if *k == w.increment => IUpdate::Add(val),
                            (k, val) if *k == w.decrement => IUpdate::Sub(val),
                            _ => IUpdate::Set(IVal::Unknown),
                        }
                    }
                    other => IUpdate::Set(
                        self.field_write_val(entity, &field, &other)
                            .unwrap_or(IVal::Unknown),
                    ),
                },
                _ => IUpdate::Set(IVal::Unknown),
            };
            if *update.val() == IVal::Unknown {
                self.uncover_value(entity, &field, span);
            }
            out.push((field, update));
        }
        for field in self.ents[entity].times.clone() {
            // `@updatedAt`: the client writes the clock when `data` does not.
            let updated_at = self.p.schema.models[self.ents[entity].model]
                .field(&field)
                .is_some_and(|f| f.updated_at);
            let val = match data {
                Value::Undefined if updated_at => IVal::Now,
                Value::Undefined => continue,
                Value::Object(o) => match o.get(&field) {
                    Value::Undefined if updated_at => IVal::Now,
                    Value::Undefined => continue,
                    other => time_val(t, &other),
                },
                _ => IVal::Unknown,
            };
            if val == IVal::Unknown {
                self.uncover_time(entity, &field, span);
            }
            out.push((field, IUpdate::Set(val)));
        }
        out
    }

    /// A value of a tracked field of `entity`: for an enum field, one of its
    /// values or a tracked enum field of a read; otherwise a number (a
    /// `Decimal` field also takes a decimal string).
    ///
    /// For a required `String` field tracked via a synthetic finite domain,
    /// this returns `Some` only for the tracked string literals (never the
    /// synthetic sentinel), so `where` filters never conflate distinct
    /// non-tracked strings.
    pub(crate) fn field_val(&self, entity: usize, field: &str, v: &Value<'a>) -> Option<IVal> {
        match self.ents[entity].enums.get(field) {
            Some(values) => {
                let other = self.ents[entity]
                    .other_labels
                    .get(field)
                    .map(String::as_str);
                match v {
                    Value::Str(s) if values.contains(s) && other != Some(s.as_str()) => {
                        Some(IVal::Label(s.clone()))
                    }
                    Value::Name(_) => match self.num_val(v)? {
                        IVal::Name(n) if self.enum_field_of(&n).is_some() => Some(IVal::Name(n)),
                        _ => None,
                    },
                    _ => None,
                }
            }
            None => match v {
                Value::Str(_) if self.ents[entity].decimals.contains(field) => {
                    self.num_val(&Value::Decimal(std::rc::Rc::new(v.clone())))
                }
                other => self.num_val(other),
            },
        }
    }

    /// Like `field_val`, for values written by a create or update: maps any
    /// concrete string outside a `String` field's synthetic tracked literals
    /// to its sentinel label.
    pub(crate) fn field_write_val(
        &self,
        entity: usize,
        field: &str,
        v: &Value<'a>,
    ) -> Option<IVal> {
        if let Some(val) = self.field_val(entity, field, v) {
            return Some(val);
        }
        if matches!(v, Value::Str(_))
            && let Some(sentinel) = self.ents[entity].other_labels.get(field)
        {
            return Some(IVal::Label(sentinel.clone()));
        }
        None
    }

    fn uncover_value(&mut self, entity: usize, field: &str, span: Span) {
        let name = self.entity_name(entity).to_owned();
        self.uncover(
            span,
            format!(
                "a value of {name}.{field} the extractor cannot evaluate: modeled as any value"
            ),
        );
    }

    /// The status a `data` sets: `None` when it leaves the status alone.
    fn data_status(
        &mut self,
        t: &Table,
        entity: usize,
        data: &Value<'a>,
        span: Span,
    ) -> Option<To> {
        let field = self.ents[entity].status_field.clone()?;
        let name = self.entity_name(entity).to_owned();
        let value = match data {
            Value::Object(o) => o.get(&field),
            Value::Undefined => return None,
            _ => {
                self.uncover(
                    span,
                    format!(
                        "`{}` the extractor cannot see into: the write may set any {name} status",
                        t.args.data
                    ),
                );
                return Some(To::Unknown);
            }
        };
        let literal = match &value {
            // The status is surely not there when the rest of a
            // destructuring took it out (#122).
            Value::Undefined
                if matches!(data, Value::Object(o) if o.opaque
                    && (o.has(&field) || !o.absent.contains(&field))) =>
            {
                self.uncover(
                    span,
                    format!(
                        "`{}` the extractor cannot see into: the write may set any {name} status",
                        t.args.data
                    ),
                );
                return Some(To::Unknown);
            }
            Value::Undefined => return None,
            Value::Str(s) => Some(s.clone()),
            Value::Object(o) if !o.opaque && o.props.len() == 1 => {
                o.get(&t.write.set).as_str().map(str::to_owned)
            }
            _ => None,
        };
        match literal.filter(|s| self.ents[entity].states.contains(s)) {
            Some(state) => Some(To::State(state)),
            None => {
                self.uncover(
                    span,
                    format!("a {name} status the extractor cannot evaluate: modeled as any status"),
                );
                Some(To::Unknown)
            }
        }
    }

    /// A create with this `data`: a generated id it sets (or may set, when
    /// the extractor cannot see into it) is no longer one nobody can know
    /// before the row exists.
    fn created_with(&mut self, entity: usize, data: &Value<'a>) {
        let ent = &mut self.ents[entity];
        match data {
            Value::Object(o) => {
                // A random id the create makes itself (`id: uuidv7()`) is
                // still one no run can know before the row exists.
                let made: Vec<String> = ent
                    .generated
                    .iter()
                    .filter(|f| matches!(o.get(f), Value::RandomId))
                    .cloned()
                    .collect();
                ent.generated
                    .retain(|f| matches!(o.get(f), Value::Undefined | Value::RandomId));
                ent.made.extend(made);
                ent.set_later
                    .retain(|f| matches!(o.get(f), Value::Undefined | Value::Null));
            }
            Value::Undefined => {}
            _ => {
                ent.generated.clear();
                ent.set_later.clear();
            }
        }
    }

    /// The `set_later` candidates a write's `data` gives a value. `data` the
    /// extractor cannot see into may give any of them one: none is a
    /// candidate any more.
    fn sets_later(&mut self, entity: usize, data: &Value<'a>) -> Vec<String> {
        let ent = &mut self.ents[entity];
        match data {
            Value::Object(o) if !o.opaque => ent
                .set_later
                .iter()
                .filter(|f| !matches!(o.get(f), Value::Undefined | Value::Null))
                .cloned()
                .collect(),
            Value::Undefined => Vec::new(),
            _ => {
                ent.set_later.clear();
                Vec::new()
            }
        }
    }

    /// A write of `model` whose `data` may change a column some entity's
    /// foreign key references (`None`: any column) moves that key too: the
    /// database cascades the new value into the children (and transitively into
    /// grandchildren).
    pub(crate) fn parent_rekeyed(&mut self, model: usize, data: Option<&Value<'a>>) {
        self.parent_rekeyed_at(model, data, None, None);
    }

    /// Transitive `ON UPDATE CASCADE` propagation from `model` with update
    /// payload `data` (`None`: any column of `model` may change):
    /// - marks every transitively cascaded foreign-key column on a tracked
    ///   entity in `moved_keys` (downgrading parent-row locks across 1+ hops);
    /// - when `span` is `Some`, emits `havoc` for any tracked entity whose
    ///   tracked column (`status`, `nums`, `times`, `rels`, `tags`, `generated`,
    ///   or `set_later`) receives a cascaded update.
    fn parent_rekeyed_at(
        &mut self,
        model: usize,
        data: Option<&Value<'a>>,
        span: Option<Span>,
        mut seen: Option<&mut BTreeSet<usize>>,
    ) {
        let inst_obj = data.and_then(|d| self.instance_as_data_value(d));
        let data = inst_obj.as_ref().or(data);
        if matches!(data, Some(Value::Undefined)) {
            return;
        }
        let schema = &self.p.schema;
        let origin = &schema.models[model];
        let origin_name = origin.name.clone();
        let col_touched = |col: &str| {
            // Prisma writes `@updatedAt` automatically on every update, even
            // when `data` omits it.
            if origin.field(col).is_some_and(|f| f.updated_at) {
                return true;
            }
            match data {
                Some(Value::Object(o)) if !o.opaque => {
                    !matches!(o.get(col), Value::Undefined)
                        || origin.fields.iter().any(|f| {
                            let owns_col = f
                                .relation
                                .as_ref()
                                .is_some_and(|(fks, _)| fks.iter().any(|fk| fk == col))
                                || f.relation_fields.iter().any(|fk| fk == col)
                                || f.relation_name
                                    == crate::adapter::prisma::schema::RelationName::Unknown;
                            owns_col && !matches!(o.get(&f.name), Value::Undefined)
                        })
                }
                Some(Value::Undefined) => false,
                _ => true,
            }
        };

        let mut moved: Vec<(usize, Option<String>)> = Vec::new();
        let mut havoc_targets: Vec<(usize, String)> = Vec::new();
        let mut touched_cols: BTreeSet<(usize, String)> = BTreeSet::new();
        let mut worklist: Vec<(usize, String)> = Vec::new();

        // Hop 1: find every child FK column referenced by a column of `model`
        // that `data` may modify.
        for (child_idx, child_model) in schema.models.iter().enumerate() {
            for rel_field in &child_model.fields {
                if rel_field.ty != origin_name {
                    continue;
                }
                match &rel_field.relation {
                    Some((fks, refs)) if fks.len() == refs.len() => {
                        for (fk, r) in fks.iter().zip(refs.iter()) {
                            if col_touched(r) && touched_cols.insert((child_idx, fk.clone())) {
                                worklist.push((child_idx, fk.clone()));
                            }
                        }
                    }
                    Some((fks, _)) => {
                        for fk in fks {
                            if touched_cols.insert((child_idx, fk.clone())) {
                                worklist.push((child_idx, fk.clone()));
                            }
                        }
                    }
                    None if !rel_field.relation_fields.is_empty() => {
                        for fk in &rel_field.relation_fields {
                            if touched_cols.insert((child_idx, fk.clone())) {
                                worklist.push((child_idx, fk.clone()));
                            }
                        }
                    }
                    None if rel_field.relation_name
                        == crate::adapter::prisma::schema::RelationName::Unknown =>
                    {
                        if let Some(entity) = self.model_entity[child_idx] {
                            moved.push((entity, None));
                            havoc_targets.push((entity, rel_field.name.clone()));
                        }
                        for f in &child_model.fields {
                            if touched_cols.insert((child_idx, f.name.clone())) {
                                worklist.push((child_idx, f.name.clone()));
                            }
                        }
                    }
                    None => {}
                }
            }
        }

        // Hops 1..N: record effects on tracked entities and follow transitive
        // `ON UPDATE CASCADE` chains (`GrandParent -> Parent -> Child`).
        while let Some((child_idx, fk)) = worklist.pop() {
            if let Some(entity) = self.model_entity[child_idx] {
                moved.push((entity, Some(fk.clone())));
                let ent = &self.ents[entity];
                let is_tracked_col = ent.status_field.as_deref() == Some(fk.as_str())
                    || ent.nums.iter().any(|n| n == &fk)
                    || ent.times.iter().any(|t| t == &fk)
                    || ent.rels.iter().any(|(r, _)| r == &fk)
                    || ent.tags.iter().any(|t| t == &fk)
                    || ent.generated.iter().any(|g| g == &fk)
                    || ent.set_later.iter().any(|s| s == &fk);
                if is_tracked_col {
                    havoc_targets.push((entity, fk.clone()));
                }
            }

            let child_name = &schema.models[child_idx].name;
            for (gc_idx, gc_model) in schema.models.iter().enumerate() {
                for rel_field in &gc_model.fields {
                    if rel_field.ty != *child_name {
                        continue;
                    }
                    match &rel_field.relation {
                        Some((fks, refs)) if fks.len() == refs.len() => {
                            for (gc_fk, r) in fks.iter().zip(refs.iter()) {
                                if r == &fk && touched_cols.insert((gc_idx, gc_fk.clone())) {
                                    worklist.push((gc_idx, gc_fk.clone()));
                                }
                            }
                        }
                        Some((fks, _)) => {
                            for gc_fk in fks {
                                if touched_cols.insert((gc_idx, gc_fk.clone())) {
                                    worklist.push((gc_idx, gc_fk.clone()));
                                }
                            }
                        }
                        None if !rel_field.relation_fields.is_empty() => {
                            for gc_fk in &rel_field.relation_fields {
                                if touched_cols.insert((gc_idx, gc_fk.clone())) {
                                    worklist.push((gc_idx, gc_fk.clone()));
                                }
                            }
                        }
                        None if rel_field.relation_name
                            == crate::adapter::prisma::schema::RelationName::Unknown =>
                        {
                            if let Some(entity) = self.model_entity[gc_idx] {
                                moved.push((entity, None));
                                havoc_targets.push((entity, rel_field.name.clone()));
                            }
                            for f in &gc_model.fields {
                                if touched_cols.insert((gc_idx, f.name.clone())) {
                                    worklist.push((gc_idx, f.name.clone()));
                                }
                            }
                        }
                        None => {}
                    }
                }
            }
        }

        for (entity, fk) in moved {
            self.moved_keys.insert((entity, fk));
        }

        if let Some(span) = span {
            let mut local_seen = BTreeSet::new();
            for (entity, fk) in havoc_targets {
                let fresh = match seen.as_deref_mut() {
                    Some(s) => s.insert(entity),
                    None => local_seen.insert(entity),
                };
                if fresh {
                    let ent_name = self.entity_name(entity).to_owned();
                    self.havoc(
                        entity,
                        span,
                        format!(
                            "an update on {origin_name} may cascade (`ON UPDATE CASCADE`) into {ent_name}.{fk}: anything may happen to {ent_name} rows here"
                        ),
                    );
                }
            }
        }
    }

    /// The foreign keys of an existing row a write's `data` may change: set
    /// directly, or through the relation (`connect`, `disconnect`, ...).
    /// `data` the extractor cannot see into may change any.
    fn note_moved_keys(&mut self, entity: usize, data: &Value<'a>) {
        let model = &self.p.schema.models[self.ents[entity].model];
        match data {
            Value::Object(o) if !o.opaque => {
                let moved: Vec<String> = model
                    .relations()
                    .into_iter()
                    .filter(|(fk, ..)| {
                        !matches!(o.get(&fk.name), Value::Undefined)
                            || model.fields.iter().any(|f| {
                                f.relation
                                    .as_ref()
                                    .is_some_and(|(fks, _)| fks.contains(&fk.name))
                                    && !matches!(o.get(&f.name), Value::Undefined)
                            })
                    })
                    .map(|(fk, ..)| fk.name.clone())
                    .collect();
                for fk in moved {
                    self.moved_keys.insert((entity, Some(fk)));
                }
            }
            Value::Undefined => {}
            _ => {
                self.moved_keys.insert((entity, None));
            }
        }
    }

    /// A filter on a `set_later` field that may match a row with no value
    /// in it takes the field off the list. The library refuses `null` and
    /// `undefined` for a unique field in the methods that take a unique
    /// `where` (`unique`: `findUnique`, `update`, `upsert`, ...); elsewhere `null` is
    /// `IS NULL` (it finds exactly the rows nothing gave a value yet) and
    /// `undefined` drops the filter, and an input may be either.
    fn lookups_by_set_later(&mut self, t: &Table, entity: usize, unique: bool, w: &Value<'a>) {
        if self.ents[entity].set_later.is_empty() {
            return;
        }
        let words = &t.filter;
        let combinators = [&words.and, &words.or, &words.negate];
        if unique {
            // Refused only when it is the one unique field the `where`
            // gives: with another, an `undefined` one is dropped and the
            // other finds the row.
            if let Value::Object(obj) = w {
                let model = &self.p.schema.models[self.ents[entity].model];
                let given: Vec<String> = model
                    .unique_fields()
                    .filter(|f| !matches!(obj.get(&f.name), Value::Undefined))
                    .map(|f| f.name.clone())
                    .collect();
                // A key that is no field and no operator is a compound
                // unique (`a_b` of `@@unique([a, b])` or `@@id`), and so
                // is a spread that may hold one.
                let compound = obj.opaque
                    || obj.props.iter().any(|(k, v)| {
                        model.field(k).is_none()
                            && !combinators.contains(&k)
                            && !matches!(v, Value::Undefined)
                    });
                if given.len() > 1 || (compound && !given.is_empty()) {
                    for f in &given {
                        self.ents[entity].set_later.remove(f);
                    }
                }
            }
            return;
        }
        let Value::Object(obj) = w else {
            // A `where` the extractor cannot see into may name any field.
            if !matches!(w, Value::Undefined) {
                self.ents[entity].set_later.clear();
            }
            return;
        };
        if obj.opaque {
            self.ents[entity].set_later.clear();
            return;
        }
        // Only the top level is read; a field under `AND`, `OR` or `NOT`
        // counts too, conservatively.
        let nested = combinators
            .iter()
            .any(|k| !matches!(obj.get(k), Value::Undefined));
        let named: Vec<String> = self.ents[entity]
            .set_later
            .iter()
            .filter(|f| nested || !matches!(obj.get(f), Value::Undefined))
            .cloned()
            .collect();
        for f in named {
            self.ents[entity].set_later.remove(&f);
        }
    }

    /// The read whose status a write's `where` asks for (`status:
    /// current.status`, or `{ equals: current.status }`), when nothing else
    /// in the filter says anything about the status.
    fn compare_and_set(
        &self,
        t: &Table,
        entity: usize,
        filter: &Where,
        w: &Value<'a>,
    ) -> Option<BindId> {
        let field = self.ents[entity].status_field.as_deref()?;
        let Value::Object(obj) = w else {
            return None;
        };
        if obj.opaque || *filter != Where::Any {
            return None;
        }
        let value = match obj.get(field) {
            Value::Object(inner) if !inner.opaque && inner.props.len() == 1 => {
                inner.get(&t.filter.equals)
            }
            other => other,
        };
        match value {
            Value::Status(bind) if self.binds[bind].entity == Some(entity) => Some(bind),
            _ => None,
        }
    }

    /// Writes into tracked models through relation fields of `model`.
    fn nested_writes(
        &mut self,
        t: &Table,
        span: Span,
        model: usize,
        data: &Value<'a>,
        data_expr: Option<ExprCtx<'a>>,
    ) {
        let inst_obj = self.instance_as_data_value(data);
        let data = inst_obj.as_ref().unwrap_or(data);
        let mut seen = BTreeSet::new();
        self.nested_writes_in(
            t,
            span,
            model,
            data,
            data_expr,
            false,
            &[],
            false,
            None,
            false,
            &mut seen,
            0,
        );
    }

    #[allow(clippy::too_many_arguments)]
    fn nested_writes_in(
        &mut self,
        t: &Table,
        span: Span,
        model: usize,
        data: &Value<'a>,
        data_expr: Option<ExprCtx<'a>>,
        allow_array: bool,
        wrapper_data_keys: &[String],
        wrapper_or_whole: bool,
        excluded_field: Option<usize>,
        create_only: bool,
        seen: &mut BTreeSet<usize>,
        depth: u32,
    ) {
        if depth > 8 {
            self.havoc_reachable(
                t,
                span,
                model,
                excluded_field,
                create_only,
                seen,
                &format!("`{}` nested too deeply", t.args.data),
            );
            return;
        }
        let schema = &self.p.schema;
        // Each relation field (excluding the unambiguous inverse back-relation
        // omitted by the enclosing nested input type, and any owning relation
        // whose scalar foreign-key fields are provably set to defined values
        // in `data`, which selects Prisma's unchecked input type and forbids
        // supplying the relation field alongside its scalar FK), its model,
        // and whether the foreign key is on this side.
        let scalar_fk_excluded = |f: &crate::adapter::prisma::schema::FieldDef| -> bool {
            if f.relation_fields.is_empty() {
                return false;
            }
            if let Value::Object(obj) = data
                && f.relation_fields
                    .iter()
                    .all(|fk| self.definitely_defined_scalar(&obj.get(fk)))
            {
                return true;
            }
            if let Some(ctx) = data_expr.as_ref()
                && (self.data_expr_has_typed_unchecked_fk(
                    ctx.file,
                    ctx.expr,
                    &f.name,
                    &f.relation_fields,
                ) || self.data_expr_explicitly_sets_defined_fks(
                    ctx.file,
                    ctx.expr,
                    &f.relation_fields,
                ))
            {
                return true;
            }
            false
        };
        let relations: Vec<(String, usize, bool)> = schema.models[model]
            .fields
            .iter()
            .enumerate()
            .filter(|(fi, f)| excluded_field != Some(*fi) && !scalar_fk_excluded(f))
            .filter_map(|(_, f)| {
                schema
                    .models
                    .iter()
                    .position(|m| m.name == f.ty)
                    .map(|i| (f.name.clone(), i, f.relation.is_some()))
            })
            .collect();
        if relations.is_empty() {
            return;
        }
        if matches!(data, Value::Undefined | Value::Null) {
            return;
        }
        // Unwrap conditional object trees (`{ ...BASE, ...(cond && { k: v }) }`)
        // when every leaf is statically known non-opaque.
        if let Value::CondObj(cond) = data {
            let mut leaves = Vec::new();
            collect_cond_obj_leaves(cond, &mut leaves);
            if leaves.iter().all(|l| match l {
                crate::extract::value::CondLeaf::Obj(o) => !o.opaque,
                _ => true,
            }) {
                for leaf in leaves {
                    if let crate::extract::value::CondLeaf::Obj(o) = leaf {
                        self.nested_writes_in(
                            t,
                            span,
                            model,
                            &Value::Object(o),
                            None,
                            allow_array,
                            wrapper_data_keys,
                            wrapper_or_whole,
                            excluded_field,
                            create_only,
                            seen,
                            depth + 1,
                        );
                    }
                }
                return;
            }
        }
        // Unwrap bounded `Value::OneOf` alternatives (e.g. ternary payloads).
        if let Value::OneOf(alts) = data
            && !alts.is_empty()
        {
            let alts = alts.clone();
            let cond_arms = data_expr.as_ref().and_then(|ctx| {
                if let oxc_ast::ast::Expression::ConditionalExpression(c) = strip_parens(ctx.expr) {
                    Some((
                        ExprCtx {
                            file: ctx.file,
                            frame: ctx.frame,
                            expr: &c.consequent,
                            cb_locals: ctx.cb_locals.clone(),
                        },
                        ExprCtx {
                            file: ctx.file,
                            frame: ctx.frame,
                            expr: &c.alternate,
                            cb_locals: ctx.cb_locals.clone(),
                        },
                    ))
                } else {
                    None
                }
            });
            for (idx, alt) in alts.iter().enumerate() {
                let arm_expr = match (&cond_arms, alts.len(), idx) {
                    (Some((c, _)), 2, 0) => Some(c.clone()),
                    (Some((_, a)), 2, 1) => Some(a.clone()),
                    _ => None,
                };
                self.nested_writes_in(
                    t,
                    span,
                    model,
                    alt,
                    arm_expr,
                    allow_array,
                    wrapper_data_keys,
                    wrapper_or_whole,
                    excluded_field,
                    create_only,
                    seen,
                    depth + 1,
                );
            }
            return;
        }
        // Fast path: non-opaque `Value::Object`.
        if let Value::Object(obj) = data
            && !obj.opaque
        {
            let obj = obj.clone();
            for (field, target, owns_key) in relations {
                let nested_val = obj.get(&field);
                let nested_expr = data_expr
                    .as_ref()
                    .and_then(|e| self.expr_prop(e, &field, span));
                self.handle_nested_relation_input(
                    t,
                    span,
                    model,
                    &field,
                    target,
                    owns_key,
                    nested_val,
                    nested_expr,
                    create_only,
                    seen,
                    depth,
                );
            }
            return;
        }

        // Opaque payload (e.g. validated DTO parameter/spread, `.map(...)`
        // projection, clean internal domain model instance #57, or closed
        // internal TypeScript payload type #228): prove a finite upper bound on
        // runtime keys before falling back to havoc.
        let bounded = match self.analyze_nested_payload(
            data,
            data_expr.as_ref(),
            &relations,
            allow_array,
            wrapper_data_keys,
            wrapper_or_whole,
            span,
        ) {
            PayloadKeys::Bounded { keys, explicit } => PayloadKeys::Bounded { keys, explicit },
            PayloadKeys::Unknown => self.typed_payload_keys(
                data,
                data_expr.as_ref(),
                &relations,
                allow_array,
                wrapper_data_keys,
                wrapper_or_whole,
                span,
            ),
        };
        if let PayloadKeys::Bounded { explicit, .. } = bounded {
            for (field, target, owns_key) in relations {
                let Some((_, opt_val, opt_expr)) =
                    explicit.iter().rev().find(|(k, ..)| k == &field)
                else {
                    // Relation field is provably absent at runtime.
                    continue;
                };
                let nested_val = opt_val.clone().unwrap_or(Value::Unknown);
                self.handle_nested_relation_input(
                    t,
                    span,
                    model,
                    &field,
                    target,
                    owns_key,
                    nested_val,
                    opt_expr.clone(),
                    create_only,
                    seen,
                    depth,
                );
            }
            return;
        }

        // Fail-closed fallback: honor `#122` destructuring `absent` keys when
        // present, otherwise havoc every reachable tracked entity.
        let obj = match data {
            Value::Object(o) if relations.iter().any(|(f, ..)| o.absent.contains(f)) => o.clone(),
            _ => {
                // Opaque data may carry nested writes into any related model
                // reachable without backtracking across the omitted inverse
                // relation (plus FK cascades when updates/deletes are allowed).
                self.havoc_reachable(
                    t,
                    span,
                    model,
                    excluded_field,
                    create_only,
                    seen,
                    &format!("`{}` the extractor cannot see into", t.args.data),
                );
                return;
            }
        };
        for (field, target, owns_key) in relations {
            let nested_val = obj.get(&field);
            let nested_expr = data_expr
                .as_ref()
                .and_then(|e| self.expr_prop(e, &field, span));
            self.handle_nested_relation_input(
                t,
                span,
                model,
                &field,
                target,
                owns_key,
                nested_val,
                nested_expr,
                create_only,
                seen,
                depth,
            );
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn handle_nested_relation_input(
        &mut self,
        t: &Table,
        span: Span,
        model: usize,
        field: &str,
        target: usize,
        owns_key: bool,
        nested_val: Value<'a>,
        nested_expr: Option<ExprCtx<'a>>,
        create_only: bool,
        seen: &mut BTreeSet<usize>,
        depth: u32,
    ) {
        // Unwrap `Value::OneOf` (e.g. `cond ? { create: ... } : undefined`)
        // and `Value::CondObj` before failing closed.
        if let Value::OneOf(alts) = nested_val {
            if alts.is_empty() {
                return;
            }
            let cond_arms = nested_expr.as_ref().and_then(|ctx| {
                if let oxc_ast::ast::Expression::ConditionalExpression(c) = strip_parens(ctx.expr) {
                    Some((
                        ExprCtx {
                            file: ctx.file,
                            frame: ctx.frame,
                            expr: &c.consequent,
                            cb_locals: ctx.cb_locals.clone(),
                        },
                        ExprCtx {
                            file: ctx.file,
                            frame: ctx.frame,
                            expr: &c.alternate,
                            cb_locals: ctx.cb_locals.clone(),
                        },
                    ))
                } else {
                    None
                }
            });
            let non_nullish = alts
                .iter()
                .filter(|v| !matches!(v, Value::Undefined | Value::Null))
                .count();
            for (idx, alt) in alts.iter().enumerate() {
                if matches!(alt, Value::Undefined | Value::Null) {
                    continue;
                }
                let arm_expr = match (&cond_arms, alts.len(), idx) {
                    (Some((c, _)), 2, 0) => Some(c.clone()),
                    (Some((_, a)), 2, 1) => Some(a.clone()),
                    (Some((c, a)), _, _) if non_nullish == 1 => {
                        if is_undefined_or_null_expr(a.expr) {
                            Some(c.clone())
                        } else if is_undefined_or_null_expr(c.expr) {
                            Some(a.clone())
                        } else {
                            None
                        }
                    }
                    _ => None,
                };
                self.handle_nested_relation_input(
                    t,
                    span,
                    model,
                    field,
                    target,
                    owns_key,
                    alt.clone(),
                    arm_expr,
                    create_only,
                    seen,
                    depth,
                );
            }
            return;
        }
        if let Value::CondObj(cond) = nested_val {
            let mut leaves = Vec::new();
            collect_cond_obj_leaves(&cond, &mut leaves);
            for leaf in leaves {
                let leaf_val = match leaf {
                    crate::extract::value::CondLeaf::Obj(o) => Value::Object(o),
                    crate::extract::value::CondLeaf::Null => Value::Null,
                    crate::extract::value::CondLeaf::Undefined => Value::Undefined,
                    crate::extract::value::CondLeaf::Falsy => Value::Unknown,
                };
                self.handle_nested_relation_input(
                    t,
                    span,
                    model,
                    field,
                    target,
                    owns_key,
                    leaf_val,
                    None,
                    create_only,
                    seen,
                    depth,
                );
            }
            return;
        }
        let nested = match nested_val {
            Value::Undefined | Value::Null => return,
            Value::Object(nested) if !nested.opaque => nested,
            _ => {
                // When the interpreter merged a conditional relation input
                // (e.g. `cond ? { create: ... } : undefined`) to `Unknown`,
                // recover the closed literal arms from `nested_expr` before
                // failing closed (#228).
                if let Some(ref expr_ctx) = nested_expr
                    && self.handle_nested_relation_input_from_expr(
                        t,
                        span,
                        model,
                        field,
                        target,
                        owns_key,
                        expr_ctx,
                        create_only,
                        seen,
                        depth,
                    )
                {
                    return;
                }
                // A relation input the extractor cannot see into: fail
                // closed (it may delete/update `target` or cascade back).
                self.havoc_target(span, target, field, seen);
                self.havoc_reachable(
                    t,
                    span,
                    target,
                    None,
                    false,
                    seen,
                    &format!("a relation input `{field}` the extractor cannot see into"),
                );
                return;
            }
        };
        // From the side without the foreign key, `connect` and
        // `disconnect` change the other rows' foreign keys.
        let moves = !owns_key && (nested.has(&t.write.connect) || nested.has(&t.write.disconnect));
        if moves || t.nested.writes.iter().any(|w| nested.has(w)) {
            self.havoc_target(span, target, field, seen);
        }
        // A nested update of a parent may change a column children's
        // foreign keys reference, which cascades into them (transitively).
        // From the non-FK side, `connect`, `disconnect`, `set`, and
        // `connectOrCreate` also update existing `target` rows' FK column.
        let non_fk_rekeys =
            !owns_key && (moves || t.nested.rekeys_from_non_fk.iter().any(|w| nested.has(w)));
        if non_fk_rekeys || t.nested.rekeys.iter().any(|w| nested.has(w)) {
            self.parent_rekeyed_at(target, None, Some(span), Some(seen));
        }
        // Deleting `target` rows can trigger `ON DELETE CASCADE` /
        // `ON DELETE SET NULL` into tracked descendants holding an FK.
        if t.nested.deletes.iter().any(|w| nested.has(w)) {
            self.cascade_delete(target, span, Some(seen));
        }
        let back = t
            .nested
            .excludes_back_relation
            .then(|| self.p.schema.inverse_relation(model, field))
            .flatten()
            .map(|(_, inv_idx)| inv_idx);
        for item in self.nested_payloads_with_expr(t, &nested, nested_expr.as_ref(), span) {
            self.nested_writes_in(
                t,
                span,
                target,
                &item.value,
                item.expr,
                item.allow_array,
                item.wrapper_data_keys,
                item.wrapper_or_whole,
                back,
                create_only || item.create_only,
                seen,
                depth + 1,
            );
        }
    }

    /// Recovers a statically-closed relation input object (or conditional
    /// ternary whose arms are closed relation input objects or `undefined`/
    /// `null`) from `expr_ctx` when the value interpreter merged it to
    /// `Value::Unknown` (#228). Returns `true` when every arm was handled
    /// soundly, `false` to fall back to fail-closed havoc.
    #[allow(clippy::too_many_arguments)]
    fn handle_nested_relation_input_from_expr(
        &mut self,
        t: &Table,
        span: Span,
        model: usize,
        field: &str,
        target: usize,
        owns_key: bool,
        expr_ctx: &ExprCtx<'a>,
        create_only: bool,
        seen: &mut BTreeSet<usize>,
        depth: u32,
    ) -> bool {
        if depth > 8 {
            return false;
        }
        match strip_parens(expr_ctx.expr) {
            Expression::NullLiteral(_) => true,
            Expression::Identifier(id) if id.name == "undefined" => true,
            Expression::ConditionalExpression(c) => {
                let c_ctx = ExprCtx {
                    file: expr_ctx.file,
                    frame: expr_ctx.frame,
                    expr: &c.consequent,
                    cb_locals: expr_ctx.cb_locals.clone(),
                };
                let a_ctx = ExprCtx {
                    file: expr_ctx.file,
                    frame: expr_ctx.frame,
                    expr: &c.alternate,
                    cb_locals: expr_ctx.cb_locals.clone(),
                };
                // Only commit if both arms are statically closed relation inputs.
                if !is_closed_relation_input_expr(c_ctx.expr)
                    || !is_closed_relation_input_expr(a_ctx.expr)
                {
                    return false;
                }
                self.handle_nested_relation_input_from_expr(
                    t,
                    span,
                    model,
                    field,
                    target,
                    owns_key,
                    &c_ctx,
                    create_only,
                    seen,
                    depth + 1,
                ) && self.handle_nested_relation_input_from_expr(
                    t,
                    span,
                    model,
                    field,
                    target,
                    owns_key,
                    &a_ctx,
                    create_only,
                    seen,
                    depth + 1,
                )
            }
            Expression::ObjectExpression(obj) => {
                let mut synth = Obj::default();
                for prop in &obj.properties {
                    match prop {
                        ObjectPropertyKind::ObjectProperty(p) => {
                            let Some(k) = key_name(&p.key) else {
                                return false;
                            };
                            synth.props.push((k, Value::Unknown));
                        }
                        _ => return false,
                    }
                }
                self.handle_nested_relation_input(
                    t,
                    span,
                    model,
                    field,
                    target,
                    owns_key,
                    Value::Object(std::rc::Rc::new(synth)),
                    Some(expr_ctx.clone()),
                    create_only,
                    seen,
                    depth + 1,
                );
                true
            }
            _ => false,
        }
    }

    fn havoc_target(&mut self, span: Span, target: usize, field: &str, seen: &mut BTreeSet<usize>) {
        if let Some(entity) = self.model_entity[target]
            && seen.insert(entity)
        {
            let name = self.entity_name(entity).to_owned();
            self.havoc(
                entity,
                span,
                format!("a nested write into {name} through `{field}` is not modeled: anything may happen to {name} rows here"),
            );
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn havoc_reachable(
        &mut self,
        t: &Table,
        span: Span,
        model: usize,
        excluded_field: Option<usize>,
        create_only: bool,
        seen: &mut BTreeSet<usize>,
        what: &str,
    ) {
        for target in self.reachable_entities(t, model, excluded_field, create_only) {
            if seen.insert(target) {
                let name = self.entity_name(target).to_owned();
                self.havoc(
                    target,
                    span,
                    format!(
                        "{what} may write related {name} rows: anything may happen to them here"
                    ),
                );
            }
        }
    }

    /// Tracked entities reachable from `model` through nested writes (starting
    /// with `excluded_field` omitted on `model`, and never immediately
    /// backtracking across a relation's unique inverse when
    /// `t.nested.excludes_back_relation` is set), plus foreign-key cascade
    /// targets (`ON DELETE` / `ON UPDATE`) whenever `!create_only`.
    ///
    /// Uses a 3-state visit lattice (`Unvisited -> Except(skip) -> All`) so
    /// every relation edge is expanded at most once while still catching
    /// multi-hop and self-relation cycles that re-enter a model through a
    /// different relation and regain access to the previously excluded field.
    fn reachable_entities(
        &self,
        t: &Table,
        model: usize,
        excluded_field: Option<usize>,
        create_only: bool,
    ) -> Vec<usize> {
        #[derive(Clone, Copy, PartialEq, Eq)]
        enum Visit {
            Unvisited,
            Except(usize),
            All,
        }

        let schema = &self.p.schema;
        let n = schema.models.len();
        let mut visited = vec![Visit::Unvisited; n];
        let mut cascaded = vec![false; n];
        let mut write_stack: Vec<(usize, Option<usize>)> = vec![(model, excluded_field)];
        let mut cascade_stack: Vec<usize> = Vec::new();
        let mut out = BTreeSet::new();

        let mut record = |target: usize| {
            if let Some(entity) = self.model_entity[target] {
                out.insert(entity);
            }
        };

        while let Some((m, skip)) = write_stack.pop() {
            let expand_only: Option<usize> = match (visited[m], skip) {
                (Visit::All, _) => continue,
                (Visit::Except(prev), Some(s)) if prev == s => continue,
                (Visit::Except(prev), _) => {
                    visited[m] = Visit::All;
                    Some(prev)
                }
                (Visit::Unvisited, Some(s)) => {
                    visited[m] = Visit::Except(s);
                    None
                }
                (Visit::Unvisited, None) => {
                    visited[m] = Visit::All;
                    None
                }
            };

            for (fi, field) in schema.models[m].fields.iter().enumerate() {
                if let Some(only) = expand_only {
                    if fi != only {
                        continue;
                    }
                } else if skip == Some(fi) {
                    continue;
                }
                let Some(target) = schema.models.iter().position(|x| x.name == field.ty) else {
                    continue;
                };
                record(target);
                let next_skip = t
                    .nested
                    .excludes_back_relation
                    .then(|| schema.inverse_relation(m, &field.name))
                    .flatten()
                    .map(|(_, inv_idx)| inv_idx);
                write_stack.push((target, next_skip));
                if !create_only && !cascaded[target] {
                    cascaded[target] = true;
                    cascade_stack.push(target);
                }
            }
        }

        while let Some(parent) = cascade_stack.pop() {
            let parent_name = &schema.models[parent].name;
            for (child, child_model) in schema.models.iter().enumerate() {
                if holds_fk_to(child_model, parent_name) {
                    record(child);
                    if !cascaded[child] {
                        cascaded[child] = true;
                        cascade_stack.push(child);
                    }
                }
            }
        }

        out.into_iter().collect()
    }

    /// Transitive `ON DELETE CASCADE` / `ON DELETE SET NULL` propagation from
    /// deleting rows of `model`: any tracked entity holding (directly or
    /// transitively) a foreign key referencing `model` may have rows deleted or
    /// its foreign-key columns nulled out.
    fn cascade_delete(&mut self, model: usize, span: Span, mut seen: Option<&mut BTreeSet<usize>>) {
        let schema = &self.p.schema;
        let origin_name = schema.models[model].name.clone();
        let mut cascaded = vec![false; schema.models.len()];
        cascaded[model] = true;
        let mut stack = vec![model];
        let mut targets = Vec::new();
        while let Some(parent) = stack.pop() {
            let parent_name = &schema.models[parent].name;
            for (child, child_model) in schema.models.iter().enumerate() {
                if holds_fk_to(child_model, parent_name) && !cascaded[child] {
                    cascaded[child] = true;
                    if let Some(entity) = self.model_entity[child] {
                        targets.push(entity);
                    }
                    stack.push(child);
                }
            }
        }
        let mut local_seen = BTreeSet::new();
        for entity in targets {
            let fresh = match seen.as_deref_mut() {
                Some(s) => s.insert(entity),
                None => local_seen.insert(entity),
            };
            if fresh {
                let ent_name = self.entity_name(entity).to_owned();
                self.havoc(
                    entity,
                    span,
                    format!(
                        "deleting {origin_name} rows may cascade (`ON DELETE`) into {ent_name}: anything may happen to {ent_name} rows here"
                    ),
                );
            }
        }
    }
}

/// Whether `model` holds (or may hold, on an unparsed `@relation`) a foreign
/// key referencing `parent_name`.
fn holds_fk_to(model: &crate::adapter::prisma::schema::ModelDef, parent_name: &str) -> bool {
    model.fields.iter().any(|f| {
        f.ty == parent_name
            && (f.relation.is_some()
                || !f.relation_fields.is_empty()
                || f.relation_name == crate::adapter::prisma::schema::RelationName::Unknown)
    })
}

struct NestedPayloadItem<'a, 't> {
    value: Value<'a>,
    expr: Option<ExprCtx<'a>>,
    allow_array: bool,
    wrapper_data_keys: &'t [String],
    wrapper_or_whole: bool,
    create_only: bool,
}

impl<'p, 'a> Extractor<'p, 'a> {
    /// The data the nested writes of a relation input carry to the related
    /// model, as the table's payloads say, paired with its aligned AST context
    /// and whether that payload is `create_only` (cannot nest `update`/`delete`
    /// cascades).
    fn nested_payloads_with_expr<'t>(
        &self,
        t: &'t Table,
        nested: &Obj<'a>,
        nested_expr: Option<&ExprCtx<'a>>,
        prisma_call_span: Span,
    ) -> Vec<NestedPayloadItem<'a, 't>> {
        let each = |v: Value<'a>| -> Vec<Value<'a>> {
            match v {
                Value::Array(items) => items.to_vec(),
                Value::Undefined => Vec::new(),
                other => vec![other],
            }
        };
        let expand_exprs = |ctx: Option<ExprCtx<'a>>, count: usize| -> Vec<Option<ExprCtx<'a>>> {
            let Some(ctx) = ctx else {
                return vec![None; count];
            };
            if count == 1 {
                return vec![Some(ctx)];
            }
            if let oxc_ast::ast::Expression::ArrayExpression(arr) =
                crate::extract::interp::strip_parens(ctx.expr)
                && arr.elements.len() == count
                && arr.elements.iter().all(|el| {
                    !matches!(
                        el,
                        oxc_ast::ast::ArrayExpressionElement::SpreadElement(_)
                            | oxc_ast::ast::ArrayExpressionElement::Elision(_)
                    ) && el.as_expression().is_some()
                })
            {
                return arr
                    .elements
                    .iter()
                    .map(|el| {
                        el.as_expression().map(|e| ExprCtx {
                            file: ctx.file,
                            frame: ctx.frame,
                            expr: e,
                            cb_locals: ctx.cb_locals.clone(),
                        })
                    })
                    .collect();
            }
            vec![None; count]
        };

        let mut out = Vec::new();
        for payload in &t.nested.payloads {
            let items = each(nested.get(&payload.key));
            if items.is_empty() {
                continue;
            }
            let raw_expr =
                nested_expr.and_then(|e| self.expr_prop(e, &payload.key, prisma_call_span));
            let item_exprs = expand_exprs(raw_expr, items.len());
            for (item, item_expr) in items.into_iter().zip(item_exprs) {
                if payload.data.is_empty() {
                    out.push(NestedPayloadItem {
                        value: item,
                        expr: item_expr,
                        allow_array: true,
                        wrapper_data_keys: &[],
                        wrapper_or_whole: false,
                        create_only: payload.create_only,
                    });
                    continue;
                }
                for key in &payload.data {
                    match &item {
                        Value::Object(o) if payload.or_whole && o.has(key) => {
                            // A 1:1 `update` accepts either `{ where?, data }` or
                            // the direct payload — which may itself have a scalar
                            // field named `data`. Inspect both the inner value and
                            // the outer object so sibling relation writes are never
                            // dropped.
                            let inner = o.get(key);
                            let inner_expr = item_expr
                                .as_ref()
                                .and_then(|e| self.expr_prop(e, key, prisma_call_span));
                            if payload.list {
                                let elems = each(inner);
                                let elem_exprs = expand_exprs(inner_expr, elems.len());
                                for (elem, e_expr) in elems.into_iter().zip(elem_exprs) {
                                    out.push(NestedPayloadItem {
                                        value: elem,
                                        expr: e_expr,
                                        allow_array: true,
                                        wrapper_data_keys: &[],
                                        wrapper_or_whole: false,
                                        create_only: payload.create_only,
                                    });
                                }
                            } else {
                                out.push(NestedPayloadItem {
                                    value: inner,
                                    expr: inner_expr,
                                    allow_array: false,
                                    wrapper_data_keys: &[],
                                    wrapper_or_whole: false,
                                    create_only: payload.create_only,
                                });
                            }
                            out.push(NestedPayloadItem {
                                value: item.clone(),
                                expr: item_expr.clone(),
                                allow_array: false,
                                wrapper_data_keys: &[],
                                wrapper_or_whole: false,
                                create_only: payload.create_only,
                            });
                        }
                        Value::Object(o)
                            if payload.or_whole
                                && !o.has(key)
                                && (!o.opaque || o.absent.contains(key)) =>
                        {
                            out.push(NestedPayloadItem {
                                value: item.clone(),
                                expr: item_expr.clone(),
                                allow_array: false,
                                wrapper_data_keys: &[],
                                wrapper_or_whole: false,
                                create_only: payload.create_only,
                            });
                        }
                        Value::Object(o) if payload.or_whole && !o.has(key) => {
                            out.push(NestedPayloadItem {
                                value: Value::Unknown,
                                expr: item_expr.clone(),
                                allow_array: false,
                                wrapper_data_keys: &payload.data,
                                wrapper_or_whole: true,
                                create_only: payload.create_only,
                            });
                        }
                        Value::Object(o) => {
                            let data = o.get(key);
                            let inner_expr = item_expr
                                .as_ref()
                                .and_then(|e| self.expr_prop(e, key, prisma_call_span));
                            if payload.list {
                                let elems = each(data);
                                let elem_exprs = expand_exprs(inner_expr, elems.len());
                                for (elem, e_expr) in elems.into_iter().zip(elem_exprs) {
                                    out.push(NestedPayloadItem {
                                        value: elem,
                                        expr: e_expr,
                                        allow_array: true,
                                        wrapper_data_keys: &[],
                                        wrapper_or_whole: false,
                                        create_only: payload.create_only,
                                    });
                                }
                            } else {
                                out.push(NestedPayloadItem {
                                    value: data,
                                    expr: inner_expr,
                                    allow_array: false,
                                    wrapper_data_keys: &[],
                                    wrapper_or_whole: false,
                                    create_only: payload.create_only,
                                });
                            }
                        }
                        other => {
                            out.push(NestedPayloadItem {
                                value: other.clone(),
                                expr: item_expr.clone(),
                                allow_array: true,
                                wrapper_data_keys: &payload.data,
                                wrapper_or_whole: payload.or_whole,
                                create_only: payload.create_only,
                            });
                        }
                    }
                }
            }
        }
        out
    }
}

impl<'p, 'a> Extractor<'p, 'a> {
    /// `client[model].update(...)` or `client.order[method](...)`.
    pub(super) fn dynamic_model_call(
        &mut self,
        t: &Table,
        call: &'a CallExpression<'a>,
        model: Option<usize>,
    ) -> Value<'a> {
        self.visited.insert((self.file(), call.span.start));
        self.eval_args(&call.arguments);
        let lib = &t.name;
        match model.and_then(|m| self.model_entity[m]) {
            Some(entity) => {
                let name = self.entity_name(entity).to_owned();
                self.havoc(
                    entity,
                    call.span,
                    format!(
                        "a {lib} method chosen at run time on {name}: anything may happen to {name} rows here"
                    ),
                );
            }
            None => self.havoc_all(
                call.span,
                format!(
                    "a {lib} model or method chosen at run time: anything may happen to tracked rows here"
                ),
            ),
        }
        Value::Unknown
    }

    /// `something.order.update(...)` (`model`, when `order` is an accessor)
    /// or `something.$transaction(...)` on a client the extractor lost track
    /// of.
    pub(super) fn lost_call(
        &mut self,
        t: &Table,
        call: &'a CallExpression<'a>,
        model: Option<usize>,
        prop: &str,
    ) -> Option<Value<'a>> {
        if let Some(model) = model
            && t.model.contains_key(prop)
        {
            self.visited.insert((self.file(), call.span.start));
            if let Some(entity) = self.model_entity[model] {
                let name = self.entity_name(entity).to_owned();
                self.havoc(
                    entity,
                    call.span,
                    format!(
                        "looks like a {} call on {name}, but the extractor cannot tell which client runs it: anything may happen to {name} rows here",
                        t.name
                    ),
                );
            }
            self.eval_args(&call.arguments);
            return Some(Value::Unknown);
        }
        if matches!(
            t.client_effect(prop),
            Some(ClientEffect::Transaction | ClientEffect::RawTemplate | ClientEffect::RawText)
        ) {
            self.visited.insert((self.file(), call.span.start));
            self.havoc_all(
                call.span,
                format!(
                    "`{prop}` on a client the extractor cannot identify: anything may happen to tracked rows here"
                ),
            );
            self.eval_args(&call.arguments);
            return Some(Value::Unknown);
        }
        None
    }

    /// A raw statement on the client as a tagged template
    /// (`client.$executeRaw\`...\``), or a fragment tag, bare or as a
    /// member (`sql\`...\``, `<namespace>.sql\`...\``).
    pub(super) fn tagged(
        &mut self,
        t: &Table,
        tag: &'a oxc_ast::ast::Expression<'a>,
        span: Span,
        text: String,
        params: Vec<Value<'a>>,
        dynamic: bool,
    ) -> Option<Value<'a>> {
        let tag = crate::extract::interp::strip_parens(tag);
        let fragment_tag = |name: &str| t.namespace.fragment_tags.iter().any(|f| f == name);
        if let Some(member) = tag.as_member_expression()
            && let Some(prop) = crate::extract::interp::prop_name(member)
        {
            if t.client_effect(prop) == Some(ClientEffect::RawTemplate) {
                let is_query = prop.contains("query") || prop.contains("Query");
                let object = self.eval(member.object());
                let result = match object {
                    Value::Db(_) if dynamic => {
                        self.havoc_all(
                            span,
                            "raw SQL assembled from fragments at run time: anything may happen to tracked rows here",
                        );
                        Value::Unknown
                    }
                    Value::Db(h) => {
                        let h = self.here(h);
                        self.raw_sql(span, h, &text, &params, is_query)
                    }
                    _ => {
                        self.havoc_all(
                            span,
                            "raw SQL on a client the extractor cannot identify: anything may happen to tracked rows here",
                        );
                        Value::Unknown
                    }
                };
                self.visited.insert((self.file(), span.start));
                return Some(result);
            }
            if fragment_tag(prop) {
                return Some(Value::Sql(Rc::new(crate::extract::value::Sql {
                    text,
                    params,
                    dynamic,
                })));
            }
        }
        if let oxc_ast::ast::Expression::Identifier(id) = tag
            && fragment_tag(&id.name)
        {
            return Some(Value::Sql(Rc::new(crate::extract::value::Sql {
                text,
                params,
                dynamic,
            })));
        }
        None
    }
}

/// Whether the rows a read returns carry `field`. When unsure, no: then
/// tests on it are opaque, which only adds behaviours.
fn selects(t: &Table, arg: &Value<'_>, field: &str) -> bool {
    let opts = match arg {
        Value::Undefined => return true,
        Value::Object(o) if !o.opaque => o,
        // Arguments the extractor cannot see into may leave it out.
        _ => return false,
    };
    match (opts.get(&t.args.select), opts.get(&t.args.omit)) {
        (Value::Undefined, Value::Undefined) => true,
        (Value::Undefined, Value::Object(omit)) if !omit.opaque => {
            matches!(omit.get(field), Value::Undefined | Value::Bool(false))
        }
        (Value::Object(select), Value::Undefined) if !select.opaque => {
            matches!(select.get(field), Value::Bool(true))
        }
        _ => false,
    }
}

/// What a value written into a time field is: the clock, no instant, or
/// anything else.
fn time_val(t: &Table, v: &Value<'_>) -> IVal {
    match v {
        Value::Null => IVal::Null,
        // A clock read: whenever it was taken, the stamp is at most as
        // old as the write, and the model lets time pass from there.
        Value::Time(c) if c.now == 1 && c.stamp.is_none() && c.k == 0 && !c.lost => IVal::Now,
        Value::Object(o) if !o.opaque && o.props.len() == 1 && o.props[0].0 == t.write.set => {
            time_val(t, &o.props[0].1)
        }
        _ => IVal::Unknown,
    }
}

/// A read with no `select` or `omit`: its rows carry every field.
fn whole_row(t: &Table, arg: &Value<'_>) -> bool {
    match arg {
        Value::Undefined => true,
        Value::Object(o) if !o.opaque => {
            matches!(o.get(&t.args.select), Value::Undefined)
                && matches!(o.get(&t.args.omit), Value::Undefined)
        }
        _ => false,
    }
}

/// A call's argument with every `Missing` value as `undefined`: the library
/// omits a field set to `undefined`, and rejects one set to a function or
/// object, which fails the statement (a failure the model already has).
fn omit_missing<'a>(v: &Value<'a>) -> Value<'a> {
    fn has_missing(v: &Value<'_>) -> bool {
        match v {
            Value::Missing => true,
            Value::Object(o) => o.props.iter().any(|(_, v)| has_missing(v)),
            Value::Array(items) => items.iter().any(has_missing),
            _ => false,
        }
    }
    if !has_missing(v) {
        return v.clone();
    }
    match v {
        Value::Missing => Value::Undefined,
        Value::Object(o) => Value::Object(Rc::new(crate::extract::value::Obj {
            props: o
                .props
                .iter()
                .map(|(k, v)| (k.clone(), omit_missing(v)))
                .collect(),
            opaque: o.opaque,
            absent: o.absent.clone(),
        })),
        Value::Array(items) => Value::Array(Rc::new(items.iter().map(omit_missing).collect())),
        other => other.clone(),
    }
}

/// Whether the call's `data` surely sets a column: an inline object with a
/// property whose value cannot be `undefined` (a literal, `new X()` or a
/// template). The library sends no `UPDATE`, and takes no lock, when every
/// value it is given is `undefined` or there is none; an object value may be an
/// operator on `undefined` (`{ set: undefined }`) or a nested write that
/// leaves this row alone (`tags: { connect }`).
fn data_surely_sets(t: &Table, call: &CallExpression<'_>) -> bool {
    use oxc_ast::ast::{Expression, ObjectPropertyKind, PropertyKey};
    let defined = |e: &Expression<'_>| {
        matches!(
            e,
            Expression::StringLiteral(_)
                | Expression::NumericLiteral(_)
                | Expression::BooleanLiteral(_)
                | Expression::NullLiteral(_)
                | Expression::TemplateLiteral(_)
                | Expression::NewExpression(_)
        )
    };
    let Some(Argument::ObjectExpression(arg)) = call.arguments.first() else {
        return false;
    };
    arg.properties.iter().any(|p| match p {
        ObjectPropertyKind::ObjectProperty(p)
            if matches!(&p.key, PropertyKey::StaticIdentifier(k) if k.name.as_str() == t.args.data) =>
        {
            match &p.value {
                Expression::ObjectExpression(data) => data.properties.iter().any(|d| match d {
                    ObjectPropertyKind::ObjectProperty(d) => !d.shorthand && defined(&d.value),
                    _ => false,
                }),
                _ => false,
            }
        }
        _ => false,
    })
}

/// The rows of a `createMany`'s `data` when the code writes each out: an
/// array of objects (or one object). Each is read as a `create`'s `data`
/// (a field a spread may override is a value nobody knows). `None` for
/// anything else.
fn literal_rows<'a>(data: &Value<'a>) -> Option<Vec<Value<'a>>> {
    let rows = match data {
        Value::Array(items) => items.as_ref().clone(),
        Value::Object(_) => vec![data.clone()],
        _ => return None,
    };
    rows.iter()
        .all(|r| matches!(r, Value::Object(_)))
        .then_some(rows)
}

/// What `skipDuplicates` asks for, when the extractor can tell.
fn on_conflict(skip: &Value<'_>) -> Option<OnConflict> {
    match skip {
        Value::Bool(true) => Some(OnConflict::Skip),
        Value::Bool(false) | Value::Undefined => Some(OnConflict::Throw),
        _ => None,
    }
}

fn is_required_scalar_ts_type(ty: &oxc_ast::ast::TSType<'_>) -> bool {
    matches!(
        ty,
        oxc_ast::ast::TSType::TSStringKeyword(_)
            | oxc_ast::ast::TSType::TSNumberKeyword(_)
            | oxc_ast::ast::TSType::TSBigIntKeyword(_)
    )
}

fn collect_cond_obj_leaves<'a>(
    cond: &crate::extract::value::CondObj<'a>,
    out: &mut Vec<crate::extract::value::CondLeaf<'a>>,
) {
    match cond {
        crate::extract::value::CondObj::Leaf(leaf) => out.push(leaf.clone()),
        crate::extract::value::CondObj::Branch {
            then, otherwise, ..
        } => {
            collect_cond_obj_leaves(then, out);
            collect_cond_obj_leaves(otherwise, out);
        }
    }
}

fn is_undefined_or_null_expr(e: &oxc_ast::ast::Expression<'_>) -> bool {
    match strip_parens(e) {
        oxc_ast::ast::Expression::NullLiteral(_) => true,
        oxc_ast::ast::Expression::Identifier(id) => id.name == "undefined",
        _ => false,
    }
}

fn is_closed_relation_input_expr(e: &oxc_ast::ast::Expression<'_>) -> bool {
    match strip_parens(e) {
        oxc_ast::ast::Expression::NullLiteral(_) => true,
        oxc_ast::ast::Expression::Identifier(id) => id.name == "undefined",
        oxc_ast::ast::Expression::ConditionalExpression(c) => {
            is_closed_relation_input_expr(&c.consequent)
                && is_closed_relation_input_expr(&c.alternate)
        }
        oxc_ast::ast::Expression::ObjectExpression(obj) => obj.properties.iter().all(|p| {
            matches!(p, ObjectPropertyKind::ObjectProperty(prop) if key_name(&prop.key).is_some())
        }),
        _ => false,
    }
}
