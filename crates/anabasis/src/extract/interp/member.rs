//! Member access, class instances, static fields, getters, inheritance, and
//! type-driven dependency resolution.

use std::collections::{HashMap, HashSet};
use std::rc::Rc;

use oxc_ast::AstKind;
use oxc_ast::ast::{
    Argument, AssignmentExpression, AssignmentTarget, BindingPattern, CallExpression, ChainElement,
    ClassElement, Decorator, Expression, ForInStatement, ForOfStatement, ForStatementLeft,
    Function, IdentifierReference, LogicalOperator, MemberExpression, MethodDefinitionKind,
    NewExpression, ObjectPattern, ObjectPropertyKind, SimpleAssignmentTarget, Statement,
    TSTupleElement, TSType, TSTypeAnnotation, TSTypeName, TSTypeQueryExprName, UnaryExpression,
    UnaryOperator, UpdateExpression, VariableDeclarationKind, WithStatement,
};
use oxc_ast_visit::{Visit, walk};
use oxc_semantic::{NodeId, Semantic, SymbolId};
use oxc_span::{GetSpan, Span};

use super::super::Extractor;
use super::super::ops::{self, Name};
use super::super::value::{ClassRef, Func, FuncKind, Handle, Instance, TimeLin, Unresolved, Value};
use super::bind::js_num_key;
use super::call::{callee_set, one_of};
use super::{constructor, strip_parens};
use crate::project::FileId;

