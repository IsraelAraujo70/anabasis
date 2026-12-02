//! Prisma calls: model delegates (`prisma.order.update(...)`) and the client's
//! own methods (`$transaction`, raw SQL). The call layer of the Prisma
//! data-access adapter: it walks the interpreter's values and emits the
//! generic operations through it. Only [`super::Prisma`], the adapter's
//! [`DataAccess`](crate::adapter::DataAccess) implementation, calls it.

use std::collections::BTreeSet;
use std::rc::Rc;

use oxc_ast::ast::{Argument, CallExpression};
use oxc_span::Span;

use crate::adapter;
use crate::extract::interp::lower_first;
use crate::extract::ops::{BindId, Filter, ICond, IOp, IRelated, IRow, IUpdate, IVal, Name};
use crate::extract::value::{Handle, Obj, RowVal, Value, name_of};
use crate::extract::{BindKind, Extractor};
use crate::ir::{CmpOp, CreateStatus, Isolation, OnConflict, OnNoMatch, To, Where};

/// Methods of a model delegate.
pub(super) const MODEL_METHODS: [&str; 17] = [
    "findUnique",
    "findUniqueOrThrow",
    "findFirst",
    "findFirstOrThrow",
    "findMany",
    "create",
    "createMany",
    "createManyAndReturn",
    "update",
    "updateMany",
    "updateManyAndReturn",
    "upsert",
    "delete",
    "deleteMany",
    "count",
    "aggregate",
    "groupBy",
];

/// Model methods that can change a status or create a row.
pub(super) const WRITE_METHODS: [&str; 9] = [
    "create",
    "createMany",
    "createManyAndReturn",
    "update",
    "updateMany",
    "updateManyAndReturn",
    "upsert",
    "delete",
    "deleteMany",
];

/// Client methods that run statements.
pub(super) const CLIENT_DB_METHODS: [&str; 5] = [
    "$transaction",
    "$executeRaw",
    "$queryRaw",
    "$executeRawUnsafe",
    "$queryRawUnsafe",
];

