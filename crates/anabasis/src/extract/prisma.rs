//! Prisma calls: model delegates (`prisma.order.update(...)`) and the client's
//! own methods (`$transaction`, raw SQL).

use std::collections::BTreeSet;
use std::rc::Rc;

use oxc_ast::ast::{Argument, CallExpression};
use oxc_span::Span;

use super::ops::{IOp, IRow, Name};
use super::value::{Handle, Obj, RowVal, Value};
use super::{BindKind, Extractor};
use crate::ir::{CreateStatus, OnNoMatch, To, Where};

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
        let isolation = match args.get(1) {
            None | Some(Value::Undefined) => "ReadCommitted".to_owned(),
            Some(Value::Object(opts)) => match opts.get("isolationLevel") {
                Value::Undefined => "ReadCommitted".to_owned(),
                Value::Str(level) => level,
                _ => "unknown".to_owned(),
            },
            Some(_) => "unknown".to_owned(),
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
                let has_status = self.selects_status(entity, &arg);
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
                    bind,
                    on_no_match,
                    site,
                });
                Value::Row(Rc::new(RowVal {
                    bind,
                    entity,
                    row,
                    has_status,
                }))
            }
            "findMany" => {
                let (_, filter) = self.analyze_where(entity, &get("where"));
                let has_status = self.selects_status(entity, &arg);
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
                self.emit(IOp::Create {
                    entity,
                    status,
                    site,
                });
                Value::Unknown
            }
            "update" | "updateMany" | "updateManyAndReturn" => {
                let (row, filter) = self.analyze_where(entity, &get("where"));
                let data = get("data");
                self.nested_writes(span, model, &data);
                let Some(to) = self.data_status(entity, &data, span) else {
                    return Value::Unknown;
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
                    to,
                    on_no_match,
                    bind,
                    site,
                });
                Value::WriteResult(bind)
            }
            "upsert" => {
                let (row, filter) = self.analyze_where(entity, &get("where"));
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
                let create_op = IOp::Create {
                    entity,
                    status,
                    site: site.clone(),
                };
                match self.data_status(entity, &update, span) {
                    None => self.emit(create_op),
                    Some(to) => {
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
                                to,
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
        let (filter, _) = self.status_filter(entity, obj);
        (row, filter.to_where(&self.ents[entity].states))
    }

    /// The status filter of a `where`, and whether it is exact: an inexact
    /// filter matches at least the rows the real one does, so it must never
    /// be negated.
    fn status_filter(&self, entity: usize, obj: &Obj<'a>) -> (Filter, bool) {
        let field = &self.ents[entity].status_field;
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

    /// Whether the rows a read returns carry the status. When unsure, no:
    /// then tests on it are opaque, which only adds behaviours.
    fn selects_status(&self, entity: usize, arg: &Value<'a>) -> bool {
        let opts = match arg {
            Value::Undefined => return true,
            Value::Object(o) if !o.opaque => o,
            // Arguments the extractor cannot see into may leave it out.
            _ => return false,
        };
        let field = &self.ents[entity].status_field;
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

    /// The status a `data` sets: `None` when it leaves the status alone.
    fn data_status(&mut self, entity: usize, data: &Value<'a>, span: Span) -> Option<To> {
        let field = self.ents[entity].status_field.clone();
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
        let relations: Vec<(String, usize)> = schema.models[model]
            .fields
            .iter()
            .filter_map(|f| {
                schema
                    .models
                    .iter()
                    .position(|m| m.name == f.ty)
                    .map(|i| (f.name.clone(), i))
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
        for (field, target) in relations {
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
            if writes.iter().any(|w| nested.has(w)) {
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