impl<'p, 'a> Extractor<'p, 'a> {
    pub(super) fn eval_member(&mut self, m: &'a MemberExpression<'a>) -> Value<'a> {
        match m {
            MemberExpression::StaticMemberExpression(s) => {
                let object = self.eval(&s.object);
                if !s.optional {
                    self.missing_may_throw(&object, s.span);
                }
                let prop = s.property.name.as_str();
                let res = self.member(&object, prop);
                self.maybe_getter_havoc(&object, Some(prop), &res, s.span);
                res
            }
            MemberExpression::ComputedMemberExpression(c) => {
                let object = self.eval(&c.object);
                if !c.optional {
                    self.missing_may_throw(&object, c.span);
                }
                let key = self.eval(&c.expression);
                self.eval_computed_member(c, object, key)
            }
            MemberExpression::PrivateFieldExpression(p) => {
                let object = self.eval(&p.object);
                let key = format!("#{}", p.field.name);
                let res = self.member(&object, &key);
                self.maybe_getter_havoc(&object, Some(&key), &res, p.span);
                res
            }
        }
    }
    pub(super) fn eval_computed_member(
        &mut self,
        c: &'a oxc_ast::ast::ComputedMemberExpression<'a>,
        object: Value<'a>,
        key: Value<'a>,
    ) -> Value<'a> {
        if let Some(v) = self.chosen_lookup(&object, &key) {
            let key_str = match &key {
                Value::Str(s) => Some(s.clone()),
                Value::Num(n) if n.is_finite() => Some(js_num_key(*n)),
                _ => None,
            };
            self.maybe_getter_havoc(&object, key_str.as_deref(), &v, c.span);
            return v;
        }
        let (key_str, res) = match key {
            Value::Str(key) => {
                let v = self.member(&object, &key);
                (Some(key), v)
            }
            Value::Num(n) => {
                let key_str = n.is_finite().then(|| js_num_key(n));
                let v = match &object {
                    Value::Array(items) if n >= 0.0 && n.fract() == 0.0 => {
                        items.get(n as usize).cloned().unwrap_or(Value::Undefined)
                    }
                    Value::Object(_) | Value::CondObj(_) => match key_str.as_deref() {
                        Some(k) => self.member(&object, k),
                        None => Value::Unknown,
                    },
                    reaching @ Value::Reaching(_) => reaching.clone(),
                    Value::Mutable(id) => self.mutable_member(*id, key_str.as_deref()),
                    Value::OneOf(alts) => self.unsure(alts),
                    _ => self.db_prop_fallback(&object, key_str.as_deref()),
                };
                (key_str, v)
            }
            _ => {
                let key_has_arg = self.has_summary_arg(&key);
                let v = match &object {
                    Value::Db(h) | Value::DbDynamic(h, None) => {
                        Value::DbDynamic(self.here(*h), None)
                    }
                    Value::Delegate(h, model) => Value::DbDynamic(*h, Some(*model)),
                    Value::DbDynamic(h, model) => Value::DbDynamic(*h, *model),
                    reaching @ Value::Reaching(_) => reaching.clone(),
                    Value::Mutable(id) => {
                        let m = self.mutable_member(*id, None);
                        if key_has_arg && let Value::Mutable(mid) = m {
                            self.taint_summary_arg_mutable(mid);
                        }
                        m
                    }
                    Value::OneOf(alts) => {
                        let u = self.unsure(alts);
                        if key_has_arg && matches!(u, Value::Unknown) {
                            Value::SummaryArg
                        } else {
                            u
                        }
                    }
                    // Some element, unknown which.
                    Value::Array(items)
                        if self.value_reaches_db_in_ctx(&Value::Array(items.clone())) =>
                    {
                        Value::Reaching(items.clone())
                    }
                    Value::Object(o) if self.value_reaches_db_in_ctx(&Value::Object(o.clone())) => {
                        Value::Reaching(Rc::new(vec![Value::Object(o.clone())]))
                    }
                    other if self.value_reaches_db_in_ctx(other) => {
                        Value::Reaching(Rc::new(vec![other.clone()]))
                    }
                    // Preserve class-valued `OneOf` on dynamic reads of non-DB
                    // arrays/objects so `new WORKER_TABLE[action]()` still sees
                    // `CancelWorker` via `callee_class_reaches_db` without
                    // turning DI provider tables into `Value::Reaching` (#205).
                    Value::Array(items)
                        if self.value_reaches_db_or_class(&Value::Array(items.clone())) =>
                    {
                        Value::OneOf(items.clone())
                    }
                    Value::Object(o)
                        if self.value_reaches_db_or_class(&Value::Object(o.clone())) =>
                    {
                        let vals: Vec<Value<'a>> = o.props.iter().map(|(_, v)| v.clone()).collect();
                        Value::OneOf(Rc::new(vals))
                    }
                    other => {
                        let fallback = self.dynamic_prop_fallback(other);
                        if key_has_arg {
                            match fallback {
                                Value::Unknown => Value::SummaryArg,
                                Value::Mutable(mid) => {
                                    self.taint_summary_arg_mutable(mid);
                                    Value::Mutable(mid)
                                }
                                other => other,
                            }
                        } else {
                            fallback
                        }
                    }
                };
                (None, v)
            }
        };
        self.maybe_getter_havoc(&object, key_str.as_deref(), &res, c.span);
        res
    }
    /// `object.key`, without running anything.
    pub(crate) fn member(&mut self, object: &Value<'a>, key: &str) -> Value<'a> {
        match object {
            Value::Object(o) => {
                let v = o.get(key);
                if matches!(v, Value::Unknown) && self.prop_db_written(key) {
                    Value::Reaching(Rc::new(Vec::new()))
                } else {
                    v
                }
            }
            Value::CondObj(c) => {
                let c = c.clone();
                let mut vals = Vec::new();
                c.visit_leaves(&mut |leaf| {
                    let lv = super::super::value::CondObj::leaf_to_value(leaf);
                    vals.push(self.member(&lv, key));
                });
                let mut iter = vals.into_iter();
                let first = iter.next().unwrap_or(Value::Unknown);
                iter.fold(first, |acc, v| self.merge(acc, v))
            }
            Value::Array(items) if key == "length" => Value::Num(items.len() as f64),
            Value::Array(items)
                if key
                    .parse::<usize>()
                    .ok()
                    .is_some_and(|idx| idx.to_string() == key) =>
            {
                let idx = key.parse::<usize>().expect("parsed above");
                items.get(idx).cloned().unwrap_or(Value::Undefined)
            }
            Value::Rows { bind, entity, .. } if key == "length" => Value::Tally {
                list: *bind,
                states: Some(self.ents[*entity].states.clone()),
            },
            Value::Filtered { list, states } if key == "length" => Value::Tally {
                list: *list,
                states: states.clone(),
            },
            Value::Sql(_) => Value::Sql(Rc::new(super::super::value::Sql {
                text: String::new(),
                params: Vec::new(),
                dynamic: true,
            })),
            Value::Name(n) => {
                if self.prop_db_written(key) {
                    return Value::Reaching(Rc::new(Vec::new()));
                }
                if self.writes.writes(key) || self.changed(&n.child(key)) {
                    return Value::Unknown;
                }
                Value::Name(n.child(key))
            }
            Value::Row(r) => {
                if self.prop_db_written(key) {
                    return Value::Reaching(Rc::new(Vec::new()));
                }
                if self.writes.writes(key) || self.changed(&Name::bind(r.bind).child(key)) {
                    return Value::Unknown;
                }
                if self.ents[r.entity].status_field.as_deref() == Some(key) {
                    return if r.has_status {
                        Value::Status(r.bind)
                    } else {
                        Value::Unknown
                    };
                }
                // A tracked numeric field the read did not select is not
                // there at run time.
                if self.ents[r.entity].nums.iter().any(|f| f == key) && !r.nums.contains(key) {
                    return Value::Unknown;
                }
                // A time field a lease names: the instant the read saw.
                if self.ents[r.entity].times.iter().any(|f| f == key) {
                    if !r.nums.contains(key) {
                        return Value::Unknown;
                    }
                    // The `Date` a read returns may be changed in place.
                    if self.writes.date_setters || self.writes.writes_dynamic() {
                        return Value::Time(Rc::new(TimeLin::lost()));
                    }
                    return Value::Time(Rc::new(TimeLin::stamp(Name::bind(r.bind).child(key))));
                }
                if let ops::IRow::Unique {
                    field,
                    value: Some(value),
                } = &r.row
                    && field == key
                {
                    return Value::Name(value.clone());
                }
                Value::Name(Name::bind(r.bind).child(key))
            }
            Value::WriteResult(bind) if key == self.p.data.count_key() => Value::Count(*bind),
            Value::Unresolved(_) | Value::DbDynamic(..) | Value::Reaching(_) => object.clone(),
            Value::OneOf(alts) => {
                let alts = alts.clone();
                let values = alts.iter().map(|a| self.member(a, key)).collect();
                one_of(values)
            }
            Value::Namespace => self.p.data.namespace_member(&self.p.schema, key),
            Value::Db(h) => match self.p.data.model_accessor(&self.p.schema, key) {
                Some(model) => Value::Delegate(self.here(*h), model),
                None => self.client_subclass_member(*h, key),
            },
            Value::Instance(inst) => {
                let v = self.instance_member(inst, key);
                let named_prop = self.process_db.written_props.contains(key)
                    || self.shared_db.props.contains(key)
                    || self.process_db.written_any_prop;
                let exact_field = self.class_field_db_written_exact(inst.class, key, false);
                let any_field =
                    !exact_field && self.class_field_db_written(inst.class, Some(key), false);
                let written_db = exact_field
                    || (any_field && !matches!(v, Value::Db(_) | Value::Delegate(..)))
                    || (named_prop && self.field_written(key, inst.class))
                    || (self.shared_db.any_prop
                        && !self.value_reaches_db(&v)
                        && self.field_written(key, inst.class));
                if !matches!(v, Value::Reaching(_)) && written_db {
                    Value::Reaching(Rc::new(vec![v]))
                } else if !self.summarizing.is_empty()
                    && self.summary_arg_fields.contains(key)
                    && !self.value_reaches_db_in_ctx(&v)
                {
                    Value::SummaryArg
                } else {
                    v
                }
            }
            Value::AmbientCtx(tx) => self.ambient_member(*tx, key),
            Value::Class(class) => {
                let v = self.static_member(*class, key);
                let named_prop = self.process_db.written_props.contains(key)
                    || self.shared_db.props.contains(key)
                    || self.process_db.written_any_prop;
                let exact_field = self.class_field_db_written_exact(*class, key, true);
                let any_field =
                    !exact_field && self.class_field_db_written(*class, Some(key), true);
                let written_db = exact_field
                    || (any_field && !matches!(v, Value::Db(_) | Value::Delegate(..)))
                    || (named_prop && self.field_written(key, *class))
                    || (self.shared_db.any_prop
                        && !self.value_reaches_db(&v)
                        && self.field_written(key, *class));
                if !matches!(v, Value::Reaching(_)) && written_db {
                    Value::Reaching(Rc::new(vec![v]))
                } else if !self.summarizing.is_empty()
                    && self.summary_arg_fields.contains(key)
                    && !self.value_reaches_db_in_ctx(&v)
                {
                    Value::SummaryArg
                } else {
                    v
                }
            }
            Value::Mutable(id) => self.mutable_member(*id, Some(key)),
            Value::Enum(name) => {
                let known = self
                    .p
                    .schema
                    .enum_def(name)
                    .is_some_and(|e| e.values.iter().any(|(v, _)| v == key));
                if known {
                    Value::Str(key.to_owned())
                } else {
                    Value::Unknown
                }
            }
            Value::SummaryArg => {
                if self.prop_db_written(key) {
                    Value::Reaching(Rc::new(Vec::new()))
                } else {
                    Value::SummaryArg
                }
            }
            Value::Unknown if self.prop_db_written(key) => Value::Reaching(Rc::new(Vec::new())),
            _ => Value::Unknown,
        }
    }
    pub(super) fn mutable_member(&self, id: u32, key: Option<&str>) -> Value<'a> {
        let has_sql = self.process_db.sql_containers.contains(&id);
        if self.process_db.containers.contains(&id) {
            let mut sites = self
                .process_db
                .container_sites
                .get(&id)
                .cloned()
                .unwrap_or_default();
            if has_sql {
                sites.push(Value::Sql(Rc::new(super::super::value::Sql {
                    text: String::new(),
                    params: Vec::new(),
                    dynamic: true,
                })));
            }
            return Value::Reaching(Rc::new(sites));
        }
        let prop_tainted = match key {
            Some(k) => self.prop_db_written(k),
            None => self.any_prop_db_written(),
        };
        if prop_tainted {
            let mut sites = Vec::new();
            if has_sql {
                sites.push(Value::Sql(Rc::new(super::super::value::Sql {
                    text: String::new(),
                    params: Vec::new(),
                    dynamic: true,
                })));
            }
            Value::Reaching(Rc::new(sites))
        } else if self.summary_arg_containers.contains(&id) {
            Value::SummaryArg
        } else {
            Value::Mutable(id)
        }
    }
    /// Conservative value for reading an unknown/dynamic property from `object`,
    /// preserving DB-written property reachability (`db_prop_fallback`), nested
    /// `Value::Mutable` aliases, and `Value::Sql` fragments (#200 R1 #1/#2).
    pub(super) fn dynamic_prop_fallback(&mut self, object: &Value<'a>) -> Value<'a> {
        let fallback = self.db_prop_fallback(object, None);
        let has_sql = self.value_has_sql(object);
        let has_arg = self.has_summary_arg(object);
        let merged_mut = self.merge_mutables(object, &Value::Unknown);
        if self.value_reaches_db(&fallback) {
            let mut alts = vec![fallback];
            if let Some(m) = merged_mut {
                if has_sql && let Value::Mutable(id) = m {
                    self.process_db.sql_containers.insert(id);
                }
                if has_arg && let Value::Mutable(id) = m {
                    self.taint_summary_arg_mutable(id);
                }
                alts.push(m);
            }
            if has_sql {
                alts.push(Value::Sql(Rc::new(super::super::value::Sql {
                    text: String::new(),
                    params: Vec::new(),
                    dynamic: true,
                })));
            }
            return Value::Reaching(Rc::new(alts));
        }
        if let Some(m) = merged_mut {
            if has_sql && let Value::Mutable(id) = m {
                self.process_db.sql_containers.insert(id);
            }
            if has_arg && let Value::Mutable(id) = m {
                self.taint_summary_arg_mutable(id);
            }
            return m;
        }
        if has_sql {
            return Value::Sql(Rc::new(super::super::value::Sql {
                text: String::new(),
                params: Vec::new(),
                dynamic: true,
            }));
        }
        if has_arg && matches!(fallback, Value::Unknown) {
            return Value::SummaryArg;
        }
        fallback
    }
    fn db_prop_fallback(&mut self, object: &Value<'a>, key: Option<&str>) -> Value<'a> {
        match object {
            Value::Instance(inst) => {
                let hit = self.class_field_db_written(inst.class, key, false)
                    || match key {
                        Some(k) => self.prop_db_written(k),
                        None => self.any_prop_db_written(),
                    };
                if hit {
                    Value::Reaching(Rc::new(Vec::new()))
                } else {
                    Value::Unknown
                }
            }
            Value::Class(class) => {
                let hit = self.class_field_db_written(*class, key, true)
                    || match key {
                        Some(k) => self.prop_db_written(k),
                        None => self.any_prop_db_written(),
                    };
                if hit {
                    Value::Reaching(Rc::new(Vec::new()))
                } else {
                    Value::Unknown
                }
            }
            Value::Object(o) if o.opaque => {
                let hit = match key {
                    Some(k) => !o.absent.contains(&k.to_owned()) && self.prop_db_written(k),
                    None => self.any_prop_db_written(),
                };
                if hit {
                    Value::Reaching(Rc::new(Vec::new()))
                } else {
                    Value::Unknown
                }
            }
            Value::Unknown | Value::SummaryArg | Value::Name(_) | Value::Row(_) => {
                let hit = match key {
                    Some(k) => self.prop_db_written(k),
                    None => self.any_prop_db_written(),
                };
                if hit {
                    Value::Reaching(Rc::new(Vec::new()))
                } else if matches!(object, Value::SummaryArg) {
                    Value::SummaryArg
                } else {
                    Value::Unknown
                }
            }
            _ => Value::Unknown,
        }
    }
    fn class_key_db_written(&self, ckey: usize, key: Option<&str>, is_static: bool) -> bool {
        let (fields, any_field) = if is_static {
            (
                &self.shared_db.static_fields,
                &self.shared_db.any_static_field,
            )
        } else {
            (&self.shared_db.fields, &self.shared_db.any_field)
        };
        if any_field.contains(&ckey) {
            return true;
        }
        match key {
            Some(k) => fields.contains(&(ckey, k.to_owned())),
            None => fields.iter().any(|(c, _)| *c == ckey),
        }
    }
    fn class_field_db_written_exact(
        &mut self,
        class: ClassRef<'a>,
        key: &str,
        is_static: bool,
    ) -> bool {
        let empty = if is_static {
            self.shared_db.static_fields.is_empty()
        } else {
            self.shared_db.fields.is_empty()
        };
        if empty {
            return false;
        }
        let mut cur = Some(class);
        for _ in 0..32 {
            let Some(c) = cur else { break };
            let fields = if is_static {
                &self.shared_db.static_fields
            } else {
                &self.shared_db.fields
            };
            if fields.contains(&(c.key(), key.to_owned())) {
                return true;
            }
            cur = self.super_class(c);
        }
        let candidates: Vec<ClassRef<'a>> = {
            let fields = if is_static {
                &self.shared_db.static_fields
            } else {
                &self.shared_db.fields
            };
            fields
                .iter()
                .filter(|(ckey, f)| *ckey != class.key() && f == key)
                .filter_map(|(ckey, _)| self.classes.by_key.get(ckey).copied())
                .collect()
        };
        for other in candidates {
            if self.descends(other, class) || self.descends(class, other) {
                return true;
            }
        }
        false
    }
    pub(crate) fn class_field_db_written(
        &mut self,
        class: ClassRef<'a>,
        key: Option<&str>,
        is_static: bool,
    ) -> bool {
        let empty = if is_static {
            self.shared_db.static_fields.is_empty() && self.shared_db.any_static_field.is_empty()
        } else {
            self.shared_db.fields.is_empty() && self.shared_db.any_field.is_empty()
        };
        if empty {
            return false;
        }
        let mut cur = Some(class);
        for _ in 0..32 {
            let Some(c) = cur else { break };
            if self.class_key_db_written(c.key(), key, is_static) {
                return true;
            }
            cur = self.super_class(c);
        }
        // Also check subclasses / mixin targets whose field was written (#73 R1 #13).
        let candidates: Vec<ClassRef<'a>> = {
            let (fields, any_field) = if is_static {
                (
                    &self.shared_db.static_fields,
                    &self.shared_db.any_static_field,
                )
            } else {
                (&self.shared_db.fields, &self.shared_db.any_field)
            };
            let mut out = Vec::new();
            for &ckey in any_field {
                if ckey != class.key()
                    && let Some(&cref) = self.classes.by_key.get(&ckey)
                {
                    out.push(cref);
                }
            }
            for (ckey, f) in fields {
                if *ckey != class.key()
                    && key.is_none_or(|k| f == k)
                    && !any_field.contains(ckey)
                    && let Some(&cref) = self.classes.by_key.get(ckey)
                {
                    out.push(cref);
                }
            }
            out
        };
        for other in candidates {
            if self.descends(other, class) || self.descends(class, other) {
                return true;
            }
        }
        false
    }
    /// Emits `havoc_all` when reading a property may invoke a DB-reaching getter (#73 R1 #12).
    pub(super) fn maybe_getter_havoc(
        &mut self,
        object: &Value<'a>,
        key: Option<&str>,
        result: &Value<'a>,
        span: Span,
    ) {
        if self.pure > 0 {
            return;
        }
        let accessor_match = match key {
            Some(k) => self.writes.accessor(k),
            None => self.writes.any_accessor(),
        };
        if !accessor_match {
            return;
        }
        match object {
            Value::Reaching(_) => {
                self.mark_value_sites(object);
                self.havoc_all(
                    span,
                    "reads a property that may invoke a getter reaching the database: anything may happen to tracked rows here",
                );
            }
            Value::Mutable(id) if self.process_db.containers.contains(id) => {
                self.mark_value_sites(object);
                self.havoc_all(
                    span,
                    "reads a property on a mutated container that may invoke a getter reaching the database: anything may happen to tracked rows here",
                );
            }
            Value::OneOf(alts) => {
                let alts = alts.clone();
                for alt in alts.iter() {
                    self.maybe_getter_havoc(alt, key, result, span);
                }
            }
            Value::Object(o) if o.opaque && self.value_reaches_db_in_ctx(object) => {
                self.mark_value_sites(object);
                self.havoc_all(
                    span,
                    "reads a property on an opaque object that may invoke a getter reaching the database: anything may happen to tracked rows here",
                );
            }
            Value::Unknown | Value::SummaryArg | Value::Name(_) | Value::Row(_)
                if matches!(result, Value::Reaching(_)) =>
            {
                self.mark_value_sites(result);
                self.havoc_all(
                    span,
                    "reads a property that may invoke a defined getter reaching the database: anything may happen to tracked rows here",
                );
            }
            Value::Instance(_) | Value::Class(_)
                if self.class_db_accessor(object, key, MethodDefinitionKind::Get, true) =>
            {
                self.mark_value_sites(result);
                self.havoc_all(
                    span,
                    "reads a property backed by a getter that reaches the database: anything may happen to tracked rows here",
                );
            }
            _ => {}
        }
    }
    /// Emits `havoc_all` when assigning to a property may invoke a DB-reaching setter (#73 R1 #12).
    pub(super) fn maybe_setter_havoc(&mut self, object: &Value<'a>, key: Option<&str>, span: Span) {
        if self.pure > 0 {
            return;
        }
        let accessor_match = match key {
            Some(k) => self.writes.accessor(k),
            None => self.writes.any_accessor(),
        };
        if !accessor_match {
            return;
        }
        match object {
            Value::Reaching(_) => {
                self.mark_value_sites(object);
                self.havoc_all(
                    span,
                    "assigns a property that may invoke a setter reaching the database: anything may happen to tracked rows here",
                );
            }
            Value::Mutable(id) if self.process_db.containers.contains(id) => {
                self.mark_value_sites(object);
                self.havoc_all(
                    span,
                    "assigns a property on a mutated container that may invoke a setter reaching the database: anything may happen to tracked rows here",
                );
            }
            Value::OneOf(alts) => {
                let alts = alts.clone();
                for alt in alts.iter() {
                    self.maybe_setter_havoc(alt, key, span);
                }
            }
            Value::Object(o) if o.opaque && self.value_reaches_db_in_ctx(object) => {
                self.mark_value_sites(object);
                self.havoc_all(
                    span,
                    "assigns a property on an opaque object that may invoke a setter reaching the database: anything may happen to tracked rows here",
                );
            }
            Value::Instance(_) | Value::Class(_)
                if self.class_db_accessor(object, key, MethodDefinitionKind::Set, true) =>
            {
                self.havoc_all(
                    span,
                    "assigns a property backed by a setter that reaches the database: anything may happen to tracked rows here",
                );
            }
            _ => {}
        }
    }
    /// Whether `object` (an `Instance` or `Class`) defines a DB-reaching getter
    /// or setter matching `key` (`None` = any). For getters, pure return-only
    /// getters (like `get repo() { return this.prisma.order; }`) are excluded
    /// because they perform no side effects on read.
    pub(crate) fn class_db_accessor(
        &mut self,
        object: &Value<'a>,
        key: Option<&str>,
        kind: MethodDefinitionKind,
        mark: bool,
    ) -> bool {
        let (start_class, is_static) = match object {
            Value::Instance(inst) => (inst.class, false),
            Value::Class(c) => (*c, true),
            _ => return false,
        };
        let mut cur = Some(start_class);
        for _ in 0..32 {
            let Some(c) = cur else { break };
            for element in &c.class.body.body {
                let ClassElement::MethodDefinition(m) = element else {
                    continue;
                };
                if m.r#static != is_static || m.kind != kind {
                    continue;
                }
                let name_ok = match key {
                    Some(k) => m.key.is_specific_static_name(k) || m.key.static_name().is_none(),
                    None => true,
                };
                if !name_ok {
                    continue;
                }
                if kind == MethodDefinitionKind::Get {
                    let gv = self.getter_value(c, &m.value, object.clone());
                    if matches!(gv, Value::Reaching(_)) {
                        if mark {
                            self.mark_value_sites(&gv);
                        }
                        return true;
                    }
                } else {
                    let f = class_method(c, &m.value, object.clone(), None);
                    if self.value_reaches_db_in_ctx(&f) {
                        if mark {
                            self.mark_value_sites(&f);
                        }
                        return true;
                    }
                }
            }
            cur = self.super_class(c);
        }
        false
    }
    fn instance_member(&mut self, inst: &Rc<Instance<'a>>, key: &str) -> Value<'a> {
        if let Some(fields) = &inst.fields
            && let Some(v) = fields.get(key)
        {
            return self.unless_assigned(key, v.clone(), inst.class);
        }
        let mut class = Some(inst.class);
        while let Some(c) = class {
            for element in &c.class.body.body {
                match element {
                    ClassElement::MethodDefinition(m)
                        if !m.r#static
                            && m.kind == MethodDefinitionKind::Method
                            && m.value.body.is_some()
                            && m.key.is_specific_static_name(key) =>
                    {
                        return class_method(c, &m.value, Value::Instance(inst.clone()), Some(key));
                    }
                    ClassElement::MethodDefinition(m)
                        if !m.r#static
                            && m.kind == MethodDefinitionKind::Get
                            && m.key.is_specific_static_name(key) =>
                    {
                        return self.getter_value(c, &m.value, Value::Instance(inst.clone()));
                    }
                    ClassElement::PropertyDefinition(prop)
                        if !prop.r#static && prop.key.is_specific_static_name(key) =>
                    {
                        // A field the code assigns anywhere is not only what
                        // the container gave it: the declared type decides.
                        if inst.fields.is_none()
                            && let Some(ty) = &prop.type_annotation
                        {
                            let v = if self.field_written(key, inst.class) {
                                let tv = self.value_of_type(c.file, ty);
                                if matches!(tv, Value::Unknown)
                                    && self.is_function_type(c.file, &ty.type_annotation, 0)
                                {
                                    Value::Reaching(Rc::new(Vec::new()))
                                } else {
                                    tv
                                }
                            } else {
                                let iv = self.injected(
                                    c.file,
                                    &prop.decorators,
                                    Some(ty),
                                    c,
                                    inst.container.then_some(inst.class),
                                    true,
                                );
                                if matches!(iv, Value::Unknown)
                                    && self.is_function_type(c.file, &ty.type_annotation, 0)
                                {
                                    Value::Reaching(Rc::new(Vec::new()))
                                } else {
                                    iv
                                }
                            };
                            // A typed non-decorated field with an initializer
                            // (e.g. `hook: (id: string) => ... = (id) => ...` or
                            // `fn: unknown = () => this.db...`) must keep any
                            // DB-reaching value its initializer produces, while
                            // plain primitive defaults like
                            // `protected readonly exactlyOnce: boolean = true`
                            // stay `Unknown` so base-class branches stay
                            // covered.
                            if prop.decorators.is_empty()
                                && let Some(init) = &prop.value
                            {
                                let iv = self.eval_pure_this(
                                    c.file,
                                    init,
                                    Value::Instance(inst.clone()),
                                );
                                if self.value_reaches_db_in_ctx(&iv) {
                                    let iv = match iv {
                                        Value::Object(_) | Value::CondObj(_) | Value::Array(_) => {
                                            self.reaching_or_unknown(iv)
                                        }
                                        other => other,
                                    };
                                    return if self.field_written(key, inst.class)
                                        || (!matches!(v, Value::Unknown | Value::Reaching(_))
                                            && !v.same(&iv))
                                    {
                                        self.reaching_or_unknown(iv)
                                    } else {
                                        iv
                                    };
                                } else if self.pure == 0
                                    && matches!(v, Value::Unknown)
                                    && matches!(
                                        iv,
                                        Value::Object(_) | Value::CondObj(_) | Value::Array(_)
                                    )
                                {
                                    let id = self.fresh_id();
                                    self.process_db.mutable_fields.entry(id).or_default().push((
                                        inst.class.key(),
                                        Some(key.to_owned()),
                                        false,
                                    ));
                                    return Value::Mutable(id);
                                }
                            }
                            let absent = prop.optional || self.optional(c.file, &prop.decorators);
                            return self.maybe_absent(v, absent);
                        }
                        let v = match &prop.value {
                            Some(init) => {
                                let v = self.eval_pure_this(
                                    c.file,
                                    init,
                                    Value::Instance(inst.clone()),
                                );
                                match v {
                                    Value::Object(_) | Value::CondObj(_) | Value::Array(_) => {
                                        if self.value_reaches_db_in_ctx(&v) {
                                            Value::Reaching(Rc::new(vec![v]))
                                        } else if self.pure == 0 {
                                            let id = self.fresh_id();
                                            self.process_db
                                                .mutable_fields
                                                .entry(id)
                                                .or_default()
                                                .push((
                                                    inst.class.key(),
                                                    Some(key.to_owned()),
                                                    false,
                                                ));
                                            Value::Mutable(id)
                                        } else {
                                            Value::Unknown
                                        }
                                    }
                                    other => other,
                                }
                            }
                            None => Value::Unknown,
                        };
                        return self.unless_assigned(key, v, inst.class);
                    }
                    _ => {}
                }
            }
            if inst.fields.is_none()
                && let Some(ctor) = constructor(c)
            {
                for param in &ctor.params.items {
                    let is_property = param.accessibility.is_some() || param.readonly;
                    let named = param
                        .pattern
                        .get_binding_identifier()
                        .is_some_and(|id| id.name == key);
                    if is_property && named {
                        let ty = param.type_annotation.as_deref();
                        let v = if self.field_written(key, inst.class) {
                            ty.map_or(Value::Unknown, |ty| self.value_of_type(c.file, ty))
                        } else {
                            self.injected(
                                c.file,
                                &param.decorators,
                                ty,
                                c,
                                inst.container.then_some(inst.class),
                                false,
                            )
                        };
                        let v = if matches!(v, Value::Unknown)
                            && ty.is_some_and(|t| {
                                self.is_function_type(c.file, &t.type_annotation, 0)
                            }) {
                            Value::Reaching(Rc::new(Vec::new()))
                        } else {
                            v
                        };
                        let absent = param.optional || self.optional(c.file, &param.decorators);
                        return self.maybe_absent(v, absent);
                    }
                }
            }
            class = self.super_class(c);
        }
        Value::Unknown
    }
    /// Whether the field `key` of an instance of `class` (or of `class`
    /// itself, for a static field) may be written somewhere: by name, or by
    /// code that may write any field of a class in its line.
    pub(crate) fn field_written(&mut self, key: &str, class: ClassRef<'a>) -> bool {
        if self.writes.writes_field(key) {
            return true;
        }
        for i in 0..self.writes.this_any.len() {
            let m = self.writes.this_any[i];
            if self.descends(class, m) || self.descends(m, class) {
                return true;
            }
        }
        for i in 0..self.writes.this_fields.len() {
            let (m, field) = (
                self.writes.this_fields[i].0,
                self.writes.this_fields[i].1.as_str(),
            );
            if field == key && (self.descends(class, m) || self.descends(m, class)) {
                return true;
            }
        }
        false
    }
    /// Whether `class` is `ancestor` or extends it, through classes of the
    /// project. A parent the extractor cannot name (a mixin's result, a
    /// binding that holds some class) may be anything; a class of a package
    /// or a global one (`PrismaClient`, `Error`) is none of the project's.
    fn descends(&mut self, class: ClassRef<'a>, ancestor: ClassRef<'a>) -> bool {
        let mut at = class;
        for _ in 0..32 {
            if at.key() == ancestor.key() {
                return true;
            }
            let Some(heritage) = &at.class.heritage else {
                return false;
            };
            let Expression::Identifier(id) = &heritage.expression else {
                return true;
            };
            match self.super_class(at) {
                Some(parent) => at = parent,
                None => {
                    let outside = self.symbol_of(at.file, id).is_none()
                        || self.imported_name(at.file, id).is_some();
                    return !outside;
                }
            }
        }
        true
    }
    /// The value a class field starts with, unless the code assigns the
    /// field somewhere: then any value (a database handle it starts with is
    /// kept, so its statements are still followed).
    fn unless_assigned(&mut self, key: &str, v: Value<'a>, class: ClassRef<'a>) -> Value<'a> {
        if self.field_written(key, class)
            && !self.value_reaches_db_in_ctx(&v)
            && !matches!(v, Value::Mutable(_))
        {
            Value::Unknown
        } else {
            v
        }
    }
    fn static_member(&mut self, class: ClassRef<'a>, key: &str) -> Value<'a> {
        for element in &class.class.body.body {
            match element {
                ClassElement::MethodDefinition(m)
                    if m.r#static
                        && m.kind == MethodDefinitionKind::Method
                        && m.value.body.is_some()
                        && m.key.is_specific_static_name(key) =>
                {
                    let v = class_method(class, &m.value, Value::Class(class), Some(key));
                    if self.is_active_ambient_store_class(class) {
                        return v;
                    }
                    return self.unless_assigned(key, v, class);
                }
                ClassElement::PropertyDefinition(p)
                    if p.r#static && p.key.is_specific_static_name(key) =>
                {
                    let v = match &p.value {
                        Some(init) => self.eval_pure_this(class.file, init, Value::Class(class)),
                        None => Value::Unknown,
                    };
                    // Anything may change a shared object or array.
                    let v = match v {
                        Value::Object(_) | Value::CondObj(_) | Value::Array(_) => {
                            if self.value_reaches_db_in_ctx(&v) {
                                Value::Reaching(Rc::new(vec![v]))
                            } else if self.pure == 0 {
                                let id = self.fresh_id();
                                self.process_db.mutable_fields.entry(id).or_default().push((
                                    class.key(),
                                    Some(key.to_owned()),
                                    true,
                                ));
                                Value::Mutable(id)
                            } else {
                                Value::Unknown
                            }
                        }
                        other => other,
                    };
                    return self.unless_assigned(key, v, class);
                }
                ClassElement::MethodDefinition(m)
                    if m.r#static
                        && m.kind == MethodDefinitionKind::Get
                        && m.key.is_specific_static_name(key) =>
                {
                    return self.getter_value(class, &m.value, Value::Class(class));
                }
                _ => {}
            }
        }
        Value::Unknown
    }
    /// A getter's value: its `return` expression when that is all it does
    /// (evaluated without running calls), else unknown, or `Reaching` when
    /// it may reach the database.
    fn getter_value(
        &mut self,
        class: ClassRef<'a>,
        f: &'a Function<'a>,
        this: Value<'a>,
    ) -> Value<'a> {
        let body = f
            .body
            .as_ref()
            .map(|b| b.statements.as_slice())
            .unwrap_or_default();
        if let [Statement::ReturnStatement(r)] = body
            && let Some(e) = &r.argument
            && !super::expr::expr_has_side_effect(e)
        {
            let v = self.eval_pure_this(class.file, e, this.clone());
            if !matches!(v, Value::Unknown) {
                return v;
            }
        }
        let getter = class_method(class, f, this, None);
        if self.value_reaches_db_in_ctx(&getter) {
            Value::Reaching(Rc::new(vec![getter]))
        } else {
            Value::Unknown
        }
    }
    pub(crate) fn super_class(&mut self, class: ClassRef<'a>) -> Option<ClassRef<'a>> {
        let heritage = class.class.heritage.as_ref()?;
        let Expression::Identifier(id) = strip_parens(&heritage.expression) else {
            return None;
        };
        match self.lookup_in(class.file, id) {
            Value::Class(parent) => Some(parent),
            _ => None,
        }
    }
    /// The value a constructor parameter or field of this type gets from the
    /// Nest container.
    pub(crate) fn value_of_type(
        &mut self,
        file: FileId,
        ty: &'a TSTypeAnnotation<'a>,
    ) -> Value<'a> {
        let TSType::TSTypeReference(r) = &ty.type_annotation else {
            return Value::Unknown;
        };
        let TSTypeName::IdentifierReference(id) = &r.type_name else {
            return Value::Unknown;
        };
        if self
            .imported_name(file, id)
            .is_some_and(|n| self.p.data.is_client_class(&n))
        {
            return Value::Db(Handle::Client);
        }
        let name = id.name.as_str();
        if self.p.config.transactions.ambient.iter().any(|a| a == name) {
            return Value::Db(Handle::Ambient);
        }
        let unresolved = |ex: &Self| {
            let (file, symbol) = ex.declaration(file, id)?;
            Some(Value::Unresolved(Rc::new(Unresolved {
                name: id.name.as_str().to_owned(),
                file,
                symbol,
            })))
        };
        match self.lookup_in(file, id) {
            Value::Class(class) => {
                if self.extends_client(class) {
                    Value::Db(Handle::Client)
                } else if class.class.r#abstract {
                    unresolved(self).unwrap_or(Value::Unknown)
                } else {
                    Value::Instance(Rc::new(Instance {
                        class,
                        fields: None,
                        container: false,
                    }))
                }
            }
            _ => {
                let is_interface = self.declaration(file, id).is_some_and(|(f, s)| {
                    matches!(
                        self.p.files[f].semantic.symbol_declaration(s).kind(),
                        oxc_ast::AstKind::TSInterfaceDeclaration(_)
                            | oxc_ast::AstKind::TSTypeAliasDeclaration(_)
                    )
                });
                if is_interface {
                    unresolved(self).unwrap_or(Value::Unknown)
                } else {
                    Value::Unknown
                }
            }
        }
    }
    /// Whether a class is the data-access client or extends it.
    pub(crate) fn extends_client(&mut self, class: ClassRef<'a>) -> bool {
        let Some(heritage) = &class.class.heritage else {
            return false;
        };
        let Expression::Identifier(id) = strip_parens(&heritage.expression) else {
            return false;
        };
        if self
            .imported_name(class.file, id)
            .is_some_and(|n| self.p.data.is_client_class(&n))
        {
            return true;
        }
        match self.super_class(class) {
            Some(parent) => self.extends_client(parent),
            None => false,
        }
    }
    /// Whether `decorators` hold `@Optional()`, under any local name or
    /// through a namespace (`@common.Optional()`, review round 2).
    fn optional(&self, file: FileId, decorators: &[oxc_ast::ast::Decorator<'a>]) -> bool {
        decorators.iter().any(|d| {
            let Expression::CallExpression(c) = &d.expression else {
                return false;
            };
            match strip_parens(&c.callee) {
                Expression::Identifier(id) => {
                    id.name == "Optional"
                        || self.imported_name(file, id).as_deref() == Some("Optional")
                }
                Expression::StaticMemberExpression(m) => m.property.name == "Optional",
                _ => false,
            }
        })
    }
    /// `client.<key>` for a key that is not the library's own: the method
    /// `key` of the project's subclass of the client, when exactly one
    /// class that extends it, or might (a heritage that is no plain name),
    /// declares a member of that name, it is a plain method with a body,
    /// and no code assigns a property of that name (a prototype patch) or
    /// may write any field of a class in that class's line;
    /// `this` is the client it is called on. Anything else (a field, an
    /// injected dependency, a getter, an abstract or ambiguous method) is a
    /// value the extractor does not follow that may reach the database.
    pub(super) fn client_subclass_member(&mut self, h: Handle, key: &str) -> Value<'a> {
        let lost = || Value::Reaching(Rc::new(vec![Value::Db(h)]));
        if self.p.data.client_member(&self.p.schema, key) {
            return Value::Unknown;
        }
        let field_dirty = self.writes.writes_field(key);
        if field_dirty
            && (!matches!(h, Handle::Ambient | Handle::Client)
                || self.p.config.transactions.ambient.is_empty()
                || self.p.config.transactions.wrappers.is_empty())
        {
            return lost();
        }
        let mut found = Vec::new();
        for i in 0..self.classes.all.len() {
            let class = self.classes.all[i];
            let maybe_client = match class
                .class
                .heritage
                .as_ref()
                .map(|h| strip_parens(&h.expression))
            {
                None => false,
                Some(Expression::Identifier(_)) => self.extends_client(class),
                Some(_) => true,
            };
            if !maybe_client {
                continue;
            }
            for element in &class.class.body.body {
                let named = match element {
                    ClassElement::MethodDefinition(m) => {
                        m.key.is_specific_static_name(key)
                            || is_dynamic_property_key(&m.key)
                            || (m.kind == MethodDefinitionKind::Constructor
                                && m.value.params.items.iter().any(|p| {
                                    p.has_modifier()
                                        && p.pattern
                                            .get_binding_identifier()
                                            .is_some_and(|id| id.name == key)
                                }))
                    }
                    ClassElement::PropertyDefinition(p) => {
                        p.key.is_specific_static_name(key) || is_dynamic_property_key(&p.key)
                    }
                    ClassElement::AccessorProperty(p) => {
                        p.key.is_specific_static_name(key) || is_dynamic_property_key(&p.key)
                    }
                    ClassElement::TSIndexSignature(_) => true,
                    _ => false,
                };
                if named {
                    found.push((class, element));
                }
            }
        }
        let [(class, ClassElement::MethodDefinition(m))] = found.as_slice() else {
            return if found.is_empty() && !field_dirty {
                Value::Unknown
            } else {
                lost()
            };
        };
        if m.r#static || m.kind != MethodDefinitionKind::Method || m.value.body.is_none() {
            return lost();
        }
        if field_dirty || self.field_written(key, *class) {
            let is_ambient_wrapper = matches!(h, Handle::Ambient | Handle::Client)
                && self
                    .wrapper_name(Some(&format!("{}.{key}", class.name())))
                    .is_some()
                && m.decorators.is_empty()
                && self.ambient_wrapper_method_unwritten(*class, key);
            if !is_ambient_wrapper {
                return lost();
            }
        }
        class_method(*class, &m.value, Value::Db(h), Some(key))
    }

    /// Soundness audit proving that method `key` on a `PrismaClient` subclass
    /// `class` declared in `[transactions] ambient` cannot be overwritten or
    /// hijacked at run time despite unrelated dynamic writes (`writes.dynamic` /
    /// `writes.any_field`) or a safe `return new Proxy(this, { get })` in
    /// `class`'s constructor (#213).
    pub(super) fn ambient_wrapper_method_unwritten(
        &mut self,
        class: ClassRef<'a>,
        key: &str,
    ) -> bool {
        let Some(class_id) = &class.class.id else {
            return false;
        };
        let class_name = class_id.name.as_str();
        if !self
            .p
            .config
            .transactions
            .ambient
            .iter()
            .any(|a| a == class_name)
            || !self.extends_client(class)
        {
            return false;
        }
        let Some(class_sym) = class_id.symbol_id.get() else {
            return false;
        };
        let class_sem = &self.p.files[class.file].semantic;
        if class_sem.scoping().symbol_redeclarations(class_sym).len() > 1 {
            return false;
        }
        if self.is_mutated(class.file, class_sym) {
            return false;
        }
        if !class
            .class
            .decorators
            .iter()
            .all(|d| self.is_safe_ambient_class_decorator(class.file, d))
        {
            return false;
        }
        // No project class may extend this ambient client subclass.
        for i in 0..self.classes.all.len() {
            let other = self.classes.all[i];
            if other.key() != class.key() && self.descends(other, class) {
                return false;
            }
        }
        // Reject any accessor named `key` or any DB-tainted write to `key`/class.
        if self.writes.accessor(key)
            || self.process_db.written_props.contains(key)
            || self.shared_db.props.contains(key)
            || self.process_db.written_any_prop
            || self.shared_db.any_prop
            || self.class_field_db_written(class, Some(key), false)
            || self.class_field_db_written(class, Some(key), true)
        {
            return false;
        }
        // Audit `class`'s own body: constructor may only write non-`key` static
        // fields on `this` and optionally return `this` or a verified read-only
        // `get`-trap `new Proxy(this, { get })`; other members may not write
        // `this[key]`, write `this` dynamically, read `__proto__`/`constructor`/
        // `prototype`, or hand `this` out.
        let Some(proxy_span) = audit_ambient_class_body(self, class, class_sym, key) else {
            return false;
        };
        // Compute the project-wide transitive closure of classes holding
        // `class` (e.g. `OrdersRepo -> OrdersService -> OrdersController`).
        let Some(tracked) = self.collect_tracked_holders(class, class_sym) else {
            return false;
        };
        // Every runtime value reference to `class` (and every transitive holder
        // class) across the project must stay inside verified `@nestjs/common`
        // Every runtime value reference to `class` (and every transitive holder
        // class) across the project must stay inside verified `@nestjs/common`
        // `@Module` array literals, `@Inject(Class)`, `new Class(...)` (checked
        // below), or read-only `Class.prototype` inside `class`'s own verified
        // constructor proxy. Also collect every `@Module` class registering any
        // tracked class so `Reflect.getMetadata('providers', Mod)` or computed
        // access on the module class is rejected.
        let mut ctor_new_spans: HashMap<FileId, Vec<(Span, ClassSym)>> = HashMap::new();
        let mut module_classes: HashSet<ClassSym> = HashSet::new();
        for &(cls_file, cls_sym) in &tracked.classes {
            let is_primary = (cls_file, cls_sym) == (class.file, class_sym);
            let cls_sem = &self.p.files[cls_file].semantic;
            if cls_sem.scoping().symbol_redeclarations(cls_sym).len() > 1
                || self.is_mutated(cls_file, cls_sym)
            {
                return false;
            }
            if !is_primary
                && let Some(&cref) = tracked.class_refs.get(&(cls_file, cls_sym))
                && !self.holder_class_decorators_safe(cref)
            {
                return false;
            }
            let Some(class_refs) = self.module_references(cls_file, cls_sym) else {
                return false;
            };
            for (at, node) in class_refs {
                let sem = &self.p.files[at].semantic;
                if let Some(maybe_mod) = safe_ambient_class_ref(
                    self,
                    at,
                    node,
                    is_primary && at == class.file,
                    proxy_span,
                    is_primary,
                ) {
                    if let Some(mod_cls) = maybe_mod {
                        module_classes.insert(mod_cls);
                    }
                    if let Some(new_span) = new_expr_of_callee_node(sem, node) {
                        ctor_new_spans
                            .entry(at)
                            .or_default()
                            .push((new_span, (cls_file, cls_sym)));
                    }
                } else {
                    return false;
                }
            }
        }
        // Audit every `@Module` class registering a tracked class: it may only
        // be referenced inside `@Module({ imports/exports: [...] })` or
        // `NestFactory.create(Mod, ...)`.
        for &(mod_file, mod_sym) in &module_classes {
            let Some(mod_refs) = self.module_references(mod_file, mod_sym) else {
                return false;
            };
            for (at, node) in mod_refs {
                if !is_safe_module_class_ref(self, at, node) {
                    return false;
                }
            }
        }
        // Audit every imported `PrismaClient` and `AsyncLocalStorage` binding
        // across the project so `(PrismaClient as any)[p][k] = ...` and
        // `(AsyncLocalStorage as any)[p][r] = ...` fail closed.
        if !self.audit_runtime_base_imports() {
            return false;
        }
        // Whole-project AST audit: no concrete static write/delete of `key`, no
        // global eval/Function/globalThis/Reflect/Object/with/prototype hazards,
        // and no ambient client (or transitive holder) instance escaping.
        for (file, source) in self.p.files.iter().enumerate() {
            let sem = &source.semantic;
            let mut write_audit = AmbientMethodWriteAudit {
                sem,
                key,
                proxy_span: (file == class.file).then_some(proxy_span).flatten(),
                allowed_callee_spans: HashSet::new(),
                allowed_object_spans: HashSet::new(),
                unsafe_found: false,
            };
            write_audit.visit_program(source.program);
            if write_audit.unsafe_found {
                return false;
            }
            if !audit_ambient_instances_in_file(self, file, &tracked, ctor_new_spans.get(&file)) {
                return false;
            }
        }
        // Audit every holder class (direct and transitive) and its subclasses.
        for (&cls_id, fields) in &tracked.fields {
            let Some(&cls) = tracked.class_refs.get(&cls_id) else {
                return false;
            };
            let own_methods = tracked.methods.get(&cls_id).cloned().unwrap_or_default();
            let own_private_methods = collect_private_methods(cls.class);
            let own_non_holder_fields = collect_non_holder_fields(cls.class, fields);
            let mut audit = HolderClassAudit {
                ex: self,
                file: cls.file,
                fields,
                own_methods: &own_methods,
                own_private_methods: &own_private_methods,
                own_non_holder_fields: &own_non_holder_fields,
                tracked: &tracked,
                unsafe_found: false,
            };
            audit.visit_class(cls.class);
            if audit.unsafe_found {
                return false;
            }
        }
        true
    }

    fn is_nestjs_core_import(
        &self,
        file: FileId,
        expr: &'a Expression<'a>,
        expected: &str,
    ) -> bool {
        match strip_parens(expr) {
            Expression::Identifier(id) => self
                .symbol_of(file, id)
                .and_then(|s| self.p.files[file].imports.get(&s))
                .is_some_and(|imp| {
                    imp.specifier == "@nestjs/core"
                        && matches!(&imp.name, crate::project::ImportName::Named(n) if n == expected)
                }),
            _ => false,
        }
    }

    /// Strict positive allowlist for every decorator (class, method, property,
    /// accessor, and parameter including rest) on a transitive holder class.
    fn holder_class_decorators_safe(&self, cref: ClassRef<'a>) -> bool {
        let file = cref.file;
        let check_dec = |d: &'a Decorator<'a>, allowed: &[&str]| -> bool {
            let callee = match strip_parens(&d.expression) {
                Expression::CallExpression(c) => strip_parens(&c.callee),
                other => other,
            };
            allowed
                .iter()
                .any(|name| self.is_nestjs_common_import(file, callee, name))
        };
        const CLASS_DECS: &[&str] = &["Injectable", "Controller"];
        const METHOD_DECS: &[&str] = &[
            "Get", "Post", "Put", "Patch", "Delete", "Options", "Head", "All", "HttpCode",
            "Header", "Redirect",
        ];
        const PARAM_DECS: &[&str] = &[
            "Param",
            "Body",
            "Query",
            "Headers",
            "Req",
            "Res",
            "Ip",
            "HostParam",
            "UploadedFile",
            "UploadedFiles",
            "Inject",
            "Optional",
        ];
        const PROP_DECS: &[&str] = &["Inject", "Optional"];
        if !cref
            .class
            .decorators
            .iter()
            .all(|d| check_dec(d, CLASS_DECS))
        {
            return false;
        }
        for elem in &cref.class.body.body {
            match elem {
                ClassElement::MethodDefinition(m) => {
                    if !m.decorators.iter().all(|d| check_dec(d, METHOD_DECS)) {
                        return false;
                    }
                    for p in &m.value.params.items {
                        if !p.decorators.iter().all(|d| check_dec(d, PARAM_DECS)) {
                            return false;
                        }
                    }
                    if let Some(rest) = &m.value.params.rest
                        && !rest.decorators.iter().all(|d| check_dec(d, PARAM_DECS))
                    {
                        return false;
                    }
                }
                ClassElement::PropertyDefinition(p) => {
                    if !p.decorators.iter().all(|d| check_dec(d, PROP_DECS)) {
                        return false;
                    }
                }
                ClassElement::AccessorProperty(p) => {
                    if !p.decorators.iter().all(|d| check_dec(d, PROP_DECS)) {
                        return false;
                    }
                }
                ClassElement::StaticBlock(_) | ClassElement::TSIndexSignature(_) => {
                    return false;
                }
            }
        }
        true
    }

    /// Audits every `PrismaClient` and `AsyncLocalStorage` import binding across
    /// the project so neither constructor can be reached via computed bracket
    /// access or prototype mutation (`(PrismaClient as any)[p][k] = ...`,
    /// `(AsyncLocalStorage as any)[p][r] = ...`).
    fn audit_runtime_base_imports(&self) -> bool {
        for source in &self.p.files {
            let sem = &source.semantic;
            let nodes = sem.nodes();
            for (&sym, imp) in &source.imports {
                let is_prisma_client = matches!(
                    &imp.name,
                    crate::project::ImportName::Named(n) if n == "PrismaClient"
                );
                let is_als = matches!(imp.specifier.as_str(), "node:async_hooks" | "async_hooks")
                    && matches!(
                        &imp.name,
                        crate::project::ImportName::Named(n) if n == "AsyncLocalStorage"
                    );
                if !is_prisma_client && !is_als {
                    continue;
                }
                // Reject re-exporting `PrismaClient` or `AsyncLocalStorage` under
                // another module that could escape our per-file import scan.
                if source
                    .exports
                    .values()
                    .any(|e| matches!(e, crate::project::Export::Local(s) if *s == sym))
                {
                    return false;
                }
                for r in sem.scoping().get_resolved_references(sym) {
                    if !r.is_value() {
                        continue;
                    }
                    let node = r.node_id();
                    if new_expr_of_callee_node(sem, node).is_some() {
                        continue;
                    }
                    if is_prisma_client {
                        let span = nodes.kind(node).span();
                        let is_extends = matches!(
                            nodes.parent_kind(node),
                            AstKind::Class(c)
                                if c.heritage
                                    .as_ref()
                                    .is_some_and(|h| h.expression.span() == span)
                        );
                        if is_extends {
                            continue;
                        }
                    }
                    return false;
                }
            }
        }
        true
    }

    fn is_nestjs_common_import(
        &self,
        file: FileId,
        expr: &'a Expression<'a>,
        expected: &str,
    ) -> bool {
        match strip_parens(expr) {
            Expression::Identifier(id) => self
                .symbol_of(file, id)
                .and_then(|s| self.p.files[file].imports.get(&s))
                .is_some_and(|imp| {
                    imp.specifier == "@nestjs/common"
                        && matches!(&imp.name, crate::project::ImportName::Named(n) if n == expected)
                }),
            _ => false,
        }
    }

    fn is_safe_ambient_class_decorator(&self, file: FileId, d: &'a Decorator<'a>) -> bool {
        let callee = match strip_parens(&d.expression) {
            Expression::CallExpression(c) => strip_parens(&c.callee),
            other => other,
        };
        self.is_nestjs_common_import(file, callee, "Injectable")
    }

    /// Computes the transitive closure of classes holding an instance of
    /// `ambient_class` (direct or through intermediate services/controllers).
    /// Returns `None` (fail closed) if a holder class is anonymous or uses a
    /// computed field name or destructuring constructor parameter for a tracked
    /// class.
    fn collect_tracked_holders(
        &mut self,
        ambient_class: ClassRef<'a>,
        ambient_sym: SymbolId,
    ) -> Option<TrackedHolders<'a>> {
        let mut classes: HashSet<ClassSym> = HashSet::new();
        let mut class_refs: HashMap<ClassSym, ClassRef<'a>> = HashMap::new();
        let mut fields: HashMap<ClassSym, HolderFields> = HashMap::new();
        classes.insert((ambient_class.file, ambient_sym));
        class_refs.insert((ambient_class.file, ambient_sym), ambient_class);

        loop {
            let mut changed = false;
            for i in 0..self.classes.all.len() {
                let c = self.classes.all[i];
                let mut found_fields: Vec<(String, Option<(FileId, SymbolId)>)> = Vec::new();
                for elem in &c.class.body.body {
                    match elem {
                        ClassElement::PropertyDefinition(p) => {
                            let matched = self.field_matches_tracked(
                                c.file,
                                p.type_annotation.as_deref(),
                                &p.decorators,
                                &classes,
                            );
                            if let Some(target) = matched {
                                if is_dynamic_property_key(&p.key) {
                                    return None;
                                }
                                let name = super::key_name(&p.key)?;
                                found_fields.push((name, target));
                            }
                        }
                        ClassElement::AccessorProperty(p) => {
                            let matched = self.field_matches_tracked(
                                c.file,
                                p.type_annotation.as_deref(),
                                &p.decorators,
                                &classes,
                            );
                            if let Some(target) = matched {
                                if is_dynamic_property_key(&p.key) {
                                    return None;
                                }
                                let name = super::key_name(&p.key)?;
                                found_fields.push((name, target));
                            }
                        }
                        ClassElement::MethodDefinition(m)
                            if m.kind == MethodDefinitionKind::Constructor =>
                        {
                            for p in &m.value.params.items {
                                if !p.has_modifier() {
                                    continue;
                                }
                                let matched = self.field_matches_tracked(
                                    c.file,
                                    p.type_annotation.as_deref(),
                                    &p.decorators,
                                    &classes,
                                );
                                if let Some(target) = matched {
                                    let id = p.pattern.get_binding_identifier()?;
                                    found_fields.push((id.name.as_str().to_owned(), target));
                                }
                            }
                        }
                        _ => {}
                    }
                }
                if found_fields.is_empty() {
                    continue;
                }
                let sym = c.class.id.as_ref()?.symbol_id.get()?;
                let cls_id = (c.file, sym);
                if classes.insert(cls_id) {
                    changed = true;
                }
                class_refs.entry(cls_id).or_insert(c);
                let entry = fields.entry(cls_id).or_default();
                for (name, target) in &found_fields {
                    match entry.get_mut(name) {
                        None => {
                            entry.insert(name.clone(), *target);
                            changed = true;
                        }
                        Some(existing) if *existing != *target => {
                            *existing = None;
                            changed = true;
                        }
                        Some(_) => {}
                    }
                }
                // Propagate holder fields to any subclass of `c`.
                for j in 0..self.classes.all.len() {
                    let sub = self.classes.all[j];
                    if sub.key() != c.key() && self.descends(sub, c) {
                        let sub_sym = sub.class.id.as_ref()?.symbol_id.get()?;
                        let sub_id = (sub.file, sub_sym);
                        if classes.insert(sub_id) {
                            changed = true;
                        }
                        class_refs.entry(sub_id).or_insert(sub);
                        let sub_entry = fields.entry(sub_id).or_default();
                        for (name, target) in &found_fields {
                            match sub_entry.get_mut(name) {
                                None => {
                                    sub_entry.insert(name.clone(), *target);
                                    changed = true;
                                }
                                Some(existing) if *existing != *target => {
                                    *existing = None;
                                    changed = true;
                                }
                                Some(_) => {}
                            }
                        }
                    }
                }
            }
            if !changed {
                break;
            }
        }
        let mut methods: HashMap<ClassSym, HashSet<String>> = HashMap::new();
        for (&cls_id, &cref) in &class_refs {
            let mut ms = HashSet::new();
            let mut cur = Some(cref);
            let mut depth = 0usize;
            while let Some(c) = cur {
                if depth > 16 {
                    break;
                }
                for elem in &c.class.body.body {
                    if let ClassElement::MethodDefinition(m) = elem
                        && !m.r#static
                        && m.kind == MethodDefinitionKind::Method
                        && let Some(sn) = m.key.static_name()
                        && let Some(name) = sn.as_str()
                    {
                        ms.insert(name.to_owned());
                    }
                }
                cur = self.super_class(c);
                depth += 1;
            }
            methods.insert(cls_id, ms);
        }
        Some(TrackedHolders {
            primary: (ambient_class.file, ambient_sym),
            classes,
            class_refs,
            fields,
            methods,
        })
    }

    fn field_matches_tracked(
        &self,
        file: FileId,
        ty: Option<&'a TSTypeAnnotation<'a>>,
        decorators: &'a [Decorator<'a>],
        targets: &HashSet<(FileId, SymbolId)>,
    ) -> Option<Option<(FileId, SymbolId)>> {
        let from_ty =
            ty.and_then(|t| self.type_matches_tracked(file, &t.type_annotation, targets, 0));
        let from_dec = self.decorators_inject_tracked(file, decorators, targets);
        merge_tracked_match(from_ty, from_dec)
    }

    /// Whether `ty` refers to any class in `targets` (unwrapping type aliases,
    /// unions, intersections, parenthesized, readonly/operator, arrays, tuples,
    /// utility types like `Readonly<DbService>`, inline type literals, etc.).
    /// Returns `None` if no match, `Some(Some(c))` if uniquely `c`, or
    /// `Some(None)` if multiple tracked classes or depth limit hit.
    fn type_matches_tracked(
        &self,
        file: FileId,
        ty: &'a TSType<'a>,
        targets: &HashSet<(FileId, SymbolId)>,
        depth: u32,
    ) -> Option<Option<(FileId, SymbolId)>> {
        if depth > 8 {
            return Some(None);
        }
        match ty {
            TSType::TSTypeReference(r) => {
                let mut acc: Option<Option<(FileId, SymbolId)>> = None;
                if let TSTypeName::IdentifierReference(id) = &r.type_name
                    && let Some(decl) = self.declaration_through_barrels(file, id)
                {
                    if targets.contains(&decl) {
                        acc = merge_tracked_match(acc, Some(Some(decl)));
                    } else if let AstKind::TSTypeAliasDeclaration(alias) = self.p.files[decl.0]
                        .semantic
                        .symbol_declaration(decl.1)
                        .kind()
                    {
                        let inner = self.type_matches_tracked(
                            decl.0,
                            &alias.type_annotation,
                            targets,
                            depth + 1,
                        );
                        acc = merge_tracked_match(acc, inner);
                    }
                }
                if let Some(args) = &r.type_arguments {
                    for param in &args.params {
                        let inner = self.type_matches_tracked(file, param, targets, depth + 1);
                        acc = merge_tracked_match(acc, inner);
                    }
                }
                acc
            }
            TSType::TSUnionType(u) => {
                let mut acc = None;
                for t in &u.types {
                    acc = merge_tracked_match(
                        acc,
                        self.type_matches_tracked(file, t, targets, depth + 1),
                    );
                }
                acc
            }
            TSType::TSIntersectionType(i) => {
                let mut acc = None;
                for t in &i.types {
                    acc = merge_tracked_match(
                        acc,
                        self.type_matches_tracked(file, t, targets, depth + 1),
                    );
                }
                acc
            }
            TSType::TSParenthesizedType(p) => {
                self.type_matches_tracked(file, &p.type_annotation, targets, depth + 1)
            }
            TSType::TSTypeOperatorType(o) => {
                self.type_matches_tracked(file, &o.type_annotation, targets, depth + 1)
            }
            TSType::TSArrayType(a) => {
                self.type_matches_tracked(file, &a.element_type, targets, depth + 1)
            }
            TSType::TSTupleType(t) => {
                let mut acc = None;
                for el in &t.element_types {
                    let inner = match el {
                        TSTupleElement::TSOptionalType(o) => {
                            self.type_matches_tracked(file, &o.type_annotation, targets, depth + 1)
                        }
                        TSTupleElement::TSRestType(r) => {
                            self.type_matches_tracked(file, &r.type_annotation, targets, depth + 1)
                        }
                        TSTupleElement::TSNamedTupleMember(m) => match &m.element_type {
                            TSTupleElement::TSOptionalType(o) => self.type_matches_tracked(
                                file,
                                &o.type_annotation,
                                targets,
                                depth + 1,
                            ),
                            TSTupleElement::TSRestType(r) => self.type_matches_tracked(
                                file,
                                &r.type_annotation,
                                targets,
                                depth + 1,
                            ),
                            other => other.as_ts_type().and_then(|inner| {
                                self.type_matches_tracked(file, inner, targets, depth + 1)
                            }),
                        },
                        other => other.as_ts_type().and_then(|inner| {
                            self.type_matches_tracked(file, inner, targets, depth + 1)
                        }),
                    };
                    acc = merge_tracked_match(acc, inner);
                }
                acc
            }
            TSType::TSTypeLiteral(lit) => {
                let mut acc = None;
                for m in &lit.members {
                    let inner = match m {
                        oxc_ast::ast::TSSignature::TSPropertySignature(p) => {
                            p.type_annotation.as_deref().and_then(|t| {
                                self.type_matches_tracked(
                                    file,
                                    &t.type_annotation,
                                    targets,
                                    depth + 1,
                                )
                            })
                        }
                        oxc_ast::ast::TSSignature::TSIndexSignature(i) => self
                            .type_matches_tracked(
                                file,
                                &i.type_annotation.type_annotation,
                                targets,
                                depth + 1,
                            ),
                        _ => None,
                    };
                    acc = merge_tracked_match(acc, inner);
                }
                acc
            }
            TSType::TSIndexedAccessType(i) => {
                let a = self.type_matches_tracked(file, &i.object_type, targets, depth + 1);
                let b = self.type_matches_tracked(file, &i.index_type, targets, depth + 1);
                merge_tracked_match(a, b)
            }
            TSType::TSConditionalType(c) => {
                let a = self.type_matches_tracked(file, &c.true_type, targets, depth + 1);
                let b = self.type_matches_tracked(file, &c.false_type, targets, depth + 1);
                merge_tracked_match(a, b)
            }
            TSType::TSTypeQuery(q) => {
                if let TSTypeQueryExprName::IdentifierReference(id) = &q.expr_name
                    && let Some(decl) = self.declaration_through_barrels(file, id)
                    && targets.contains(&decl)
                {
                    return Some(Some(decl));
                }
                None
            }
            _ => None,
        }
    }

    /// Whether `decorators` contain `@Inject(target)` for any class in `targets`.
    fn decorators_inject_tracked(
        &self,
        file: FileId,
        decorators: &'a [Decorator<'a>],
        targets: &HashSet<(FileId, SymbolId)>,
    ) -> Option<Option<(FileId, SymbolId)>> {
        let mut acc = None;
        for d in decorators {
            let Expression::CallExpression(c) = strip_parens(&d.expression) else {
                continue;
            };
            let is_inject = match strip_parens(&c.callee) {
                Expression::Identifier(id) => {
                    id.name == "Inject" || self.imported_name(file, id).as_deref() == Some("Inject")
                }
                Expression::StaticMemberExpression(m) => m.property.name == "Inject",
                _ => false,
            };
            if !is_inject {
                continue;
            }
            for a in &c.arguments {
                if let Some(Expression::Identifier(id)) = a.as_expression().map(strip_parens)
                    && let Some(decl) = self.declaration_through_barrels(file, id)
                    && targets.contains(&decl)
                {
                    acc = merge_tracked_match(acc, Some(Some(decl)));
                }
            }
        }
        acc
    }
}