impl<'p, 'a> Extractor<'p, 'a> {
    /// `prisma.$transaction(...)`, raw SQL and the rest of the client's methods.
    pub(super) fn client_call(
        &mut self,
        call: &'a CallExpression<'a>,
        h: Handle,
        method: &str,
    ) -> Value<'a> {
        match method {
            "$transaction" => self.transaction(call, h),
            "$executeRaw" | "$queryRaw" => {
                self.visited.insert((self.file(), call.span.start));
                let args = self.eval_args(&call.arguments);
                match args.first() {
                    Some(Value::Sql(sql)) if !sql.dynamic => {
                        let sql = sql.clone();
                        self.raw_sql(call.span, h, &sql.text, &sql.params);
                    }
                    _ => self.havoc_all(
                        call.span,
                        "raw SQL the extractor cannot read: anything may happen to tracked rows here",
                    ),
                }
                Value::Unknown
            }
            "$executeRawUnsafe" | "$queryRawUnsafe" => {
                self.visited.insert((self.file(), call.span.start));
                let args = self.eval_args(&call.arguments);
                match args.split_first() {
                    Some((Value::Str(text), params)) => {
                        let text = text.clone();
                        self.raw_sql(call.span, h, &text, params);
                    }
                    _ => self.havoc_all(
                        call.span,
                        "raw SQL built at run time: anything may happen to tracked rows here",
                    ),
                }
                Value::Unknown
            }
            "$extends" => {
                self.eval_args(&call.arguments);
                self.uncover(
                    call.span,
                    "a Prisma client extension: queries through it are modeled as plain queries, without the extension's hooks",
                );
                Value::Db(h)
            }
            "$connect" | "$disconnect" | "$on" => Value::Unknown,
            other if other.starts_with('$') => {
                self.eval_args(&call.arguments);
                self.havoc_all(
                    call.span,
                    format!("the Prisma client method `{other}` is not modeled: anything may happen to tracked rows here"),
                );
                Value::Unknown
            }
            _ => self.unknown_call(call, None),
        }
    }

    fn transaction(&mut self, call: &'a CallExpression<'a>, h: Handle) -> Value<'a> {
        let site = self.site(call.span);
        if let Some(Argument::ArrayExpression(_)) = call.arguments.first() {
            self.eval_args(&call.arguments);
            self.havoc_all(
                call.span,
                "a batch `$transaction([...])` is not modeled: anything may happen to tracked rows here",
            );
            return Value::Unknown;
        }
        let args = self.eval_args(&call.arguments);
        let db = self.p.database;
        let isolation = match args.get(1) {
            None | Some(Value::Undefined) => db.default_isolation(),
            Some(Value::Object(opts)) => match opts.get("isolationLevel") {
                Value::Undefined => db.default_isolation(),
                Value::Str(level) => db.provided_isolation(adapter::prisma::isolation(&level)),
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
                "a `$transaction` started inside another transaction runs on its own connection and commits on its own: not modeled, anything may happen to tracked rows here",
            );
            return Value::Unknown;
        }
        if h != Handle::Client {
            self.havoc_all(
                call.span,
                "`$transaction` on a transaction client: anything may happen to tracked rows here",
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
                    "a `$transaction` callback the extractor cannot follow: anything may happen to tracked rows here",
                );
                Value::Unknown
            }
        }
    }

    /// `prisma.<model>.<method>(args)`.
    pub(super) fn prisma_call(
        &mut self,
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

        let Some(entity) = self.model_entity[model] else {
            // An untracked model: only writes nested into tracked ones matter,
            // and an insert that skips a duplicate key (an idempotency marker).
            if method == "createMany"
                && let Some(op) = self.claim(model, &get("data"), &get("skipDuplicates"), span)
            {
                let IOp::Claim { bind, .. } = &op else {
                    unreachable!("claim makes a claim")
                };
                let bind = *bind;
                self.emit(op);
                return Value::WriteResult(bind);
            }
            if !matches!(
                method,
                "findUnique"
                    | "findUniqueOrThrow"
                    | "findFirst"
                    | "findFirstOrThrow"
                    | "findMany"
                    | "count"
                    | "aggregate"
                    | "groupBy"
            ) {
                let at = self.loc(span);
                let name = self.p.schema.models[model].name.clone();
                self.untracked_writes.push((name, at));
                // `ON UPDATE CASCADE` carries a new value of a referenced
                // column into every child's foreign key.
                let data = match method {
                    "update" | "updateMany" | "updateManyAndReturn" => Some(get("data")),
                    "upsert" => Some(get("update")),
                    _ => None,
                };
                if let Some(data) = data {
                    self.parent_rekeyed(model, Some(&data));
                }
            }
            for key in ["data", "create", "update"] {
                self.nested_writes(span, model, &get(key));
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
        self.lookups_by_set_later(entity, method, &get("where"));
        match method {
            "findUnique" | "findUniqueOrThrow" | "findFirst" | "findFirstOrThrow" => {
                let (row, filter) = self.analyze_where(entity, &get("where"));
                let mut matches = self.num_filter(entity, &get("where"));
                matches.extend(self.rel_filter(entity, &get("where")));
                // Only a read of no unique field can find one row among
                // several: then whether it finds one matters.
                // `skip`, `cursor`, `take` and anything unknown may make it
                // return nothing although a row matches.
                let plain = match &arg {
                    Value::Object(o) if !o.opaque => o.props.iter().all(|(k, _)| {
                        matches!(
                            k.as_str(),
                            "where" | "select" | "include" | "omit" | "orderBy"
                        )
                    }),
                    _ => false,
                };
                let exact = row == IRow::All
                    && plain
                    && !self.ents[entity].rels.is_empty()
                    && self.where_exact(entity, &get("where"), &matches);
                let (has_status, nums) = self.selected(entity, &arg);
                let base = self
                    .pending_name
                    .take()
                    .unwrap_or_else(|| lower_first(&name));
                let bind = self.new_bind(BindKind::Read, Some(entity), Some(base), None);
                self.binds[bind].whole_row = whole_row(&arg);
                // Only a read that throws when it finds nothing: a missing
                // row's foreign key is null, and a lock by it locks nothing.
                self.binds[bind].row = method.ends_with("OrThrow").then(|| row.clone());
                let on_no_match = if method.ends_with("OrThrow") {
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
                }))
            }
            "findMany" => {
                let (_, filter) = self.analyze_where(entity, &get("where"));
                let mut matches = self.num_filter(entity, &get("where"));
                matches.extend(self.rel_filter(entity, &get("where")));
                // `skip`, `cursor`, `take`, `distinct` and anything unknown
                // may leave out a row that matches.
                let plain = match &arg {
                    Value::Object(o) if !o.opaque => o.props.iter().all(|(k, _)| {
                        matches!(
                            k.as_str(),
                            "where" | "select" | "include" | "omit" | "orderBy"
                        )
                    }),
                    Value::Undefined => true,
                    _ => false,
                };
                let exact = plain
                    && !self.ents[entity].rels.is_empty()
                    && self.where_exact(entity, &get("where"), &matches);
                let (has_status, nums) = self.selected(entity, &arg);
                let base = self
                    .pending_name
                    .take()
                    .unwrap_or_else(|| lower_first(&name));
                let bind = self.new_bind(BindKind::ReadMany, Some(entity), Some(base), None);
                self.binds[bind].whole_row = whole_row(&arg);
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
            "count" | "aggregate" => self.count_rows(entity, method, &arg, site),
            "groupBy" => Value::Unknown,
            "create" => {
                self.create_row(entity, model, &get("data"), OnConflict::Throw, span, site);
                Value::Unknown
            }
            // Rows written out in the call: one create each, in order (Prisma
            // inserts them in one statement; no other run sees part of it,
            // and a row whose key is taken fails it whole unless skipped).
            "createMany" => {
                match (literal_rows(&get("data")), on_conflict(&get("skipDuplicates"))) {
                    (Some(rows), Some(on_conflict)) => {
                        for data in rows {
                            self.create_row(entity, model, &data, on_conflict, span, site.clone());
                        }
                    }
                    _ => self.havoc(
                        entity,
                        span,
                        format!("`createMany` on {name} is not modeled: anything may happen to {name} rows here"),
                    ),
                }
                Value::Unknown
            }
            "update" | "updateMany" | "updateManyAndReturn" => {
                let (row, filter) = self.analyze_where(entity, &get("where"));
                let same_as = self.compare_and_set(entity, &filter, &get("where"));
                let matches = self.num_filter(entity, &get("where"));
                let related = self.related_filters(entity, &get("where"));
                let data = get("data");
                self.nested_writes(span, model, &data);
                self.note_moved_keys(entity, &data);
                let to = self.data_status(entity, &data, span);
                let mut set = self.data_nums(entity, &data, span);
                set.extend(self.data_rels(entity, &data, span));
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
                        && self.where_only_names_row(&get("where"))
                        && data_surely_sets(call)
                    {
                        self.emit(IOp::LockRow {
                            entity,
                            row,
                            throws: method == "update",
                            site,
                        });
                    }
                    return Value::Unknown;
                }
                if to.is_some() || !set.is_empty() {
                    self.want_filter_fields(entity, &get("where"));
                }
                let filter = if same_as.is_some() {
                    Where::Any
                } else {
                    filter
                };
                let base = self.pending_name.take().unwrap_or_else(|| "result".into());
                let bind = self.new_bind(BindKind::Write, Some(entity), Some(base), None);
                let on_no_match = if method == "update" {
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
                Value::WriteResult(bind)
            }
            "upsert" => {
                let (row, filter) = self.analyze_where(entity, &get("where"));
                let matches = self.num_filter(entity, &get("where"));
                let create = get("create");
                let update = get("update");
                self.created_with(entity, &create);
                self.nested_writes(span, model, &create);
                self.nested_writes(span, model, &update);
                self.note_moved_keys(entity, &update);
                let status = match self.data_status(entity, &create, span) {
                    None => CreateStatus::Default,
                    Some(To::State(s)) => CreateStatus::State(s),
                    Some(To::Unknown) => CreateStatus::Unknown,
                };
                let mut set = self.create_nums(entity, &create, span);
                set.extend(self.create_rels(entity, &create, span));
                let tags = self.create_tags(entity, &create);
                let create_op = IOp::Create {
                    entity,
                    status,
                    set,
                    tags,
                    // A row its `where` finds is updated, not created: on its
                    // own key the create part never fails, it is skipped.
                    on_conflict: OnConflict::Skip,
                    site: site.clone(),
                };
                let to = self.data_status(entity, &update, span);
                let mut set = self.data_nums(entity, &update, span);
                if to.is_some() || !set.is_empty() {
                    self.want_filter_fields(entity, &get("where"));
                }
                set.extend(self.data_rels(entity, &update, span));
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
            "delete" | "deleteMany" => {
                self.havoc(
                    entity,
                    span,
                    format!("deleting {name} rows is not modeled: anything may happen to {name} rows here"),
                );
                Value::Unknown
            }
            other => {
                self.havoc(
                    entity,
                    span,
                    format!("`{other}` on {name} is not modeled: anything may happen to {name} rows here"),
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
        entity: usize,
        method: &str,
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
            match (method, key.as_str()) {
                (_, "where") => {}
                ("aggregate", "_sum") => {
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
        if method == "aggregate" && sum.is_none() {
            return Value::Unknown;
        }
        let w = opts.get("where");
        let (_, filter) = self.analyze_where(entity, &w);
        let mut matches = self.num_filter(entity, &w);
        matches.extend(self.rel_filter(entity, &w));
        if !self.where_exact(entity, &w, &matches) {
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
                let total = Value::Name(Name::bind(bind).child("_sum").child(&field));
                Value::Object(Rc::new(Obj {
                    props: vec![(
                        "_sum".into(),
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

    /// One row created with `data`, as `create` or an element of `createMany`.
    fn create_row(
        &mut self,
        entity: usize,
        model: usize,
        data: &Value<'a>,
        on_conflict: OnConflict,
        span: Span,
        site: crate::extract::ops::Site,
    ) {
        self.created_with(entity, data);
        self.nested_writes(span, model, data);
        let status = match self.data_status(entity, data, span) {
            None => CreateStatus::Default,
            Some(To::State(s)) => CreateStatus::State(s),
            Some(To::Unknown) => CreateStatus::Unknown,
        };
        let mut set = self.create_nums(entity, data, span);
        set.extend(self.create_rels(entity, data, span));
        let tags = self.create_tags(entity, data);
        self.emit(IOp::Create {
            entity,
            status,
            set,
            tags,
            on_conflict,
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
    fn analyze_where(&self, entity: usize, w: &Value<'a>) -> (IRow, Where) {
        let Value::Object(obj) = w else {
            return (IRow::All, Where::Any);
        };
        let model = &self.p.schema.models[self.ents[entity].model];
        let mut row = IRow::All;
        for field in model.unique_fields() {
            let value = match obj.get(&field.name) {
                Value::Object(inner) if inner.has("equals") => inner.get("equals"),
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
        let (filter, _) = self.status_filter(entity, obj);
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
    fn num_filter(&self, entity: usize, w: &Value<'a>) -> Vec<(String, CmpOp, IVal)> {
        let mut out = Vec::new();
        if let Value::Object(obj) = w {
            self.num_filter_in(entity, obj, &mut out);
        }
        out
    }

    /// A write of a promised entity that changes the status or a tracked
    /// field: the `Int` fields its `where` tests that are not tracked yet
    /// (top level and `AND`, as `num_filter` reads them) decide what the
    /// promise sees, so the next extraction tracks them.
    fn want_filter_fields(&mut self, entity: usize, w: &Value<'a>) {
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
            match obj.get("AND") {
                Value::Array(items) => stack.extend(items.iter().cloned()),
                other => stack.push(other),
            }
        }
        if !found.is_empty() {
            let name = self.ents[entity].name.clone();
            self.wanted.entry(name).or_default().extend(found);
        }
    }

    fn num_filter_in(&self, entity: usize, obj: &Obj<'a>, out: &mut Vec<(String, CmpOp, IVal)>) {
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
                            "equals" => CmpOp::Eq,
                            "not" => CmpOp::Ne,
                            "lt" => CmpOp::Lt,
                            "lte" => CmpOp::Le,
                            "gt" => CmpOp::Gt,
                            "gte" => CmpOp::Ge,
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
        match obj.get("AND") {
            Value::Object(inner) => self.num_filter_in(entity, &inner, out),
            Value::Array(items) => {
                for item in items.iter() {
                    if let Value::Object(inner) = item {
                        self.num_filter_in(entity, inner, out);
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
    pub(crate) fn related_filters(&self, entity: usize, w: &Value<'a>) -> Vec<IRelated> {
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
                Value::Object(o) if !o.opaque && o.props.len() == 1 && o.has("is") => o.get("is"),
                Value::Object(o) if !o.opaque && !o.has("is") && !o.has("isNot") => {
                    Value::Object(o)
                }
                _ => continue,
            };
            let (_, filter) = self.analyze_where(other, &inner);
            let matches = self.num_filter(other, &inner);
            if filter == Where::Any && matches.is_empty() {
                continue;
            }
            let named = match obj.get(&fk.name) {
                Value::Object(o) if !o.opaque && o.props.len() == 1 => o.get("equals"),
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
    pub(crate) fn rel_filter(&self, entity: usize, w: &Value<'a>) -> Vec<(String, CmpOp, IVal)> {
        let mut out = Vec::new();
        let Value::Object(obj) = w else {
            return out;
        };
        for (field, _) in &self.ents[entity].rels {
            let value = match obj.get(field) {
                Value::Object(inner) if !inner.opaque && inner.props.len() == 1 => {
                    inner.get("equals")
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
    fn where_exact(&self, entity: usize, w: &Value<'a>, matches: &[(String, CmpOp, IVal)]) -> bool {
        let Value::Object(obj) = w else {
            return matches!(w, Value::Undefined);
        };
        if obj.opaque {
            return false;
        }
        let ent = &self.ents[entity];
        obj.props.iter().all(|(key, value)| {
            if ent.status_field.as_deref() == Some(key.as_str()) {
                return self.status_atom(entity, value).1;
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
    fn rel_data(&self, entity: usize, field: &str, data: &Value<'a>) -> Option<IVal> {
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
                    let id = match r.get("connect") {
                        Value::Object(c)
                            if !c.opaque && c.props.len() == 1 && c.props[0].0 == "id" =>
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
                Some(self.rel_val(&inner.get("set")).unwrap_or(IVal::Unknown))
            }
            other => Some(self.rel_val(&other).unwrap_or(IVal::Unknown)),
        }
    }

    /// The value a create gives each relation: what `data` says.
    fn create_rels(&mut self, entity: usize, data: &Value<'a>, span: Span) -> Vec<(String, IVal)> {
        let mut out = Vec::new();
        for (field, _) in self.ents[entity].rels.clone() {
            let val = self.rel_data(entity, &field, data).unwrap_or(IVal::Unknown);
            if val == IVal::Unknown {
                self.uncover_value(entity, &field, span);
            }
            out.push((field, val));
        }
        out
    }

    /// What a write's `data` sets each relation it touches to.
    fn data_rels(&mut self, entity: usize, data: &Value<'a>, span: Span) -> Vec<(String, IUpdate)> {
        let mut out = Vec::new();
        for (field, _) in self.ents[entity].rels.clone() {
            let Some(val) = self.rel_data(entity, &field, data) else {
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
    fn status_filter(&self, entity: usize, obj: &Obj<'a>) -> (Filter, bool) {
        let field = self.ents[entity]
            .status_field
            .as_deref()
            .expect("a status filter of an entity with a status");
        let (mut filter, mut exact) = self.status_atom(entity, &obj.get(field));
        if obj.opaque {
            exact = false;
        }
        let and = |filter: &mut Filter, exact: &mut bool, (f, e): (Filter, bool)| {
            *filter = std::mem::replace(filter, Filter::Any).and(f);
            *exact &= e;
        };
        match obj.get("AND") {
            Value::Object(inner) => {
                and(&mut filter, &mut exact, self.status_filter(entity, &inner))
            }
            Value::Array(items) => {
                for item in items.iter() {
                    match item {
                        Value::Object(inner) => {
                            and(&mut filter, &mut exact, self.status_filter(entity, inner))
                        }
                        _ => exact = false,
                    }
                }
            }
            Value::Undefined => {}
            _ => exact = false,
        }
        match obj.get("OR") {
            Value::Array(items) => {
                let mut any = None::<Filter>;
                let mut all_exact = true;
                for item in items.iter() {
                    let (f, e) = match item {
                        Value::Object(inner) => self.status_filter(entity, inner),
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
        match obj.get("NOT") {
            // Negates only an exact filter on the status alone.
            Value::Object(inner)
                if !inner.opaque && inner.props.iter().all(|(k, _)| k == field) =>
            {
                let (f, e) = self.status_filter(entity, &inner);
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
    fn status_atom(&self, entity: usize, v: &Value<'a>) -> (Filter, bool) {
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
                        ("equals", v) => self.status_atom(entity, v),
                        ("in", Value::Array(items)) => match set(items) {
                            Some(s) => (Filter::In(s), true),
                            None => (Filter::Any, false),
                        },
                        ("notIn", Value::Array(items)) => match set(items) {
                            Some(s) => (Filter::NotIn(s), true),
                            None => (Filter::Any, false),
                        },
                        ("not", Value::Str(s)) => (Filter::NotIn([s.clone()].into()), true),
                        ("not", inner @ Value::Object(_)) => {
                            match self.status_atom(entity, inner) {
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
    fn selected(&self, entity: usize, arg: &Value<'a>) -> (bool, Rc<BTreeSet<String>>) {
        let ent = &self.ents[entity];
        let status = ent
            .status_field
            .as_deref()
            .is_some_and(|f| self.selects(arg, f));
        let nums = ent
            .nums
            .iter()
            .chain(&ent.times)
            .filter(|f| self.selects(arg, f))
            .cloned()
            .collect();
        (status, Rc::new(nums))
    }

    /// Whether the rows a read returns carry `field`. When unsure, no: then
    /// tests on it are opaque, which only adds behaviours.
    fn selects(&self, arg: &Value<'a>, field: &str) -> bool {
        let opts = match arg {
            Value::Undefined => return true,
            Value::Object(o) if !o.opaque => o,
            // Arguments the extractor cannot see into may leave it out.
            _ => return false,
        };
        match (opts.get("select"), opts.get("omit")) {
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

    /// The value a create gives each tracked numeric field: what `data`
    /// says, else the schema's `@default`.
    fn create_nums(&mut self, entity: usize, data: &Value<'a>, span: Span) -> Vec<(String, IVal)> {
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
                    // A missing required value makes Prisma refuse the create:
                    // any value covers it.
                    match model.field(&field).and_then(|f| f.default.as_deref()) {
                        Some(d) => match self.ents[entity].enums.get(&field) {
                            Some(values) if values.iter().any(|v| v == d.trim()) => {
                                IVal::Label(d.trim().to_owned())
                            }
                            Some(_) => IVal::Unknown,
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
                    .field_val(entity, &field, &other)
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
                other => self.time_val(&other),
            };
            if val == IVal::Unknown {
                self.uncover_time(entity, &field, span);
            }
            out.push((field, val));
        }
        out
    }

    /// What a value written into a time field is: the clock, no instant, or
    /// anything else.
    fn time_val(&self, v: &Value<'a>) -> IVal {
        match v {
            Value::Null => IVal::Null,
            // A clock read: whenever it was taken, the stamp is at most as
            // old as the write, and the model lets time pass from there.
            Value::Time(t) if t.now == 1 && t.stamp.is_none() && t.k == 0 && !t.lost => IVal::Now,
            Value::Object(o) if !o.opaque && o.props.len() == 1 && o.props[0].0 == "set" => {
                self.time_val(&o.props[0].1)
            }
            _ => IVal::Unknown,
        }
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
    fn data_nums(&mut self, entity: usize, data: &Value<'a>, span: Span) -> Vec<(String, IUpdate)> {
        let mut out = Vec::new();
        for field in self.ents[entity].nums.clone() {
            let update = match data {
                Value::Undefined => continue,
                Value::Object(o) => match o.get(&field) {
                    Value::Undefined => continue,
                    Value::Object(inner) if !inner.opaque && inner.props.len() == 1 => {
                        let (key, v) = &inner.props[0];
                        let val = match key.as_str() {
                            "set" => self.field_val(entity, &field, v),
                            _ if self.ents[entity].enums.contains_key(&field) => None,
                            _ => self.field_val(entity, &field, v),
                        }
                        .unwrap_or(IVal::Unknown);
                        match (key.as_str(), val) {
                            (_, IVal::Unknown) => IUpdate::Set(IVal::Unknown),
                            ("set", val) => IUpdate::Set(val),
                            ("increment", val) => IUpdate::Add(val),
                            ("decrement", val) => IUpdate::Sub(val),
                            _ => IUpdate::Set(IVal::Unknown),
                        }
                    }
                    other => IUpdate::Set(
                        self.field_val(entity, &field, &other)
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
                    other => self.time_val(&other),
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
    /// `Decimal` field also takes a decimal string, as Prisma does).
    pub(crate) fn field_val(&self, entity: usize, field: &str, v: &Value<'a>) -> Option<IVal> {
        match self.ents[entity].enums.get(field) {
            Some(values) => match v {
                Value::Str(s) if values.contains(s) => Some(IVal::Label(s.clone())),
                Value::Name(_) => match self.num_val(v)? {
                    IVal::Name(n) if self.enum_field_of(&n).is_some() => Some(IVal::Name(n)),
                    _ => None,
                },
                _ => None,
            },
            None => match v {
                Value::Str(_) if self.ents[entity].decimals.contains(field) => {
                    self.num_val(&Value::Decimal(std::rc::Rc::new(v.clone())))
                }
                other => self.num_val(other),
            },
        }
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
    fn data_status(&mut self, entity: usize, data: &Value<'a>, span: Span) -> Option<To> {
        let field = self.ents[entity].status_field.clone()?;
        let name = self.entity_name(entity).to_owned();
        let value = match data {
            Value::Object(o) => o.get(&field),
            Value::Undefined => return None,
            _ => {
                self.uncover(
                    span,
                    format!(
                        "`data` the extractor cannot see into: the write may set any {name} status"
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
                        "`data` the extractor cannot see into: the write may set any {name} status"
                    ),
                );
                return Some(To::Unknown);
            }
            Value::Undefined => return None,
            Value::Str(s) => Some(s.clone()),
            Value::Object(o) if !o.opaque && o.props.len() == 1 => {
                o.get("set").as_str().map(str::to_owned)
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
    /// database cascades the new value into the children.
    pub(crate) fn parent_rekeyed(&mut self, model: usize, data: Option<&Value<'a>>) {
        let parent = self.p.schema.models[model].name.clone();
        let mut moved = Vec::new();
        for (entity, ent) in self.ents.iter().enumerate() {
            for (fk, target, refd) in self.p.schema.models[ent.model].relations() {
                if target != parent {
                    continue;
                }
                let touched = match data {
                    Some(Value::Object(o)) if !o.opaque => !matches!(o.get(refd), Value::Undefined),
                    Some(Value::Undefined) => false,
                    _ => true,
                };
                if touched {
                    moved.push((entity, Some(fk.name.clone())));
                }
            }
        }
        self.moved_keys.extend(moved);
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
    /// in it takes the field off the list. Prisma refuses `null` and
    /// `undefined` for a unique field in the methods that take a unique
    /// `where` (`findUnique`, `update`, `upsert`, ...); elsewhere `null` is
    /// `IS NULL` (it finds exactly the rows nothing gave a value yet) and
    /// `undefined` drops the filter, and an input may be either.
    fn lookups_by_set_later(&mut self, entity: usize, method: &str, w: &Value<'a>) {
        if self.ents[entity].set_later.is_empty() {
            return;
        }
        if matches!(
            method,
            "findUnique" | "findUniqueOrThrow" | "update" | "upsert" | "delete"
        ) {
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
                            && !matches!(k.as_str(), "AND" | "OR" | "NOT")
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
        let nested = ["AND", "OR", "NOT"]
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
    fn compare_and_set(&self, entity: usize, filter: &Where, w: &Value<'a>) -> Option<BindId> {
        let field = self.ents[entity].status_field.as_deref()?;
        let Value::Object(obj) = w else {
            return None;
        };
        if obj.opaque || *filter != Where::Any {
            return None;
        }
        let value = match obj.get(field) {
            Value::Object(inner) if !inner.opaque && inner.props.len() == 1 => inner.get("equals"),
            other => other,
        };
        match value {
            Value::Status(bind) if self.binds[bind].entity == Some(entity) => Some(bind),
            _ => None,
        }
    }

    /// Writes into tracked models through relation fields of `model`.
    fn nested_writes(&mut self, span: Span, model: usize, data: &Value<'a>) {
        let mut seen = BTreeSet::new();
        self.nested_writes_in(span, model, data, &mut seen, 0);
    }

    fn nested_writes_in(
        &mut self,
        span: Span,
        model: usize,
        data: &Value<'a>,
        seen: &mut BTreeSet<usize>,
        depth: u32,
    ) {
        if depth > 8 {
            return;
        }
        let schema = &self.p.schema;
        // Each relation field, its model, and whether the foreign key is on
        // this side (`connect` there changes this row, not the other).
        let relations: Vec<(String, usize, bool)> = schema.models[model]
            .fields
            .iter()
            .filter_map(|f| {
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
        let obj = match data {
            // An opaque object that surely lacks some relation field (the
            // rest of a domain object without its relations, #122) writes
            // only through the relation fields it may hold: each is read
            // as a relation input the extractor cannot see into.
            Value::Object(o)
                if !o.opaque || relations.iter().any(|(f, ..)| o.absent.contains(f)) =>
            {
                o.clone()
            }
            Value::Undefined | Value::Null => return,
            _ => {
                // Opaque data may carry nested writes into any related model.
                self.havoc_reachable(span, model, seen, "`data` the extractor cannot see into");
                return;
            }
        };
        for (field, target, owns_key) in relations {
            let nested = match obj.get(&field) {
                Value::Undefined | Value::Null => continue,
                Value::Object(nested) if !nested.opaque => nested,
                _ => {
                    // A relation input the extractor cannot see into.
                    self.havoc_target(span, target, &field, seen);
                    self.havoc_reachable(
                        span,
                        target,
                        seen,
                        &format!("a relation input `{field}` the extractor cannot see into"),
                    );
                    continue;
                }
            };
            let writes = [
                "create",
                "createMany",
                "update",
                "updateMany",
                "upsert",
                "connectOrCreate",
                "delete",
                "deleteMany",
                "set",
            ];
            // From the side without the foreign key, `connect` and
            // `disconnect` change the other rows' foreign keys.
            let moves = !owns_key && (nested.has("connect") || nested.has("disconnect"));
            if moves || writes.iter().any(|w| nested.has(w)) {
                self.havoc_target(span, target, &field, seen);
            }
            // A nested update of a parent may change a column children's
            // foreign keys reference, which cascades into them.
            if ["update", "updateMany", "upsert"]
                .iter()
                .any(|w| nested.has(w))
            {
                self.parent_rekeyed(target, None);
            }
            for payload in nested_payloads(&nested) {
                self.nested_writes_in(span, target, &payload, seen, depth + 1);
            }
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

    fn havoc_reachable(
        &mut self,
        span: Span,
        model: usize,
        seen: &mut BTreeSet<usize>,
        what: &str,
    ) {
        for target in self.reachable_entities(model) {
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

    /// Tracked entities reachable from `model` through relation fields,
    /// `model` itself included when a cycle leads back to it.
    fn reachable_entities(&self, model: usize) -> Vec<usize> {
        let schema = &self.p.schema;
        let mut seen = vec![false; schema.models.len()];
        let mut stack = vec![model];
        let mut out = Vec::new();
        while let Some(m) = stack.pop() {
            for field in &schema.models[m].fields {
                if let Some(target) = schema.models.iter().position(|x| x.name == field.ty)
                    && !seen[target]
                {
                    seen[target] = true;
                    stack.push(target);
                    if let Some(entity) = self.model_entity[target] {
                        out.push(entity);
                    }
                }
            }
        }
        out.sort_unstable();
        out
    }
}

/// The data a nested relation write carries to the related model:
/// `create`, `createMany.data`, `update` (or its `data`), `updateMany.data`,
/// both halves of `upsert`, `connectOrCreate.create`.
fn nested_payloads<'a>(nested: &Obj<'a>) -> Vec<Value<'a>> {
    let each = |v: Value<'a>| -> Vec<Value<'a>> {
        match v {
            Value::Array(items) => items.to_vec(),
            Value::Undefined => Vec::new(),
            other => vec![other],
        }
    };
    let field = |v: &Value<'a>, key: &str| match v {
        Value::Object(o) => o.get(key),
        other => other.clone(),
    };
    let mut out = Vec::new();
    out.extend(each(nested.get("create")));
    for item in each(nested.get("createMany")) {
        out.extend(each(field(&item, "data")));
    }
    for item in each(nested.get("update")) {
        let data = match &item {
            Value::Object(o) if o.has("data") => o.get("data"),
            other => other.clone(),
        };
        out.push(data);
    }
    for item in each(nested.get("updateMany")) {
        out.push(field(&item, "data"));
    }
    for item in each(nested.get("upsert")) {
        out.push(field(&item, "create"));
        out.push(field(&item, "update"));
    }
    for item in each(nested.get("connectOrCreate")) {
        out.push(field(&item, "create"));
    }
    out
}

impl<'p, 'a> Extractor<'p, 'a> {
    /// `prisma[model].update(...)` or `prisma.order[method](...)`.
    pub(super) fn dynamic_prisma_call(
        &mut self,
        call: &'a CallExpression<'a>,
        model: Option<usize>,
    ) -> Value<'a> {
        self.visited.insert((self.file(), call.span.start));
        self.eval_args(&call.arguments);
        match model.and_then(|m| self.model_entity[m]) {
            Some(entity) => {
                let name = self.entity_name(entity).to_owned();
                self.havoc(
                    entity,
                    call.span,
                    format!(
                        "a Prisma method chosen at run time on {name}: anything may happen to {name} rows here"
                    ),
                );
            }
            None => self.havoc_all(
                call.span,
                "a Prisma model or method chosen at run time: anything may happen to tracked rows here",
            ),
        }
        Value::Unknown
    }

    /// `something.order.update(...)` or `something.$transaction(...)` on a
    /// client the extractor lost track of.
    pub(super) fn lost_prisma_call(
        &mut self,
        call: &'a CallExpression<'a>,
        object: &'a oxc_ast::ast::Expression<'a>,
        prop: &str,
    ) -> Option<Value<'a>> {
        let data = &super::access::PRISMA;
        if let Some(model) = object
            .as_member_expression()
            .and_then(crate::extract::interp::prop_name)
            .and_then(|accessor| {
                crate::adapter::DataAccess::model_accessor(data, &self.p.schema, accessor)
            })
            && MODEL_METHODS.contains(&prop)
        {
            self.visited.insert((self.file(), call.span.start));
            if let Some(entity) = self.model_entity[model] {
                let name = self.entity_name(entity).to_owned();
                self.havoc(
                    entity,
                    call.span,
                    format!(
                        "looks like a Prisma call on {name}, but the extractor cannot tell which client runs it: anything may happen to {name} rows here"
                    ),
                );
            }
            self.eval_args(&call.arguments);
            return Some(Value::Unknown);
        }
        if prop.starts_with('$') && CLIENT_DB_METHODS.contains(&prop) {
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

    /// `prisma.$executeRaw\`...\``, `prisma.$queryRaw\`...\``, and the
    /// `Prisma.sql` / `sql` fragment tags.
    pub(super) fn prisma_tagged(
        &mut self,
        tag: &'a oxc_ast::ast::Expression<'a>,
        span: Span,
        text: String,
        params: Vec<Value<'a>>,
        dynamic: bool,
    ) -> Option<Value<'a>> {
        let tag = crate::extract::interp::strip_parens(tag);
        if let Some(member) = tag.as_member_expression()
            && let Some(prop) = crate::extract::interp::prop_name(member)
        {
            if prop == "$executeRaw" || prop == "$queryRaw" {
                let object = self.eval(member.object());
                match object {
                    Value::Db(_) if dynamic => self.havoc_all(
                        span,
                        "raw SQL assembled from fragments at run time: anything may happen to tracked rows here",
                    ),
                    Value::Db(h) => {
                        let h = self.here(h);
                        self.raw_sql(span, h, &text, &params)
                    }
                    _ => self.havoc_all(
                        span,
                        "raw SQL on a client the extractor cannot identify: anything may happen to tracked rows here",
                    ),
                }
                self.visited.insert((self.file(), span.start));
                return Some(Value::Unknown);
            }
            if prop == "sql" {
                return Some(Value::Sql(Rc::new(crate::extract::value::Sql {
                    text,
                    params,
                    dynamic,
                })));
            }
        }
        if let oxc_ast::ast::Expression::Identifier(id) = tag
            && id.name == "sql"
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

/// A read with no `select` or `omit`: its rows carry every field.
fn whole_row(arg: &Value<'_>) -> bool {
    match arg {
        Value::Undefined => true,
        Value::Object(o) if !o.opaque => {
            matches!(o.get("select"), Value::Undefined) && matches!(o.get("omit"), Value::Undefined)
        }
        _ => false,
    }
}

/// A Prisma argument with every `Missing` value as `undefined`: Prisma omits
/// a field set to `undefined`, and rejects one set to a function or object,
/// which fails the statement (a failure the model already has).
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
/// template). Prisma sends no `UPDATE`, and takes no lock, when every value
/// it is given is `undefined` or there is none; an object value may be an
/// operator on `undefined` (`{ set: undefined }`) or a nested write that
/// leaves this row alone (`tags: { connect }`).
fn data_surely_sets(call: &CallExpression<'_>) -> bool {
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
            if matches!(&p.key, PropertyKey::StaticIdentifier(k) if k.name == "data") =>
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
