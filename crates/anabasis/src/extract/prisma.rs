//! Prisma calls: model delegates (`prisma.order.update(...)`) and the client's
//! own methods (`$transaction`, raw SQL). This is the call layer of the
//! Prisma data-access adapter (`crate::adapter::prisma` holds the rest): it
//! lives in the extractor because it walks the interpreter's values.

use std::collections::BTreeSet;
use std::rc::Rc;

use oxc_ast::ast::{Argument, CallExpression};
use oxc_span::Span;

use super::ops::{IOp, IRow, IUpdate, IVal, Name};
use super::value::{Handle, Obj, RowVal, Value};
use super::{BindKind, Extractor};
use crate::adapter;
use crate::ir::{CmpOp, CreateStatus, Isolation, OnNoMatch, To, Where};

/// Methods of a model delegate.
pub(crate) const MODEL_METHODS: [&str; 17] = [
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
pub(crate) const WRITE_METHODS: [&str; 9] = [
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
pub(crate) const CLIENT_DB_METHODS: [&str; 5] = [
    "$transaction",
    "$executeRaw",
    "$queryRaw",
    "$executeRawUnsafe",
    "$queryRawUnsafe",
];

/// A status filter while it is being built.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Filter {
    Any,
    In(BTreeSet<String>),
    NotIn(BTreeSet<String>),
}

impl Filter {
    pub fn and(self, other: Filter) -> Filter {
        match (self, other) {
            (Filter::Any, f) | (f, Filter::Any) => f,
            (Filter::In(a), Filter::In(b)) => Filter::In(&a & &b),
            (Filter::NotIn(a), Filter::NotIn(b)) => Filter::NotIn(&a | &b),
            (Filter::In(a), Filter::NotIn(b)) | (Filter::NotIn(b), Filter::In(a)) => {
                Filter::In(&a - &b)
            }
        }
    }

    pub fn or(self, other: Filter) -> Filter {
        match (self, other) {
            (Filter::Any, _) | (_, Filter::Any) => Filter::Any,
            (Filter::In(a), Filter::In(b)) => Filter::In(&a | &b),
            (Filter::NotIn(a), Filter::NotIn(b)) => Filter::NotIn(&a & &b),
            (Filter::In(a), Filter::NotIn(b)) | (Filter::NotIn(b), Filter::In(a)) => {
                Filter::NotIn(&b - &a)
            }
        }
    }

    pub fn negate(self) -> Filter {
        match self {
            Filter::Any => Filter::Any,
            Filter::In(a) => Filter::NotIn(a),
            Filter::NotIn(a) => Filter::In(a),
        }
    }

    /// As IR, with states in enum order.
    pub fn to_where(&self, states: &[String]) -> Where {
        let ordered = |set: &BTreeSet<String>| {
            let mut v: Vec<String> = set.iter().cloned().collect();
            v.sort_by_key(|s| states.iter().position(|x| x == s));
            v
        };
        match self {
            Filter::Any => Where::Any,
            Filter::In(set) => Where::In(ordered(set)),
            Filter::NotIn(set) if set.is_empty() => Where::Any,
            Filter::NotIn(set) => Where::NotIn(ordered(set)),
        }
    }
}

impl<'p, 'a> Extractor<'p, 'a> {
    /// `prisma.$transaction(...)`, raw SQL and the rest of the client's methods.
    pub(crate) fn client_call(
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
    pub(crate) fn prisma_call(
        &mut self,
        call: &'a CallExpression<'a>,
        h: Handle,
        model: usize,
        method: &str,
    ) -> Value<'a> {
        self.visited.insert((self.file(), call.span.start));
        let args = self.eval_args(&call.arguments);
        let arg = args.first().cloned().unwrap_or(Value::Undefined);
        let opts = match &arg {
            Value::Object(o) => Some(o.clone()),
            _ => None,
        };
        let get = |key: &str| opts.as_ref().map_or(Value::Unknown, |o| o.get(key));
        let span = call.span;

        let Some(entity) = self.model_entity[model] else {
            // An untracked model: only writes nested into tracked ones matter.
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
                    .unwrap_or_else(|| super::interp::lower_first(&name));
                let bind = self.new_bind(BindKind::Read, Some(entity), Some(base), None);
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
                let (has_status, nums) = self.selected(entity, &arg);
                let base = self
                    .pending_name
                    .take()
                    .unwrap_or_else(|| super::interp::lower_first(&name));
                let bind = self.new_bind(BindKind::ReadMany, Some(entity), Some(base), None);
                self.emit(IOp::ReadMany {
                    entity,
                    filter,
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
            "count" | "aggregate" | "groupBy" => Value::Unknown,
            "create" => {
                let data = get("data");
                self.created_with(entity, &data);
                self.nested_writes(span, model, &data);
                let status = match self.data_status(entity, &data, span) {
                    None => CreateStatus::Default,
                    Some(To::State(s)) => CreateStatus::State(s),
                    Some(To::Unknown) => CreateStatus::Unknown,
                };
                let mut set = self.create_nums(entity, &data, span);
                set.extend(self.create_rels(entity, &data, span));
                self.emit(IOp::Create {
                    entity,
                    status,
                    set,
                    site,
                });
                Value::Unknown
            }
            "update" | "updateMany" | "updateManyAndReturn" => {
                let (row, filter) = self.analyze_where(entity, &get("where"));
                let matches = self.num_filter(entity, &get("where"));
                let data = get("data");
                self.nested_writes(span, model, &data);
                let to = self.data_status(entity, &data, span);
                let mut set = self.data_nums(entity, &data, span);
                set.extend(self.data_rels(entity, &data, span));
                // A lease asks every write of its row whose run lost it.
                if to.is_none() && set.is_empty() && self.ents[entity].times.is_empty() {
                    return Value::Unknown;
                }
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
                let status = match self.data_status(entity, &create, span) {
                    None => CreateStatus::Default,
                    Some(To::State(s)) => CreateStatus::State(s),
                    Some(To::Unknown) => CreateStatus::Unknown,
                };
                let mut set = self.create_nums(entity, &create, span);
                set.extend(self.create_rels(entity, &create, span));
                let create_op = IOp::Create {
                    entity,
                    status,
                    set,
                    site: site.clone(),
                };
                let to = self.data_status(entity, &update, span);
                let mut set = self.data_nums(entity, &update, span);
                set.extend(self.data_rels(entity, &update, span));
                let leased = !self.ents[entity].times.is_empty();
                match (to, set) {
                    (None, set) if set.is_empty() && !leased => self.emit(create_op),
                    (to, set) => {
                        let bind = self.new_bind(
                            BindKind::Write,
                            Some(entity),
                            Some("result".into()),
                            None,
                        );
                        self.emit(IOp::If {
                            cond: super::ops::ICond::Opaque,
                            site: site.clone(),
                            then: vec![create_op],
                            otherwise: vec![IOp::Write {
                                entity,
                                row,
                                filter,
                                matches,
                                to,
                                set,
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

    /// The row a `where` names and what it says about the status.
    pub(crate) fn analyze_where(&self, entity: usize, w: &Value<'a>) -> (IRow, Where) {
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

    /// What a `where` says about tracked numeric fields: comparisons every
    /// row it matches satisfies. Only its top level and `AND` are read; a
    /// filter left out only matches more rows.
    pub(crate) fn num_filter(&self, entity: usize, w: &Value<'a>) -> Vec<(String, CmpOp, IVal)> {
        let mut out = Vec::new();
        if let Value::Object(obj) = w {
            self.num_filter_in(entity, obj, &mut out);
        }
        out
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
                        if let Some(v) = self.num_val(value) {
                            out.push((field.clone(), op, v));
                        }
                    }
                }
                other => {
                    if let Some(v) = self.num_val(&other) {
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
            super::ops::Root::Param(_) => Some(IVal::Name(name.clone())),
            super::ops::Root::Bind(b) => match self.binds[*b].entity {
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
                        Some(d) => d.trim().parse::<i64>().map_or(IVal::Unknown, IVal::Int),
                        None => IVal::Unknown,
                    }
                }
                other => self.num_val(&other).unwrap_or(IVal::Unknown),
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
                        let val = self.num_val(v).unwrap_or(IVal::Unknown);
                        match (key.as_str(), val) {
                            (_, IVal::Unknown) => IUpdate::Set(IVal::Unknown),
                            ("set", val) => IUpdate::Set(val),
                            ("increment", val) => IUpdate::Add(val),
                            ("decrement", val) => IUpdate::Sub(val),
                            _ => IUpdate::Set(IVal::Unknown),
                        }
                    }
                    other => IUpdate::Set(self.num_val(&other).unwrap_or(IVal::Unknown)),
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
            Value::Undefined if matches!(data, Value::Object(o) if o.opaque) => {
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
        let generated = &mut self.ents[entity].generated;
        match data {
            Value::Object(o) => generated.retain(|f| matches!(o.get(f), Value::Undefined)),
            Value::Undefined => {}
            _ => generated.clear(),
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
            Value::Object(o) if !o.opaque => o.clone(),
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

/// The canonical name of a value used to select a row, if it has one.
pub(crate) fn name_of(v: &Value<'_>) -> Option<Name> {
    match v {
        Value::Name(n) => Some(n.clone()),
        _ => None,
    }
}