fn merge_tracked_match(
    a: Option<Option<(FileId, SymbolId)>>,
    b: Option<Option<(FileId, SymbolId)>>,
) -> Option<Option<(FileId, SymbolId)>> {
    match (a, b) {
        (None, other) | (other, None) => other,
        (Some(Some(x)), Some(Some(y))) if x == y => Some(Some(x)),
        _ => Some(None),
    }
}

type ClassSym = (FileId, SymbolId);
type HolderFields = HashMap<String, Option<ClassSym>>;

struct TrackedHolders<'a> {
    primary: ClassSym,
    classes: HashSet<ClassSym>,
    class_refs: HashMap<ClassSym, ClassRef<'a>>,
    fields: HashMap<ClassSym, HolderFields>,
    methods: HashMap<ClassSym, HashSet<String>>,
}

fn is_object_prototype_prop(prop: &str) -> bool {
    matches!(
        prop,
        "__proto__"
            | "constructor"
            | "prototype"
            | "valueOf"
            | "toString"
            | "toLocaleString"
            | "hasOwnProperty"
            | "isPrototypeOf"
            | "propertyIsEnumerable"
            | "__defineGetter__"
            | "__defineSetter__"
            | "__lookupGetter__"
            | "__lookupSetter__"
    )
}

fn collect_declared_methods(class: &oxc_ast::ast::Class<'_>) -> HashSet<String> {
    let mut out = HashSet::new();
    for elem in &class.body.body {
        if let ClassElement::MethodDefinition(m) = elem
            && !m.r#static
            && m.kind == MethodDefinitionKind::Method
            && let Some(sn) = m.key.static_name()
            && let Some(name) = sn.as_str()
        {
            out.insert(name.to_owned());
        }
    }
    out
}

fn collect_private_methods(class: &oxc_ast::ast::Class<'_>) -> HashSet<String> {
    let mut out = HashSet::new();
    for elem in &class.body.body {
        if let ClassElement::MethodDefinition(m) = elem
            && !m.r#static
            && m.kind == MethodDefinitionKind::Method
            && let oxc_ast::ast::PropertyKey::PrivateIdentifier(p) = &m.key
        {
            out.insert(p.name.as_str().to_owned());
        }
    }
    out
}

fn collect_non_holder_fields(
    class: &oxc_ast::ast::Class<'_>,
    holder_fields: &HolderFields,
) -> HashSet<String> {
    let mut out = HashSet::new();
    for elem in &class.body.body {
        match elem {
            ClassElement::PropertyDefinition(p) if !p.r#static => {
                if let Some(sn) = p.key.static_name()
                    && let Some(name) = sn.as_str()
                    && !holder_fields.contains_key(name)
                {
                    out.insert(name.to_owned());
                }
            }
            ClassElement::MethodDefinition(m) if m.kind == MethodDefinitionKind::Constructor => {
                for p in &m.value.params.items {
                    if p.has_modifier()
                        && let Some(id) = p.pattern.get_binding_identifier()
                        && !holder_fields.contains_key(id.name.as_str())
                    {
                        out.insert(id.name.as_str().to_owned());
                    }
                }
            }
            _ => {}
        }
    }
    out
}

fn is_direct_call_callee(sem: &Semantic<'_>, member_span: Span) -> bool {
    let nodes = sem.nodes();
    let Some(node_id) = nodes.iter().find_map(|n| {
        matches!(
            n.kind(),
            AstKind::StaticMemberExpression(m) if m.span == member_span
        )
        .then(|| n.id())
    }) else {
        return true; // fail closed if node cannot be located
    };
    let mut cur = node_id;
    let mut parent = nodes.parent_id(cur);
    while matches!(
        nodes.kind(parent),
        AstKind::ParenthesizedExpression(_)
            | AstKind::TSNonNullExpression(_)
            | AstKind::TSAsExpression(_)
            | AstKind::TSSatisfiesExpression(_)
            | AstKind::TSTypeAssertion(_)
            | AstKind::ChainExpression(_)
    ) {
        cur = parent;
        parent = nodes.parent_id(cur);
    }
    let span = nodes.kind(cur).span();
    matches!(nodes.kind(parent), AstKind::CallExpression(c) if c.callee.span() == span)
}

/// Audits `class`'s own body for `ambient_wrapper_method_unwritten`. Returns
/// `Some(proxy_span)` (`Some(Some(span))` if the constructor returns a verified
/// read-only `new Proxy(this, { get })`, `Some(None)` if it does not return a
/// proxy), or `None` if anything in `class` may overwrite `key` or leak `this`.
fn audit_ambient_class_body<'p, 'a>(
    ex: &Extractor<'p, 'a>,
    class_ref: ClassRef<'a>,
    class_sym: SymbolId,
    key: &str,
) -> Option<Option<Span>> {
    let own_methods = collect_declared_methods(class_ref.class);
    let own_private_methods = collect_private_methods(class_ref.class);
    let own_fields = collect_non_holder_fields(class_ref.class, &HashMap::new());
    let mut proxy_span: Option<Span> = None;
    for element in &class_ref.class.body.body {
        match element {
            ClassElement::MethodDefinition(m) if m.kind == MethodDefinitionKind::Constructor => {
                if !m.decorators.is_empty()
                    || m.value
                        .params
                        .items
                        .iter()
                        .any(|p| !p.decorators.is_empty())
                    || m.value
                        .params
                        .rest
                        .as_ref()
                        .is_some_and(|r| !r.decorators.is_empty())
                {
                    return None;
                }
                let mut audit = AmbientClassThisAudit {
                    ex,
                    file: class_ref.file,
                    client_class: class_ref,
                    class_sym,
                    key,
                    own_methods: &own_methods,
                    own_private_methods: &own_private_methods,
                    own_fields: &own_fields,
                    in_constructor: true,
                    in_static: false,
                    proxy_span: None,
                    unsafe_found: false,
                };
                audit.visit_formal_parameters(&m.value.params);
                if audit.unsafe_found {
                    return None;
                }
                if let Some(body) = &m.value.body {
                    for stmt in &body.statements {
                        audit.visit_statement(stmt);
                        if audit.unsafe_found {
                            return None;
                        }
                    }
                }
                proxy_span = audit.proxy_span;
            }
            ClassElement::MethodDefinition(m) => {
                if !m.decorators.is_empty()
                    || is_dynamic_property_key(&m.key)
                    || m.kind != MethodDefinitionKind::Method
                    || m.value
                        .params
                        .items
                        .iter()
                        .any(|p| !p.decorators.is_empty())
                    || m.value
                        .params
                        .rest
                        .as_ref()
                        .is_some_and(|r| !r.decorators.is_empty())
                {
                    return None;
                }
                let mut audit = AmbientClassThisAudit {
                    ex,
                    file: class_ref.file,
                    client_class: class_ref,
                    class_sym,
                    key,
                    own_methods: &own_methods,
                    own_private_methods: &own_private_methods,
                    own_fields: &own_fields,
                    in_constructor: false,
                    in_static: m.r#static,
                    proxy_span: None,
                    unsafe_found: false,
                };
                audit.visit_formal_parameters(&m.value.params);
                if audit.unsafe_found {
                    return None;
                }
                if let Some(body) = &m.value.body {
                    for stmt in &body.statements {
                        audit.visit_statement(stmt);
                        if audit.unsafe_found {
                            return None;
                        }
                    }
                }
            }
            ClassElement::PropertyDefinition(p) => {
                if !p.decorators.is_empty()
                    || is_dynamic_property_key(&p.key)
                    || p.key.is_specific_static_name(key)
                {
                    return None;
                }
                if let Some(val) = &p.value {
                    let mut audit = AmbientClassThisAudit {
                        ex,
                        file: class_ref.file,
                        client_class: class_ref,
                        class_sym,
                        key,
                        own_methods: &own_methods,
                        own_private_methods: &own_private_methods,
                        own_fields: &own_fields,
                        in_constructor: false,
                        in_static: p.r#static,
                        proxy_span: None,
                        unsafe_found: false,
                    };
                    audit.visit_expression(val);
                    if audit.unsafe_found {
                        return None;
                    }
                }
            }
            // Reject `static { ... }`, `accessor`, `TSIndexSignature`, etc.
            _ => return None,
        }
    }
    Some(proxy_span)
}

/// Checks uses of `this` (and constructor returns) inside an ambient client
/// subclass's body.
struct AmbientClassThisAudit<'x, 'p, 'a> {
    ex: &'x Extractor<'p, 'a>,
    file: FileId,
    client_class: ClassRef<'a>,
    class_sym: SymbolId,
    key: &'x str,
    own_methods: &'x HashSet<String>,
    own_private_methods: &'x HashSet<String>,
    own_fields: &'x HashSet<String>,
    in_constructor: bool,
    in_static: bool,
    proxy_span: Option<Span>,
    unsafe_found: bool,
}

impl<'a> Visit<'a> for AmbientClassThisAudit<'_, '_, 'a> {
    fn visit_return_statement(&mut self, it: &oxc_ast::ast::ReturnStatement<'a>) {
        if self.in_constructor {
            let Some(arg) = &it.argument else {
                // Bare `return;` in constructor returns `this`.
                return;
            };
            match strip_parens(arg) {
                Expression::ThisExpression(_) => return,
                Expression::NewExpression(n)
                    if is_safe_ambient_proxy_new(
                        self.ex,
                        self.file,
                        self.client_class,
                        self.class_sym,
                        n,
                    ) =>
                {
                    if self.proxy_span.is_some() {
                        self.unsafe_found = true;
                        return;
                    }
                    self.proxy_span = Some(n.span);
                    return;
                }
                _ => {
                    // Returning any other expression from a constructor can
                    // replace `this` with an arbitrary object.
                    self.unsafe_found = true;
                    return;
                }
            }
        }
        walk::walk_return_statement(self, it);
    }

    fn visit_assignment_expression(&mut self, it: &AssignmentExpression<'a>) {
        if !self.in_static
            && let Some(simple) = it.left.as_simple_assignment_target()
            && let Some(m) = simple_target_member(simple)
            && matches!(strip_parens(m.object()), Expression::ThisExpression(_))
        {
            match m.static_property_name().and_then(|n| n.as_str()) {
                Some(prop)
                    if prop != self.key
                        && prop != "__proto__"
                        && prop != "prototype"
                        && prop != "constructor" =>
                {
                    // Writing a different static field on `this` is safe; still visit RHS.
                    self.visit_expression(&it.right);
                    return;
                }
                _ => {
                    self.unsafe_found = true;
                    return;
                }
            }
        }
        walk::walk_assignment_expression(self, it);
    }

    fn visit_update_expression(&mut self, it: &UpdateExpression<'a>) {
        if !self.in_static
            && let Some(m) = simple_target_member(&it.argument)
            && matches!(strip_parens(m.object()), Expression::ThisExpression(_))
        {
            match m.static_property_name().and_then(|n| n.as_str()) {
                Some(prop)
                    if prop != self.key
                        && prop != "__proto__"
                        && prop != "prototype"
                        && prop != "constructor" =>
                {
                    return;
                }
                _ => {
                    self.unsafe_found = true;
                    return;
                }
            }
        }
        walk::walk_update_expression(self, it);
    }

    fn visit_unary_expression(&mut self, it: &UnaryExpression<'a>) {
        if it.operator == UnaryOperator::Delete
            && let Some(m) = strip_parens(&it.argument).as_member_expression()
            && matches!(strip_parens(m.object()), Expression::ThisExpression(_))
        {
            self.unsafe_found = true;
            return;
        }
        walk::walk_unary_expression(self, it);
    }

    fn visit_member_expression(&mut self, it: &MemberExpression<'a>) {
        if matches!(strip_parens(it.object()), Expression::ThisExpression(_)) {
            if self.in_static {
                self.unsafe_found = true;
                return;
            }
            let sem = &self.ex.p.files[self.file].semantic;
            match it {
                MemberExpression::StaticMemberExpression(s) => {
                    let prop = s.property.name.as_str();
                    if is_object_prototype_prop(prop) {
                        self.unsafe_found = true;
                        return;
                    }
                    let is_method_or_client = self.own_methods.contains(prop)
                        || self
                            .ex
                            .p
                            .data
                            .model_accessor(&self.ex.p.schema, prop)
                            .is_some()
                        || self.ex.p.data.client_member(&self.ex.p.schema, prop)
                        || matches!(prop, "$connect" | "$disconnect" | "$transaction");
                    if !is_method_or_client
                        && (!self.own_fields.contains(prop) || is_direct_call_callee(sem, s.span))
                    {
                        self.unsafe_found = true;
                    }
                    return;
                }
                MemberExpression::PrivateFieldExpression(p) => {
                    let name = p.field.name.as_str();
                    if !self.own_private_methods.contains(name) {
                        self.unsafe_found = true;
                    }
                    return;
                }
                MemberExpression::ComputedMemberExpression(_) => {
                    self.unsafe_found = true;
                    return;
                }
            }
        }
        walk::walk_member_expression(self, it);
    }

    fn visit_this_expression(&mut self, _: &oxc_ast::ast::ThisExpression) {
        // Any bare `this` outside a safe static member read, non-`key` static
        // field write, or the verified constructor `return this` / `return new
        // Proxy(this, ...)` fails closed.
        self.unsafe_found = true;
    }

    fn visit_function(&mut self, _: &Function<'a>, _: oxc_semantic::ScopeFlags) {
        // Reject any nested `function` expression/declaration inside the class
        // (e.g. `private patch = function (this: any) { this[k] = ... }`).
        self.unsafe_found = true;
    }

    fn visit_arrow_function_expression(&mut self, it: &oxc_ast::ast::ArrowFunctionExpression<'a>) {
        let saved = self.in_constructor;
        self.in_constructor = false;
        walk::walk_arrow_function_expression(self, it);
        self.in_constructor = saved;
    }
}

/// Span of `class`'s constructor `return new Proxy(this, { get })` when the
/// constructor returns a verified read-only `get`-trap proxy.
pub(super) fn safe_ambient_proxy_span<'p, 'a>(
    ex: &Extractor<'p, 'a>,
    class_ref: ClassRef<'a>,
) -> Option<Span> {
    let class_sym = class_ref.class.id.as_ref()?.symbol_id.get()?;
    for element in &class_ref.class.body.body {
        if let ClassElement::MethodDefinition(m) = element
            && m.kind == MethodDefinitionKind::Constructor
            && let Some(body) = &m.value.body
        {
            for stmt in &body.statements {
                if let Statement::ReturnStatement(r) = stmt
                    && let Some(arg) = &r.argument
                    && let Expression::NewExpression(n) = strip_parens(arg)
                    && is_safe_ambient_proxy_new(ex, class_ref.file, class_ref, class_sym, n)
                {
                    return Some(n.span);
                }
            }
        }
    }
    None
}

/// Checks whether `new Proxy(this, { get(target, prop, receiver?) { ... } })`
/// is a read-only `get`-trap proxy that can ONLY forward property reads from
/// `target` or the verified ambient `AsyncLocalStorage` transaction client,
/// bound only to `target`, that active client, or `receiver`.
fn is_safe_ambient_proxy_new<'p, 'a>(
    ex: &Extractor<'p, 'a>,
    file: FileId,
    client_class: ClassRef<'a>,
    class_sym: SymbolId,
    n: &'a NewExpression<'a>,
) -> bool {
    let sem = &ex.p.files[file].semantic;
    if !is_unshadowed_global(sem, &n.callee, "Proxy") {
        return false;
    }
    let [arg0, arg1] = n.arguments.as_slice() else {
        return false;
    };
    let Some(target_arg) = arg0.as_expression() else {
        return false;
    };
    if !matches!(strip_parens(target_arg), Expression::ThisExpression(_)) {
        return false;
    }
    let Some(Expression::ObjectExpression(handler)) = arg1.as_expression().map(strip_parens) else {
        return false;
    };
    if handler.properties.len() != 1 {
        return false;
    }
    let (params, body_stmts, body_expr) = match &handler.properties[0] {
        ObjectPropertyKind::MethodProperty(m)
            if m.kind == oxc_ast::ast::ObjectMethodKind::Method
                && m.key.is_specific_static_name("get") =>
        {
            if m.value.r#async || m.value.generator {
                return false;
            }
            let Some(b) = &m.value.body else {
                return false;
            };
            (&m.value.params, Some(b.statements.as_slice()), None)
        }
        ObjectPropertyKind::ObjectProperty(prop) if prop.key.is_specific_static_name("get") => {
            match strip_parens(&prop.value) {
                Expression::FunctionExpression(f) => {
                    if f.r#async || f.generator {
                        return false;
                    }
                    let Some(b) = &f.body else {
                        return false;
                    };
                    (&f.params, Some(b.statements.as_slice()), None)
                }
                Expression::ArrowFunctionExpression(a) => {
                    if a.r#async {
                        return false;
                    }
                    match &a.body {
                        oxc_ast::ast::ArrowFunctionBody::FunctionBody(b) => {
                            (&a.params, Some(b.statements.as_slice()), None)
                        }
                        other => (&a.params, None, other.as_expression()),
                    }
                }
                _ => return false,
            }
        }
        _ => return false,
    };
    if params.rest.is_some() || !(2..=3).contains(&params.items.len()) {
        return false;
    }
    if params.items.iter().any(|p| p.initializer.is_some()) {
        return false;
    }
    let Some(target_sym) = params.items[0]
        .pattern
        .get_binding_identifier()
        .and_then(|id| id.symbol_id.get())
    else {
        return false;
    };
    let Some(prop_sym) = params.items[1]
        .pattern
        .get_binding_identifier()
        .and_then(|id| id.symbol_id.get())
    else {
        return false;
    };
    let receiver_sym = match params.items.get(2) {
        Some(p) => {
            let Some(s) = p
                .pattern
                .get_binding_identifier()
                .and_then(|id| id.symbol_id.get())
            else {
                return false;
            };
            Some(s)
        }
        None => None,
    };
    if sem.scoping().symbol_is_mutated(target_sym)
        || sem.scoping().symbol_is_mutated(prop_sym)
        || receiver_sym.is_some_and(|s| sem.scoping().symbol_is_mutated(s))
    {
        return false;
    }
    let mut safe_clients = HashSet::new();
    safe_clients.insert(target_sym);
    let mut audit = SafeProxyGetAudit {
        ex,
        file,
        client_class,
        class_sym,
        sem,
        prop_sym,
        receiver_sym,
        safe_stores: HashMap::new(),
        safe_clients,
        safe_values: HashSet::new(),
    };
    if let Some(stmts) = body_stmts {
        if !stmts.last().is_some_and(stmt_always_returns) {
            return false;
        }
        stmts.iter().all(|stmt| audit.check_stmt(stmt))
    } else if let Some(expr) = body_expr {
        audit.is_safe_return_expr(expr)
    } else {
        false
    }
}

fn stmt_always_returns(stmt: &Statement<'_>) -> bool {
    match stmt {
        Statement::ReturnStatement(r) => r.argument.is_some(),
        Statement::BlockStatement(b) => b.body.last().is_some_and(stmt_always_returns),
        Statement::IfStatement(i) => i
            .alternate
            .as_ref()
            .is_some_and(|alt| stmt_always_returns(&i.consequent) && stmt_always_returns(alt)),
        _ => false,
    }
}

/// Strict positive AST allowlist for a read-only ambient `Proxy` `get` trap.
/// Rejects every loop (`for`/`for..of`/`for..in`/`while`), `ExpressionStatement`,
/// `ObjectExpression`, `ArrayExpression`, coercion unary/binary op, and any
/// unverified call or property access.
struct SafeProxyGetAudit<'x, 'p, 'a> {
    ex: &'x Extractor<'p, 'a>,
    file: FileId,
    client_class: ClassRef<'a>,
    class_sym: SymbolId,
    sem: &'x Semantic<'a>,
    prop_sym: SymbolId,
    receiver_sym: Option<SymbolId>,
    /// Local `const store = TxContext.getStore()` -> expected `client_key` (`None` for bare store).
    safe_stores: HashMap<SymbolId, Option<String>>,
    /// Locals guaranteed to hold `target` or the verified active ambient tx client.
    safe_clients: HashSet<SymbolId>,
    /// Locals guaranteed to hold `Reflect.get(safe_client, prop, safe_receiver?)` or `safe_client[prop]`.
    safe_values: HashSet<SymbolId>,
}

impl<'a> SafeProxyGetAudit<'_, '_, 'a> {
    fn ref_sym(&self, e: &Expression<'_>) -> Option<SymbolId> {
        let Expression::Identifier(id) = strip_parens(e) else {
            return None;
        };
        id.reference_id
            .get()
            .and_then(|r| self.sem.scoping().get_reference(r).symbol_id())
    }

    fn is_prop_ident(&self, e: &Expression<'_>) -> bool {
        self.ref_sym(e) == Some(self.prop_sym)
    }

    fn is_own_class_prototype(&self, e: &Expression<'_>) -> bool {
        matches!(
            strip_parens(e),
            Expression::StaticMemberExpression(s)
                if s.property.name == "prototype" && self.ref_sym(&s.object) == Some(self.class_sym)
        )
    }

    fn verified_store_get_call(&self, e: &'a Expression<'a>) -> Option<Option<String>> {
        match strip_parens(e) {
            Expression::CallExpression(c) => {
                self.ex
                    .verified_proxy_store_get_call(self.file, self.client_class, c)
            }
            Expression::ChainExpression(ch) => match &ch.expression {
                ChainElement::CallExpression(c) => {
                    self.ex
                        .verified_proxy_store_get_call(self.file, self.client_class, c)
                }
                _ => None,
            },
            _ => None,
        }
    }

    fn check_stmt(&mut self, stmt: &'a Statement<'a>) -> bool {
        match stmt {
            Statement::BlockStatement(b) => b.body.iter().all(|s| self.check_stmt(s)),
            Statement::VariableDeclaration(d) => {
                if d.kind != VariableDeclarationKind::Const {
                    return false;
                }
                for decl in &d.declarations {
                    let BindingPattern::BindingIdentifier(id) = &decl.id else {
                        return false;
                    };
                    let Some(sym) = id.symbol_id.get() else {
                        return false;
                    };
                    if self.sem.scoping().symbol_is_mutated(sym) {
                        return false;
                    }
                    let Some(init) = &decl.init else {
                        return false;
                    };
                    let mut classified = false;
                    if let Some(ek) = self.verified_store_get_call(init) {
                        if ek.is_none() {
                            self.safe_clients.insert(sym);
                        }
                        self.safe_stores.insert(sym, ek);
                        classified = true;
                    }
                    if self.is_safe_client_expr(init) {
                        self.safe_clients.insert(sym);
                        classified = true;
                    }
                    if self.is_safe_return_expr(init) {
                        self.safe_values.insert(sym);
                        classified = true;
                    }
                    if !classified {
                        return false;
                    }
                }
                true
            }
            Statement::IfStatement(i) => {
                self.is_safe_cond(&i.test)
                    && self.check_stmt(&i.consequent)
                    && i.alternate.as_ref().is_none_or(|alt| self.check_stmt(alt))
            }
            Statement::ReturnStatement(r) => r
                .argument
                .as_ref()
                .is_some_and(|arg| self.is_safe_return_expr(arg)),
            _ => false,
        }
    }

    fn is_safe_typeof_target(&self, e: &'a Expression<'a>) -> bool {
        self.is_prop_ident(e)
            || self
                .ref_sym(e)
                .is_some_and(|s| self.safe_stores.contains_key(&s))
            || self.is_safe_client_expr(e)
            || self.is_safe_return_expr(e)
            || (self.receiver_sym.is_some() && self.ref_sym(e) == self.receiver_sym)
    }

    fn is_safe_cond(&self, e: &'a Expression<'a>) -> bool {
        match strip_parens(e) {
            Expression::LogicalExpression(l)
                if matches!(l.operator, LogicalOperator::And | LogicalOperator::Or) =>
            {
                self.is_safe_cond(&l.left) && self.is_safe_cond(&l.right)
            }
            Expression::UnaryExpression(u) if u.operator == UnaryOperator::LogicalNot => {
                self.is_safe_cond(&u.argument)
            }
            Expression::BinaryExpression(b) => match b.operator {
                oxc_ast::ast::BinaryOperator::In => {
                    self.is_prop_ident(&b.left)
                        && (self.is_safe_client_expr(&b.right)
                            || self.is_own_class_prototype(&b.right))
                }
                oxc_ast::ast::BinaryOperator::StrictEquality
                | oxc_ast::ast::BinaryOperator::StrictInequality
                | oxc_ast::ast::BinaryOperator::Equality
                | oxc_ast::ast::BinaryOperator::Inequality => {
                    let is_typeof_str = |a: &'a Expression<'a>, c: &'a Expression<'a>| {
                        matches!(
                            strip_parens(a),
                            Expression::UnaryExpression(u)
                                if u.operator == UnaryOperator::Typeof
                                    && self.is_safe_typeof_target(&u.argument)
                        ) && matches!(strip_parens(c), Expression::StringLiteral(_))
                    };
                    let is_prop_cmp = |a: &'a Expression<'a>, c: &'a Expression<'a>| {
                        self.is_prop_ident(a)
                            && (matches!(strip_parens(c), Expression::StringLiteral(_))
                                || matches!(
                                    strip_parens(c),
                                    Expression::StaticMemberExpression(s)
                                        if is_unshadowed_global(self.sem, &s.object, "Symbol")
                                ))
                    };
                    let is_nullish_cmp = |a: &'a Expression<'a>, c: &'a Expression<'a>| {
                        (self
                            .ref_sym(a)
                            .is_some_and(|s| self.safe_stores.contains_key(&s))
                            || self.is_safe_client_expr(a)
                            || self.is_safe_return_expr(a)
                            || self.verified_store_get_call(a).is_some())
                            && (matches!(strip_parens(c), Expression::NullLiteral(_))
                                || is_unshadowed_global(self.sem, c, "undefined"))
                    };
                    is_typeof_str(&b.left, &b.right)
                        || is_typeof_str(&b.right, &b.left)
                        || is_prop_cmp(&b.left, &b.right)
                        || is_prop_cmp(&b.right, &b.left)
                        || is_nullish_cmp(&b.left, &b.right)
                        || is_nullish_cmp(&b.right, &b.left)
                }
                _ => false,
            },
            Expression::CallExpression(c) => {
                if c.arguments
                    .iter()
                    .any(|a| matches!(a, Argument::SpreadElement(_)))
                {
                    return false;
                }
                if self
                    .ex
                    .verified_proxy_store_has_tx_call(self.file, self.client_class, c)
                    || self
                        .ex
                        .verified_proxy_store_get_call(self.file, self.client_class, c)
                        .is_some()
                {
                    return true;
                }
                let Some(m) = strip_parens(&c.callee).as_member_expression() else {
                    return false;
                };
                m.static_property_name().and_then(|n| n.as_str()) == Some("has")
                    && is_unshadowed_global(self.sem, m.object(), "Reflect")
                    && c.arguments.len() == 2
                    && c.arguments[0].as_expression().is_some_and(|a| {
                        self.is_safe_client_expr(a) || self.is_own_class_prototype(a)
                    })
                    && c.arguments[1]
                        .as_expression()
                        .is_some_and(|a| self.is_prop_ident(a))
            }
            _ => {
                self.ref_sym(e)
                    .is_some_and(|s| self.safe_stores.contains_key(&s))
                    || self.is_safe_client_expr(e)
                    || self.is_safe_return_expr(e)
            }
        }
    }

    /// Checks `store?.<client_key>` where `store` is a verified `getStore()`
    /// call or a `safe_stores` local, and `<client_key>` matches the store's
    /// expected client key (or is a non-proto key on a bare `AsyncLocalStorage`).
    fn is_safe_store_client_member(&self, s: &oxc_ast::ast::StaticMemberExpression<'a>) -> bool {
        let prop = s.property.name.as_str();
        if is_object_prototype_prop(prop) {
            return false;
        }
        let expected_key = if let Some(ek) = self.verified_store_get_call(&s.object) {
            ek
        } else {
            let Some(sym) = self.ref_sym(&s.object) else {
                return false;
            };
            let Some(ek) = self.safe_stores.get(&sym) else {
                return false;
            };
            ek.clone()
        };
        match expected_key {
            Some(ref ck) => prop == ck.as_str(),
            None => true,
        }
    }

    /// Whether `e` evaluates to `target` or the verified active ambient tx
    /// client (never an arbitrary object).
    fn is_safe_client_expr(&self, e: &'a Expression<'a>) -> bool {
        match strip_parens(e) {
            Expression::Identifier(_) => self
                .ref_sym(e)
                .is_some_and(|s| self.safe_clients.contains(&s)),
            Expression::StaticMemberExpression(s) => {
                if let Expression::Identifier(id) = strip_parens(&s.object)
                    && self.ex.verified_proxy_store_client_getter(
                        self.file,
                        self.client_class,
                        id,
                        s.property.name.as_str(),
                    )
                {
                    return true;
                }
                self.is_safe_store_client_member(s)
            }
            Expression::ChainExpression(ch) => match &ch.expression {
                ChainElement::StaticMemberExpression(s) => self.is_safe_store_client_member(s),
                ChainElement::CallExpression(c) => {
                    matches!(
                        self.ex
                            .verified_proxy_store_get_call(self.file, self.client_class, c),
                        Some(None)
                    )
                }
                _ => false,
            },
            Expression::CallExpression(c) => {
                matches!(
                    self.ex
                        .verified_proxy_store_get_call(self.file, self.client_class, c),
                    Some(None)
                )
            }
            Expression::LogicalExpression(l)
                if matches!(l.operator, LogicalOperator::Coalesce | LogicalOperator::Or) =>
            {
                self.is_safe_client_expr(&l.left) && self.is_safe_client_expr(&l.right)
            }
            Expression::ConditionalExpression(c) => {
                self.is_safe_cond(&c.test)
                    && self.is_safe_client_expr(&c.consequent)
                    && self.is_safe_client_expr(&c.alternate)
            }
            _ => false,
        }
    }

    /// Whether `e` is a valid `this` / receiver argument (`target`, verified
    /// active ambient tx client, or the trap's `receiver` parameter).
    fn is_safe_receiver_expr(&self, e: &'a Expression<'a>) -> bool {
        self.is_safe_client_expr(e)
            || (self.receiver_sym.is_some() && self.ref_sym(e) == self.receiver_sym)
    }

    /// Whether `e` is a safe return value of `get(target, prop, receiver?)`:
    /// strictly a lookup of `prop` on a safe client (optionally `.bind(...)` to
    /// a safe receiver), never an arbitrary object, `undefined`, or `null`.
    fn is_safe_return_expr(&self, e: &'a Expression<'a>) -> bool {
        match strip_parens(e) {
            Expression::Identifier(_) => self
                .ref_sym(e)
                .is_some_and(|s| self.safe_values.contains(&s)),
            Expression::ComputedMemberExpression(c) => {
                self.is_safe_client_expr(&c.object) && self.is_prop_ident(&c.expression)
            }
            Expression::CallExpression(c) => {
                if c.arguments
                    .iter()
                    .any(|a| matches!(a, Argument::SpreadElement(_)))
                {
                    return false;
                }
                let Some(m) = strip_parens(&c.callee).as_member_expression() else {
                    return false;
                };
                match m.static_property_name().and_then(|n| n.as_str()) {
                    Some("get") => {
                        is_unshadowed_global(self.sem, m.object(), "Reflect")
                            && (2..=3).contains(&c.arguments.len())
                            && c.arguments[0]
                                .as_expression()
                                .is_some_and(|a| self.is_safe_client_expr(a))
                            && c.arguments[1]
                                .as_expression()
                                .is_some_and(|a| self.is_prop_ident(a))
                            && c.arguments.get(2).is_none_or(|a| {
                                a.as_expression()
                                    .is_some_and(|e| self.is_safe_receiver_expr(e))
                            })
                    }
                    Some("bind") => {
                        c.arguments.len() == 1
                            && self.is_safe_return_expr(m.object())
                            && c.arguments[0]
                                .as_expression()
                                .is_some_and(|a| self.is_safe_receiver_expr(a))
                    }
                    _ => false,
                }
            }
            Expression::ConditionalExpression(c) => {
                self.is_safe_cond(&c.test)
                    && self.is_safe_return_expr(&c.consequent)
                    && self.is_safe_return_expr(&c.alternate)
            }
            _ => false,
        }
    }
}

fn is_unshadowed_global(sem: &Semantic<'_>, e: &Expression<'_>, name: &str) -> bool {
    matches!(
        strip_parens(e),
        Expression::Identifier(id)
            if id.name == name
                && id
                    .reference_id
                    .get()
                    .and_then(|r| sem.scoping().get_reference(r).symbol_id())
                    .is_none()
    )
}

/// Checks whether a runtime value reference `node` to a tracked class symbol is
/// in an inert position:
/// - direct element of `providers`/`exports` (and `controllers` for transitive
///   holders) array literal in `@Module({ ... })` imported from `@nestjs/common`
///   (returns `Some(Some(mod_class_sym))` so the module class itself is audited),
/// - sole argument of `@Inject(Class)` imported from `@nestjs/common`,
/// - callee of `new Class(...)` (whose result is audited separately), or
/// - read-only `Class.prototype` inside `class`'s own verified constructor proxy.
fn safe_ambient_class_ref<'p, 'a>(
    ex: &Extractor<'p, 'a>,
    file: FileId,
    node: NodeId,
    same_file_primary: bool,
    proxy_span: Option<Span>,
    is_primary_ambient: bool,
) -> Option<Option<ClassSym>> {
    let sem = &ex.p.files[file].semantic;
    let nodes = sem.nodes();
    let id_span = nodes.kind(node).span();
    // Inside `class`'s own verified constructor proxy: allow `Class.prototype`
    // read-only (e.g. `prop in DbService.prototype`, `Reflect.has(DbService.prototype, prop)`).
    if same_file_primary && proxy_span.is_some_and(|ps| ps.contains_inclusive(id_span)) {
        return matches!(
            nodes.parent_kind(node),
            AstKind::StaticMemberExpression(m)
                if m.object.span() == id_span && m.property.name == "prototype"
        )
        .then_some(None);
    }
    // `new Class(...)`
    if new_expr_of_callee_node(sem, node).is_some() {
        return Some(None);
    }
    // Unwrap optional parentheses directly around `node`.
    let mut cur = node;
    while matches!(nodes.parent_kind(cur), AstKind::ParenthesizedExpression(_)) {
        cur = nodes.parent_id(cur);
    }
    let cur_span = nodes.kind(cur).span();
    let parent = nodes.parent_id(cur);
    match nodes.kind(parent) {
        // `@Inject(Class)` where `Inject` is imported from `@nestjs/common`.
        AstKind::CallExpression(c)
            if c.arguments.len() == 1
                && c.arguments[0]
                    .as_expression()
                    .is_some_and(|e| e.span() == cur_span) =>
        {
            let dec_node = nodes.parent_id(parent);
            (matches!(nodes.kind(dec_node), AstKind::Decorator(_))
                && ex.is_nestjs_common_import(file, &c.callee, "Inject"))
            .then_some(None)
        }
        // `@Module({ providers: [..., Class, ...], exports: [..., Class, ...] })`
        // (and `controllers` for transitive holder classes), where `Module` is
        // imported from `@nestjs/common`.
        AstKind::ArrayExpression(arr)
            if arr
                .elements
                .iter()
                .any(|el| el.as_expression().is_some_and(|e| e.span() == cur_span)) =>
        {
            let prop_node = nodes.parent_id(parent);
            let AstKind::ObjectProperty(prop) = nodes.kind(prop_node) else {
                return None;
            };
            if prop.value.span() != arr.span {
                return None;
            }
            let prop_name = prop.key.static_name();
            let key_ok = match prop_name.as_ref().and_then(|n| n.as_str()) {
                Some("providers" | "exports") => true,
                Some("controllers") => !is_primary_ambient,
                _ => false,
            };
            if !key_ok {
                return None;
            }
            let obj_node = nodes.parent_id(prop_node);
            let AstKind::ObjectExpression(obj) = nodes.kind(obj_node) else {
                return None;
            };
            let call_node = nodes.parent_id(obj_node);
            let AstKind::CallExpression(c) = nodes.kind(call_node) else {
                return None;
            };
            if c.arguments.len() != 1
                || c.arguments[0]
                    .as_expression()
                    .is_none_or(|e| e.span() != obj.span)
            {
                return None;
            }
            let dec_node = nodes.parent_id(call_node);
            if !matches!(nodes.kind(dec_node), AstKind::Decorator(_))
                || !ex.is_nestjs_common_import(file, &c.callee, "Module")
            {
                return None;
            }
            // The decorated class MUST be a named class so we can audit all
            // references to it (blocks `Reflect.getMetadata('providers', Mod)`).
            let cls_node = nodes.parent_id(dec_node);
            let AstKind::Class(mod_cls) = nodes.kind(cls_node) else {
                return None;
            };
            let mod_sym = mod_cls.id.as_ref()?.symbol_id.get()?;
            Some(Some((file, mod_sym)))
        }
        _ => None,
    }
}

/// Checks that a `@Module` class registering a tracked class is only referenced
/// inside another verified `@nestjs/common` `@Module({ imports/exports: [...] })`
/// or `NestFactory.create(Mod, ...)` (imported from `@nestjs/core`).
fn is_safe_module_class_ref<'p, 'a>(ex: &Extractor<'p, 'a>, file: FileId, node: NodeId) -> bool {
    let sem = &ex.p.files[file].semantic;
    let nodes = sem.nodes();
    let mut cur = node;
    while matches!(nodes.parent_kind(cur), AstKind::ParenthesizedExpression(_)) {
        cur = nodes.parent_id(cur);
    }
    let cur_span = nodes.kind(cur).span();
    let parent = nodes.parent_id(cur);
    match nodes.kind(parent) {
        // `NestFactory.create(Mod, ...)`
        AstKind::CallExpression(c)
            if c.arguments
                .first()
                .and_then(Argument::as_expression)
                .is_some_and(|e| e.span() == cur_span) =>
        {
            let Expression::StaticMemberExpression(m) = strip_parens(&c.callee) else {
                return false;
            };
            m.property.name == "create" && ex.is_nestjs_core_import(file, &m.object, "NestFactory")
        }
        // `@Module({ imports: [..., Mod, ...], exports: [..., Mod, ...] })`
        AstKind::ArrayExpression(arr)
            if arr
                .elements
                .iter()
                .any(|el| el.as_expression().is_some_and(|e| e.span() == cur_span)) =>
        {
            let prop_node = nodes.parent_id(parent);
            let AstKind::ObjectProperty(prop) = nodes.kind(prop_node) else {
                return false;
            };
            if prop.value.span() != arr.span {
                return false;
            }
            let prop_name = prop.key.static_name();
            if !matches!(
                prop_name.as_ref().and_then(|n| n.as_str()),
                Some("imports" | "exports")
            ) {
                return false;
            }
            let obj_node = nodes.parent_id(prop_node);
            let AstKind::ObjectExpression(obj) = nodes.kind(obj_node) else {
                return false;
            };
            let call_node = nodes.parent_id(obj_node);
            let AstKind::CallExpression(c) = nodes.kind(call_node) else {
                return false;
            };
            if c.arguments.len() != 1
                || c.arguments[0]
                    .as_expression()
                    .is_none_or(|e| e.span() != obj.span)
            {
                return false;
            }
            let dec_node = nodes.parent_id(call_node);
            matches!(nodes.kind(dec_node), AstKind::Decorator(_))
                && ex.is_nestjs_common_import(file, &c.callee, "Module")
        }
        _ => false,
    }
}

fn new_expr_of_callee_node(sem: &Semantic<'_>, node: NodeId) -> Option<Span> {
    let nodes = sem.nodes();
    let mut cur = node;
    loop {
        let parent = nodes.parent_id(cur);
        if parent == cur {
            return None;
        }
        match nodes.kind(parent) {
            AstKind::ParenthesizedExpression(_) | AstKind::TSInstantiationExpression(_) => {
                cur = parent;
            }
            AstKind::NewExpression(n) if n.callee.span() == nodes.kind(cur).span() => {
                return Some(n.span);
            }
            _ => return None,
        }
    }
}

fn simple_target_member<'b, 'a>(
    t: &'b SimpleAssignmentTarget<'a>,
) -> Option<&'b MemberExpression<'a>> {
    match t {
        SimpleAssignmentTarget::TSAsExpression(e) => {
            e.expression.get_inner_expression().as_member_expression()
        }
        SimpleAssignmentTarget::TSSatisfiesExpression(e) => {
            e.expression.get_inner_expression().as_member_expression()
        }
        SimpleAssignmentTarget::TSNonNullExpression(e) => {
            e.expression.get_inner_expression().as_member_expression()
        }
        SimpleAssignmentTarget::TSTypeAssertion(e) => {
            e.expression.get_inner_expression().as_member_expression()
        }
        other => other.as_member_expression(),
    }
}

/// Whole-project AST scan checking for any concrete write/delete to `key`,
/// prototype tampering, global `eval`/`Function`/`globalThis`/`window`/`global`/
/// `self`/`Reflect` (outside `proxy_span`) hazards, aliased or mutating `Object`
/// calls, and unsafe `Object.assign`.
struct AmbientMethodWriteAudit<'s> {
    sem: &'s Semantic<'s>,
    key: &'s str,
    proxy_span: Option<Span>,
    allowed_callee_spans: HashSet<Span>,
    allowed_object_spans: HashSet<Span>,
    unsafe_found: bool,
}

impl AmbientMethodWriteAudit<'_> {
    fn check_member_write(&mut self, m: &MemberExpression<'_>) {
        if let Some(prop) = m.static_property_name().and_then(|n| n.as_str())
            && (prop == self.key
                || prop == "__proto__"
                || prop == "prototype"
                || prop == "constructor")
        {
            self.unsafe_found = true;
            return;
        }
        // Any write onto `<X>.prototype[...]` or `<X>.__proto__[...]` is unsafe.
        if let Some(obj_m) = strip_parens(m.object()).as_member_expression()
            && matches!(
                obj_m.static_property_name().and_then(|n| n.as_str()),
                Some("prototype" | "__proto__")
            )
        {
            self.unsafe_found = true;
        }
    }

    fn check_assignment_target(&mut self, target: &AssignmentTarget<'_>) {
        match target {
            AssignmentTarget::ArrayAssignmentTarget(a) => {
                for elem in a.elements.iter().flatten() {
                    match elem {
                        oxc_ast::ast::AssignmentTargetMaybeDefault::AssignmentTargetWithDefault(
                            d,
                        ) => self.check_assignment_target(&d.binding),
                        other => {
                            if let Some(t) = other.as_assignment_target() {
                                self.check_assignment_target(t);
                            }
                        }
                    }
                }
                if let Some(rest) = &a.rest {
                    self.check_assignment_target(&rest.target);
                }
            }
            AssignmentTarget::ObjectAssignmentTarget(o) => {
                for prop in &o.properties {
                    match prop {
                        oxc_ast::ast::AssignmentTargetProperty::AssignmentTargetPropertyProperty(
                            p,
                        ) => match &p.binding {
                            oxc_ast::ast::AssignmentTargetMaybeDefault::AssignmentTargetWithDefault(
                                d,
                            ) => self.check_assignment_target(&d.binding),
                            other => {
                                if let Some(t) = other.as_assignment_target() {
                                    self.check_assignment_target(t);
                                }
                            }
                        },
                        oxc_ast::ast::AssignmentTargetProperty::AssignmentTargetPropertyIdentifier(_) => {}
                    }
                }
                if let Some(rest) = &o.rest {
                    self.check_assignment_target(&rest.target);
                }
            }
            other => {
                if let Some(simple) = other.as_simple_assignment_target()
                    && let Some(m) = simple_target_member(simple)
                {
                    self.check_member_write(m);
                }
            }
        }
    }
}

impl<'a> Visit<'a> for AmbientMethodWriteAudit<'_> {
    fn visit_with_statement(&mut self, _: &WithStatement<'a>) {
        self.unsafe_found = true;
    }

    fn visit_identifier_reference(&mut self, it: &IdentifierReference<'a>) {
        // Only check unshadowed global references.
        if it
            .reference_id
            .get()
            .and_then(|r| self.sem.scoping().get_reference(r).symbol_id())
            .is_some()
        {
            return;
        }
        match it.name.as_str() {
            "eval" | "Function" | "globalThis" | "window" | "global" | "self" => {
                self.unsafe_found = true;
            }
            "Reflect"
                if !self
                    .proxy_span
                    .is_some_and(|ps| ps.contains_inclusive(it.span)) =>
            {
                self.unsafe_found = true;
            }
            "Object" if !self.allowed_object_spans.contains(&it.span) => {
                self.unsafe_found = true;
            }
            _ => {}
        }
    }

    fn visit_object_pattern(&mut self, it: &ObjectPattern<'a>) {
        // Reject destructuring dangerous reflection/metaprogramming helpers.
        for prop in &it.properties {
            let Some(static_name) = prop.key.static_name() else {
                self.unsafe_found = true;
                return;
            };
            if let Some(name) = static_name.as_str()
                && matches!(
                    name,
                    "eval"
                        | "Function"
                        | "defineProperty"
                        | "defineProperties"
                        | "setPrototypeOf"
                        | "deleteProperty"
                        | "set"
                        | "assign"
                        | "__defineGetter__"
                        | "__defineSetter__"
                        | "__proto__"
                        | "prototype"
                )
            {
                self.unsafe_found = true;
                return;
            }
        }
        walk::walk_object_pattern(self, it);
    }

    fn visit_member_expression(&mut self, it: &MemberExpression<'a>) {
        if let Some(name) = it.static_property_name().and_then(|n| n.as_str()) {
            match name {
                "eval" | "Function" | "setPrototypeOf" | "defineProperty" | "defineProperties"
                | "deleteProperty" | "__defineGetter__" | "__defineSetter__" | "__proto__" => {
                    self.unsafe_found = true;
                    return;
                }
                "prototype"
                    if !self
                        .proxy_span
                        .is_some_and(|ps| ps.contains_inclusive(it.span())) =>
                {
                    // Only allow read-only `Class.prototype` inside `class`'s
                    // own verified constructor proxy.
                    self.unsafe_found = true;
                    return;
                }
                "assign"
                    if is_unshadowed_global(self.sem, it.object(), "Object")
                        && !self.allowed_callee_spans.contains(&it.span()) =>
                {
                    self.unsafe_found = true;
                    return;
                }
                _ => {}
            }
        }
        walk::walk_member_expression(self, it);
    }

    fn visit_assignment_expression(&mut self, it: &AssignmentExpression<'a>) {
        self.check_assignment_target(&it.left);
        if !self.unsafe_found {
            walk::walk_assignment_expression(self, it);
        }
    }

    fn visit_update_expression(&mut self, it: &UpdateExpression<'a>) {
        if let Some(m) = simple_target_member(&it.argument) {
            self.check_member_write(m);
        }
        if !self.unsafe_found {
            walk::walk_update_expression(self, it);
        }
    }

    fn visit_for_in_statement(&mut self, it: &ForInStatement<'a>) {
        if let Some(t) = it.left.as_assignment_target() {
            self.check_assignment_target(t);
        }
        if !self.unsafe_found {
            walk::walk_for_in_statement(self, it);
        }
    }

    fn visit_for_of_statement(&mut self, it: &ForOfStatement<'a>) {
        if let ForStatementLeft::VariableDeclaration(_) = &it.left {
            // plain declaration
        } else if let Some(t) = it.left.as_assignment_target() {
            self.check_assignment_target(t);
        }
        if !self.unsafe_found {
            walk::walk_for_of_statement(self, it);
        }
    }

    fn visit_unary_expression(&mut self, it: &UnaryExpression<'a>) {
        if it.operator == UnaryOperator::Delete
            && let Some(m) = strip_parens(&it.argument).as_member_expression()
        {
            self.check_member_write(m);
        }
        if !self.unsafe_found {
            walk::walk_unary_expression(self, it);
        }
    }

    fn visit_new_expression(&mut self, it: &NewExpression<'a>) {
        if matches!(
            strip_parens(&it.callee),
            Expression::Identifier(id) if id.name == "Function"
        ) {
            self.unsafe_found = true;
            return;
        }
        walk::walk_new_expression(self, it);
    }

    fn visit_call_expression(&mut self, it: &CallExpression<'a>) {
        match strip_parens(&it.callee) {
            Expression::Identifier(id) if matches!(id.name.as_str(), "eval" | "Function") => {
                self.unsafe_found = true;
                return;
            }
            other => {
                if let Some(m) = other.as_member_expression()
                    && let Some(name) = m.static_property_name().and_then(|n| n.as_str())
                {
                    match name {
                        "eval" | "Function" | "setPrototypeOf" | "defineProperty"
                        | "defineProperties" | "deleteProperty" | "__defineGetter__"
                        | "__defineSetter__" => {
                            self.unsafe_found = true;
                            return;
                        }
                        "keys" | "values" | "entries" | "fromEntries" | "hasOwn" | "is"
                        | "freeze" | "seal" | "isFrozen" | "isSealed"
                            if matches!(m, MemberExpression::StaticMemberExpression(_))
                                && is_unshadowed_global(self.sem, m.object(), "Object") =>
                        {
                            self.allowed_object_spans
                                .insert(strip_parens(m.object()).span());
                        }
                        "assign" => {
                            if it
                                .arguments
                                .iter()
                                .any(|a| matches!(a, Argument::SpreadElement(_)))
                            {
                                self.unsafe_found = true;
                                return;
                            }
                            let fresh_target = it
                                .arguments
                                .first()
                                .and_then(Argument::as_expression)
                                .map(strip_parens)
                                .is_some_and(|e| matches!(e, Expression::ObjectExpression(_)));
                            if !fresh_target {
                                for arg in it.arguments.iter().skip(1) {
                                    let Some(Expression::ObjectExpression(o)) =
                                        arg.as_expression().map(strip_parens)
                                    else {
                                        // Non-literal source onto a non-fresh target
                                        // (e.g. `Object.assign(proto, patch)`).
                                        self.unsafe_found = true;
                                        return;
                                    };
                                    let unsafe_prop = o.properties.iter().any(|p| match p {
                                        ObjectPropertyKind::ObjectProperty(prop) => {
                                            prop.key.static_name().is_none()
                                                || prop.key.is_specific_static_name(self.key)
                                                || prop.key.is_specific_static_name("__proto__")
                                                || prop.key.is_specific_static_name("prototype")
                                                || prop.key.is_specific_static_name("constructor")
                                        }
                                        ObjectPropertyKind::MethodProperty(md) => {
                                            md.key.static_name().is_none()
                                                || md.key.is_specific_static_name(self.key)
                                                || md.key.is_specific_static_name("__proto__")
                                                || md.key.is_specific_static_name("prototype")
                                                || md.key.is_specific_static_name("constructor")
                                        }
                                        ObjectPropertyKind::SpreadProperty(_) => true,
                                    });
                                    if unsafe_prop {
                                        self.unsafe_found = true;
                                        return;
                                    }
                                }
                            }
                            if matches!(m, MemberExpression::StaticMemberExpression(_))
                                && is_unshadowed_global(self.sem, m.object(), "Object")
                            {
                                self.allowed_object_spans
                                    .insert(strip_parens(m.object()).span());
                            }
                            self.allowed_callee_spans.insert(m.span());
                        }
                        _ => {}
                    }
                }
            }
        }
        walk::walk_call_expression(self, it);
    }
}

/// Audits a single file to verify that no instance of `ambient_class` (or any
/// transitive holder class in `tracked`) — via `new Class(...)`, typed
/// parameters/variables, or `@Inject(Class)` — ever escapes to a dynamic write,
/// call argument, alias, object/array literal, spread, or return.
fn audit_ambient_instances_in_file<'p, 'a>(
    ex: &Extractor<'p, 'a>,
    file: FileId,
    tracked: &TrackedHolders<'a>,
    new_spans: Option<&Vec<(Span, (FileId, SymbolId))>>,
) -> bool {
    let source = &ex.p.files[file];
    let sem = &source.semantic;
    let nodes = sem.nodes();
    // 1. Check every `new TrackedClass(...)` expression in this file.
    if let Some(spans) = new_spans {
        for node in nodes.iter() {
            if let AstKind::NewExpression(n) = node.kind()
                && let Some((_, target_cls)) = spans.iter().find(|(s, _)| *s == n.span)
                && !is_safe_ambient_instance_use(ex, file, node.id(), Some(*target_cls), tracked, 0)
            {
                return false;
            }
        }
    }
    // 2. Collect all symbols (parameters, variables) typed as or injected with
    //    any tracked class.
    let mut typed_syms: Vec<(SymbolId, Option<(FileId, SymbolId)>)> = Vec::new();
    for node in nodes.iter() {
        match node.kind() {
            AstKind::FormalParameter(p) => {
                if let Some(target_cls) = ex.field_matches_tracked(
                    file,
                    p.type_annotation.as_deref(),
                    &p.decorators,
                    &tracked.classes,
                ) {
                    let Some(id) = p.pattern.get_binding_identifier() else {
                        return false;
                    };
                    if let Some(sym) = id.symbol_id.get() {
                        typed_syms.push((sym, target_cls));
                    }
                }
            }
            AstKind::VariableDeclarator(d) => {
                if let Some(ty) = &d.type_annotation
                    && let Some(target_cls) =
                        ex.type_matches_tracked(file, &ty.type_annotation, &tracked.classes, 0)
                {
                    let Some(id) = d.id.get_binding_identifier() else {
                        return false;
                    };
                    if let Some(sym) = id.symbol_id.get() {
                        typed_syms.push((sym, target_cls));
                    }
                }
            }
            _ => {}
        }
    }
    for (sym, target_cls) in typed_syms {
        if sem.scoping().symbol_is_mutated(sym) {
            return false;
        }
        let is_root = sem.scoping().symbol_scope_id(sym) == sem.scoping().root_scope_id();
        if is_root {
            let Some(refs) = ex.module_references(file, sym) else {
                return false;
            };
            for (ref_file, ref_node) in refs {
                if !is_safe_ambient_instance_use(ex, ref_file, ref_node, target_cls, tracked, 0) {
                    return false;
                }
            }
        } else {
            for r in sem.scoping().get_resolved_references(sym) {
                if !r.is_value() {
                    continue;
                }
                if !is_safe_ambient_instance_use(ex, file, r.node_id(), target_cls, tracked, 0) {
                    return false;
                }
            }
        }
    }
    true
}

/// Whether an expression producing an instance of `target_cls` (the ambient
/// client or a transitive holder class) at `(file, node)` is used ONLY for
/// read-only static member access (recursing when reading a holder field!),
/// truthiness/nullish checks, or binding to an unmutated `const` whose own
/// references (including cross-file exports) are all safe.
fn is_safe_ambient_instance_use<'p, 'a>(
    ex: &Extractor<'p, 'a>,
    file: FileId,
    node: NodeId,
    target_cls: Option<(FileId, SymbolId)>,
    tracked: &TrackedHolders<'a>,
    depth: u32,
) -> bool {
    if depth > 4 {
        return false;
    }
    let sem = &ex.p.files[file].semantic;
    let nodes = sem.nodes();
    let mut cur = node;
    let mut parent = nodes.parent_id(cur);
    while matches!(
        nodes.kind(parent),
        AstKind::ParenthesizedExpression(_)
            | AstKind::TSNonNullExpression(_)
            | AstKind::TSAsExpression(_)
            | AstKind::TSSatisfiesExpression(_)
            | AstKind::TSTypeAssertion(_)
            | AstKind::ChainExpression(_)
    ) {
        cur = parent;
        parent = nodes.parent_id(cur);
    }
    let span = nodes.kind(cur).span();
    match nodes.kind(parent) {
        AstKind::StaticMemberExpression(m) if m.object.span() == span => {
            let prop = m.property.name.as_str();
            if is_object_prototype_prop(prop) || is_member_written_or_deleted(sem, parent) {
                return false;
            }
            let Some(cls_id) = target_cls else {
                // Multi-class union ambiguity: fail closed.
                return false;
            };
            if cls_id == tracked.primary {
                return ex.p.data.model_accessor(&ex.p.schema, prop).is_some()
                    || ex.p.data.client_member(&ex.p.schema, prop)
                    || matches!(prop, "$connect" | "$disconnect" | "$transaction")
                    || tracked
                        .methods
                        .get(&cls_id)
                        .is_some_and(|ms| ms.contains(prop));
            }
            // Transitive holder class: reading a holder field recurses;
            // otherwise ONLY declared non-static methods on `cls_id` are allowed
            // (blocks `valueOf()`, `toString()`, unknown fields, etc.).
            if let Some(&next_cls) = tracked.fields.get(&cls_id).and_then(|fm| fm.get(prop)) {
                return is_safe_ambient_instance_use(
                    ex,
                    file,
                    parent,
                    next_cls,
                    tracked,
                    depth + 1,
                );
            }
            tracked
                .methods
                .get(&cls_id)
                .is_some_and(|ms| ms.contains(prop))
        }
        AstKind::IfStatement(i) => i.test.span() == span,
        AstKind::UnaryExpression(u) => matches!(
            u.operator,
            UnaryOperator::LogicalNot | UnaryOperator::Typeof
        ),
        AstKind::BinaryExpression(b) => matches!(
            b.operator,
            oxc_ast::ast::BinaryOperator::Equality
                | oxc_ast::ast::BinaryOperator::Inequality
                | oxc_ast::ast::BinaryOperator::StrictEquality
                | oxc_ast::ast::BinaryOperator::StrictInequality
                | oxc_ast::ast::BinaryOperator::Instanceof
        ),
        // Allow `const db = new DbService();` (including module-level `export
        // const db = new DbService();`) ONLY if `db` is `const`, unmutated, and
        // EVERY reference across all importing files is safe.
        AstKind::VariableDeclarator(d)
            if depth == 0 && d.init.as_ref().is_some_and(|i| i.span() == span) =>
        {
            let BindingPattern::BindingIdentifier(id) = &d.id else {
                return false;
            };
            let Some(sym) = id.symbol_id.get() else {
                return false;
            };
            let is_const = matches!(
                nodes.parent_kind(parent),
                AstKind::VariableDeclaration(vd) if vd.kind == VariableDeclarationKind::Const
            );
            if !is_const || sem.scoping().symbol_is_mutated(sym) {
                return false;
            }
            let is_root = sem.scoping().symbol_scope_id(sym) == sem.scoping().root_scope_id();
            if is_root {
                let Some(refs) = ex.module_references(file, sym) else {
                    return false;
                };
                refs.into_iter().all(|(ref_file, ref_node)| {
                    is_safe_ambient_instance_use(
                        ex,
                        ref_file,
                        ref_node,
                        target_cls,
                        tracked,
                        depth + 1,
                    )
                })
            } else {
                sem.scoping().get_resolved_references(sym).all(|r| {
                    !r.is_value()
                        || is_safe_ambient_instance_use(
                            ex,
                            file,
                            r.node_id(),
                            target_cls,
                            tracked,
                            depth + 1,
                        )
                })
            }
        }
        _ => false,
    }
}

fn is_member_written_or_deleted(sem: &Semantic<'_>, member_node: NodeId) -> bool {
    let nodes = sem.nodes();
    let mut cur = member_node;
    loop {
        let parent = nodes.parent_id(cur);
        if parent == cur {
            return false;
        }
        let span = nodes.kind(cur).span();
        match nodes.kind(parent) {
            AstKind::ParenthesizedExpression(_)
            | AstKind::TSNonNullExpression(_)
            | AstKind::TSAsExpression(_)
            | AstKind::TSSatisfiesExpression(_)
            | AstKind::TSTypeAssertion(_) => {
                cur = parent;
            }
            AstKind::AssignmentExpression(a) => return a.left.span() == span,
            AstKind::UpdateExpression(_)
            | AstKind::ArrayAssignmentTarget(_)
            | AstKind::ObjectAssignmentTarget(_)
            | AstKind::AssignmentTargetRest(_)
            | AstKind::AssignmentTargetWithDefault(_)
            | AstKind::AssignmentTargetPropertyProperty(_)
            | AstKind::ForInStatement(_)
            | AstKind::ForOfStatement(_) => return true,
            AstKind::UnaryExpression(u) => return u.operator == UnaryOperator::Delete,
            _ => return false,
        }
    }
}

/// Checks a class that holds a field typed as the ambient client subclass (or
/// a transitive holder class): `this.<field>` may only be used for read-only
/// static member access (recursing through transitive holder fields), `this`
/// itself may not escape to calls/spreads/computed access/aliases/nested
/// functions, and `this.<prop>()` may only invoke declared methods of the class.
struct HolderClassAudit<'x, 'p, 'a> {
    ex: &'x Extractor<'p, 'a>,
    file: FileId,
    fields: &'x HolderFields,
    own_methods: &'x HashSet<String>,
    own_private_methods: &'x HashSet<String>,
    own_non_holder_fields: &'x HashSet<String>,
    tracked: &'x TrackedHolders<'a>,
    unsafe_found: bool,
}

impl<'a> Visit<'a> for HolderClassAudit<'_, '_, 'a> {
    fn visit_static_member_expression(&mut self, it: &oxc_ast::ast::StaticMemberExpression<'a>) {
        if matches!(strip_parens(&it.object), Expression::ThisExpression(_)) {
            let prop = it.property.name.as_str();
            if is_object_prototype_prop(prop) {
                self.unsafe_found = true;
                return;
            }
            let sem = &self.ex.p.files[self.file].semantic;
            if let Some(&target_cls) = self.fields.get(prop) {
                if let Some(node_id) = find_node_by_span(sem, it.span) {
                    if !is_safe_ambient_instance_use(
                        self.ex,
                        self.file,
                        node_id,
                        target_cls,
                        self.tracked,
                        0,
                    ) {
                        self.unsafe_found = true;
                    }
                } else {
                    self.unsafe_found = true;
                }
            } else if is_direct_call_callee(sem, it.span) {
                // Calling `this.<prop>(...)` passes `this` as receiver: only
                // declared non-static methods of this class are allowed.
                if !self.own_methods.contains(prop) {
                    self.unsafe_found = true;
                }
            } else if !self.own_methods.contains(prop) && !self.own_non_holder_fields.contains(prop)
            {
                self.unsafe_found = true;
            }
            return;
        }
        walk::walk_static_member_expression(self, it);
    }

    fn visit_private_field_expression(&mut self, it: &oxc_ast::ast::PrivateFieldExpression<'a>) {
        if matches!(strip_parens(&it.object), Expression::ThisExpression(_)) {
            if !self.own_private_methods.contains(it.field.name.as_str()) {
                self.unsafe_found = true;
            }
            return;
        }
        walk::walk_private_field_expression(self, it);
    }

    fn visit_computed_member_expression(
        &mut self,
        it: &oxc_ast::ast::ComputedMemberExpression<'a>,
    ) {
        if matches!(strip_parens(&it.object), Expression::ThisExpression(_)) {
            self.unsafe_found = true;
            return;
        }
        walk::walk_computed_member_expression(self, it);
    }

    fn visit_this_expression(&mut self, _: &oxc_ast::ast::ThisExpression) {
        self.unsafe_found = true;
    }

    fn visit_function(&mut self, _: &Function<'a>, _: oxc_semantic::ScopeFlags) {
        // Reject any nested `function` expression/declaration inside a holder
        // class (e.g. `private patch = function (this: any) { this.db[k] = ... }`).
        self.unsafe_found = true;
    }

    fn visit_method_definition(&mut self, it: &oxc_ast::ast::MethodDefinition<'a>) {
        self.visit_property_key(&it.key);
        if self.unsafe_found {
            return;
        }
        self.visit_formal_parameters(&it.value.params);
        if self.unsafe_found {
            return;
        }
        if let Some(body) = &it.value.body {
            for stmt in &body.statements {
                self.visit_statement(stmt);
                if self.unsafe_found {
                    return;
                }
            }
        }
    }
}

fn is_dynamic_property_key(key: &oxc_ast::ast::PropertyKey<'_>) -> bool {
    !matches!(key, oxc_ast::ast::PropertyKey::PrivateIdentifier(_)) && key.static_name().is_none()
}

fn find_node_by_span(sem: &Semantic<'_>, span: Span) -> Option<NodeId> {
    sem.nodes().iter().find_map(|n| {
        matches!(n.kind(), AstKind::StaticMemberExpression(m) if m.span == span).then(|| n.id())
    })
}

/// Builds a `Value::Func` for a method or getter declared on `class`.
pub(super) fn class_method<'a>(
    class: ClassRef<'a>,
    f: &'a Function<'a>,
    this: Value<'a>,
    name: Option<&str>,
) -> Value<'a> {
    Value::Func(Rc::new(Func {
        bound: Vec::new(),
        file: class.file,
        kind: FuncKind::Function(f),
        this,
        lexical_via: None,
        name: name.map(|key| format!("{}.{key}", class.name())),
        home: Some(class),
        env: None,
        this_bound: false,
    }))
}

impl<'p, 'a> Extractor<'p, 'a> {
    /// An injected dependency the container may leave out (`@Optional()`, or a
    /// `?` on the parameter or field): it may also be `undefined` (#66 review).
    /// When `callee_set` overflows (e.g. 8 providers + `undefined`) or rejects
    /// `OneOf`, keeps any DB-reaching alternatives as `Value::Reaching`.
    fn maybe_absent(&mut self, v: Value<'a>, optional: bool) -> Value<'a> {
        if !optional {
            return v;
        }
        match callee_set(&[v.clone(), Value::Undefined]) {
            Some(set) => set,
            None if matches!(v, Value::OneOf(_)) => self.reaching_or_unknown(v),
            None => v,
        }
    }
}
