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
    fn narrow_non_nullish(&mut self, object: Value<'a>, span: Span) -> Value<'a> {
        if let Value::Guarded {
            cond,
            value,
            fallback,
            ..
        } = &object
            && matches!(fallback.as_ref(), Value::Null | Value::Undefined)
        {
            if self.pure == 0 {
                let site = self.site(span);
                self.emit_branch(
                    cond.clone().not(),
                    site.clone(),
                    vec![ops::IOp::Throw { site }],
                );
            }
            return (**value).clone();
        }
        if let Value::OneOf(alts) = &object
            && alts
                .iter()
                .any(|a| matches!(a, Value::Null | Value::Undefined))
        {
            let non_null: Vec<Value<'a>> = alts
                .iter()
                .filter(|a| !matches!(a, Value::Null | Value::Undefined))
                .cloned()
                .collect();
            if self.pure == 0 {
                let site = self.site(span);
                self.emit_branch(
                    ops::ICond::Opaque,
                    site.clone(),
                    vec![ops::IOp::Throw { site }],
                );
            }
            if !non_null.is_empty() {
                return one_of(non_null);
            }
        }
        object
    }
    pub(super) fn eval_member(&mut self, m: &'a MemberExpression<'a>) -> Value<'a> {
        match m {
            MemberExpression::StaticMemberExpression(s) => {
                let mut object = self.eval(&s.object);
                if !s.optional {
                    self.missing_may_throw(&object, s.span);
                    object = self.narrow_non_nullish(object, s.span);
                }
                let prop = s.property.name.as_str();
                let res = self.member(&object, prop);
                self.maybe_getter_havoc(&object, Some(prop), &res, s.span);
                res
            }
            MemberExpression::ComputedMemberExpression(c) => {
                let mut object = self.eval(&c.object);
                if !c.optional {
                    self.missing_may_throw(&object, c.span);
                    object = self.narrow_non_nullish(object, c.span);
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
                    Value::OneOf(alts)
                        if n >= 0.0
                            && n.fract() == 0.0
                            && !alts.is_empty()
                            && alts.iter().all(|a| matches!(a, Value::Array(_))) =>
                    {
                        let idx = n as usize;
                        let elems: Vec<Value<'a>> = alts
                            .iter()
                            .map(|a| match a {
                                Value::Array(items) => {
                                    items.get(idx).cloned().unwrap_or(Value::Undefined)
                                }
                                _ => unreachable!(),
                            })
                            .collect();
                        one_of(elems)
                    }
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
                let child = n.child(key);
                if self.writes.writes(key)
                    || self.changed(&child)
                    || self.process_db.written_props.contains(key)
                    || self.process_db.written_any_prop
                    || self.process_db.non_db_written_props.contains(key)
                    || self.process_db.non_db_written_any_prop
                    || self.writes.builtin_proto_written
                    || self.writes.accessor(key)
                {
                    return Value::Unknown;
                }
                Value::Name(child)
            }
            Value::Row(r) => {
                if self.prop_db_written(key) {
                    return Value::Reaching(Rc::new(Vec::new()));
                }
                let child = Name::bind(r.bind).child(key);
                let written_since_read = self.process_db.written_epoch > r.written_epoch
                    && (self.process_db.written_props.contains(key)
                        || self.process_db.written_any_prop
                        || self.process_db.non_db_written_props.contains(key)
                        || self.process_db.non_db_written_any_prop);
                if self.writes.writes(key)
                    || self.changed(&child)
                    || written_since_read
                    || self.writes.builtin_proto_written
                    || self.writes.accessor(key)
                {
                    return Value::Unknown;
                }
                if self
                    .binds
                    .get(r.bind)
                    .is_some_and(|b| b.kind == crate::extract::BindKind::Create)
                {
                    let is_id = self
                        .p
                        .schema
                        .model(&self.ents[r.entity].name)
                        .and_then(|m| m.fields.iter().find(|f| f.name == key))
                        .is_some_and(|f| f.id);
                    if is_id {
                        return Value::Name(Name::bind(r.bind).child(key));
                    }
                    if let Some(cf) = &r.created_fields {
                        let v = cf.get(key);
                        if !matches!(v, Value::Unknown | Value::Undefined) {
                            return v;
                        }
                    }
                    if self.ents[r.entity].status_field.as_deref() == Some(key)
                        || self.ents[r.entity].nums.iter().any(|f| f == key)
                        || self.ents[r.entity].times.iter().any(|f| f == key)
                    {
                        return Value::Unknown;
                    }
                    return Value::Name(Name::bind(r.bind).child(key));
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
            Value::Guarded {
                value, fallback, ..
            } => {
                let a = self.member(value, key);
                let b = self.member(fallback, key);
                one_of(vec![a, b])
            }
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
                let verified_ambient = self.is_active_ambient_store_class(*class)
                    || self.is_verified_ambient_store_class_method(*class, key);
                let named_prop = self.process_db.written_props.contains(key)
                    || self.shared_db.props.contains(key)
                    || self.process_db.written_any_prop;
                let exact_field = self.class_field_db_written_exact(*class, key, true);
                let any_field =
                    !exact_field && self.class_field_db_written(*class, Some(key), true);
                let written_db = !verified_ambient
                    && (exact_field
                        || (any_field && !matches!(v, Value::Db(_) | Value::Delegate(..)))
                        || (named_prop && self.field_written(key, *class))
                        || (self.shared_db.any_prop
                            && !self.value_reaches_db(&v)
                            && self.field_written(key, *class)));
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
            Value::Array(items)
                if key == "length"
                    && !self.writes.writes("length")
                    && !self.writes.accessor("length") =>
            {
                Value::Num(items.len() as f64)
            }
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
        } else if let Some(k) = key
            && !self.process_db.class_containers.contains(&id)
            && !self.writes.builtin_proto_written
            && !self.writes.symbol_tampered
            && !self.writes.writes_builtin("Object")
            && !self.writes.accessor(k)
            && let Some(Some((alloc_loop, obj, closed_keys))) =
                self.process_db.tracked_objs.get(&id)
            && *alloc_loop == self.current_loop
        {
            if let Some((_, val)) = obj.props.iter().rev().find(|(pk, _)| pk == k) {
                if let Value::Name(n) = val
                    && self.changed(n)
                {
                    Value::Mutable(id)
                } else {
                    val.clone()
                }
            } else if let Some(keys) = closed_keys
                && !keys.iter().any(|pk| pk == k)
                && !matches!(
                    k,
                    "constructor"
                        | "toString"
                        | "valueOf"
                        | "hasOwnProperty"
                        | "isPrototypeOf"
                        | "propertyIsEnumerable"
                        | "toLocaleString"
                        | "__proto__"
                )
            {
                Value::Undefined
            } else {
                Value::Mutable(id)
            }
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
            Value::Class(class)
                if key.is_some_and(|k| {
                    matches!(
                        self.ambient_store_get_client(*class, k),
                        Some(Value::Db(_) | Value::Undefined)
                    )
                }) => {}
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
            return self.unless_assigned_value(key, v.clone(), inst.class);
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
                        // A field the code may assign anywhere can hold either
                        // what the container injected or a written value of its
                        // declared type: never discard `@Inject(...)` overrides
                        // or `container: true` just because `field_written` holds.
                        if inst.fields.is_none()
                            && let Some(ty) = &prop.type_annotation
                        {
                            let iv = self.injected(
                                c.file,
                                &prop.decorators,
                                Some(ty),
                                c,
                                inst.container.then_some(inst.class),
                                true,
                            );
                            let v = if self.field_written(key, inst.class) {
                                let tv = self.value_of_type(c.file, ty);
                                self.merge_written_injected(iv, tv)
                            } else {
                                iv
                            };
                            let v = if matches!(v, Value::Unknown)
                                && self.is_function_type(c.file, &ty.type_annotation, 0)
                            {
                                Value::Reaching(Rc::new(Vec::new()))
                            } else {
                                v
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
                        if prop.readonly
                            && prop.decorators.is_empty()
                            && matches!(v, Value::Bool(_) | Value::Num(_) | Value::Str(_))
                            && !self.writes.writes_prop_or_field_static(key)
                        {
                            let mut hierarchy_written = false;
                            for i in 0..self.writes.this_any.len() {
                                let m = self.writes.this_any[i];
                                if self.descends(inst.class, m) || self.descends(m, inst.class) {
                                    hierarchy_written = true;
                                    break;
                                }
                            }
                            if !hierarchy_written {
                                for i in 0..self.writes.this_fields.len() {
                                    let (m, field) = (
                                        self.writes.this_fields[i].0,
                                        self.writes.this_fields[i].1.as_str(),
                                    );
                                    if field == key
                                        && (self.descends(inst.class, m)
                                            || self.descends(m, inst.class))
                                    {
                                        hierarchy_written = true;
                                        break;
                                    }
                                }
                            }
                            if !hierarchy_written {
                                return v;
                            }
                        }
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
                        let iv = self.injected(
                            c.file,
                            &param.decorators,
                            ty,
                            c,
                            inst.container.then_some(inst.class),
                            false,
                        );
                        let v = if self.field_written(key, inst.class) {
                            let tv = ty.map_or(Value::Unknown, |ty| self.value_of_type(c.file, ty));
                            self.merge_written_injected(iv, tv)
                        } else {
                            iv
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
        self.descends_inner(class, ancestor, 0)
    }
    fn descends_inner(&mut self, class: ClassRef<'a>, ancestor: ClassRef<'a>, depth: u32) -> bool {
        if depth > 16 {
            return true;
        }
        let mut at = class;
        for _ in 0..32 {
            if at.key() == ancestor.key() {
                return true;
            }
            let Some(heritage) = &at.class.heritage else {
                return false;
            };
            match strip_parens(&heritage.expression) {
                Expression::Identifier(id) => match self.super_class(at) {
                    Some(parent) => at = parent,
                    None => {
                        let outside = self.symbol_of(at.file, id).is_none()
                            || self.imported_name(at.file, id).is_some();
                        return !outside;
                    }
                },
                Expression::CallExpression(call) => {
                    return self.mixin_call_descends(at.file, call, ancestor, depth + 1);
                }
                _ => return true,
            }
        }
        true
    }
    /// Whether a library mixin call in an `extends` clause (e.g.
    /// `PartialType(BaseDto)`, `OmitType(BaseDto, [...])`, `PickType(...)`,
    /// `IntersectionType(A, B)` from `@nestjs/swagger` / `@nestjs/mapped-types`,
    /// or `AuthGuard(...)` / `PassportStrategy(Strategy)` from `@nestjs/passport`)
    /// may descend from `ancestor`. Any unknown mixin fails closed (`true`).
    fn mixin_call_descends(
        &mut self,
        file: FileId,
        call: &'a oxc_ast::ast::CallExpression<'a>,
        ancestor: ClassRef<'a>,
        depth: u32,
    ) -> bool {
        let mut bases = Vec::new();
        if !self.collect_mixin_base_classes(file, call, depth, &mut bases) {
            return true;
        }
        bases
            .into_iter()
            .any(|b| self.descends_inner(b, ancestor, depth))
    }

    /// Collects the concrete project base classes wrapped by a known NestJS
    /// library mixin call (`PartialType`, `OmitType`, `PickType`,
    /// `IntersectionType` from `@nestjs/swagger` / `@nestjs/mapped-types`, or
    /// `AuthGuard` / `PassportStrategy` from `@nestjs/passport`). Returns
    /// `false` (fail closed) on any unknown mixin or non-class base expression.
    fn collect_mixin_base_classes(
        &self,
        file: FileId,
        call: &'a oxc_ast::ast::CallExpression<'a>,
        depth: u32,
        out: &mut Vec<ClassRef<'a>>,
    ) -> bool {
        if depth > 16
            || call
                .arguments
                .iter()
                .any(|a| matches!(a, Argument::SpreadElement(_)))
        {
            return false;
        }
        let Expression::Identifier(callee) = strip_parens(&call.callee) else {
            return false;
        };
        let Some(sym) = self.symbol_of(file, callee) else {
            return false;
        };
        let Some(imp) = self.p.files[file].imports.get(&sym) else {
            return false;
        };
        let crate::project::ImportName::Named(name) = &imp.name else {
            return false;
        };
        let spec = imp.specifier.as_str();
        if self.p.resolve(file, spec).is_some() {
            // A tsconfig `paths` override mapping `@nestjs/swagger` (etc.) to a
            // project file is not the library mixin: fail closed.
            return false;
        }
        let name = name.as_str();
        let base_args: Vec<&'a Expression<'a>> = match (spec, name) {
            ("@nestjs/passport", "AuthGuard") => return true,
            ("@nestjs/passport", "PassportStrategy") => {
                let Some(arg0) = call.arguments.first().and_then(Argument::as_expression) else {
                    return false;
                };
                vec![arg0]
            }
            (
                "@nestjs/swagger" | "@nestjs/mapped-types",
                "PartialType" | "OmitType" | "PickType",
            ) => {
                let Some(arg0) = call.arguments.first().and_then(Argument::as_expression) else {
                    return false;
                };
                vec![arg0]
            }
            ("@nestjs/swagger" | "@nestjs/mapped-types", "IntersectionType") => {
                if call.arguments.is_empty() {
                    return false;
                }
                let mut args = Vec::with_capacity(call.arguments.len());
                for a in &call.arguments {
                    let Some(e) = a.as_expression() else {
                        return false;
                    };
                    args.push(e);
                }
                args
            }
            _ => return false,
        };
        for expr in base_args {
            match strip_parens(expr) {
                Expression::CallExpression(inner) => {
                    if !self.collect_mixin_base_classes(file, inner, depth + 1, out) {
                        return false;
                    }
                }
                Expression::Identifier(id) => {
                    if self.symbol_of(file, id).is_none() || self.imported_name(file, id).is_some()
                    {
                        continue;
                    }
                    let Some((decl_file, decl_sym)) = self.declaration_through_barrels(file, id)
                    else {
                        return false;
                    };
                    let AstKind::Class(c) = self.p.files[decl_file]
                        .semantic
                        .symbol_declaration(decl_sym)
                        .kind()
                    else {
                        return false;
                    };
                    out.push(ClassRef {
                        file: decl_file,
                        class: c,
                    });
                }
                _ => return false,
            }
        }
        true
    }
    /// Whether the field `key` of an instance of `class` (or of `class` itself)
    /// may be written by concrete static writes, class-hierarchy `this` writes,
    /// accessors, built-in prototype tampering, or in-process writes, ignoring
    /// unrelated `writes.dynamic` bracket writes on other objects (H2).
    fn field_written_for_value(&mut self, key: &str, class: ClassRef<'a>) -> bool {
        if self.writes.writes_prop_or_accessor_static(key)
            || self.writes.builtin_proto_written
            || self.process_db.written_any_prop
            || self.process_db.written_props.contains(key)
            || self.process_db.non_db_written_any_prop
            || self.process_db.non_db_written_props.contains(key)
        {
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
    /// Variant of `unless_assigned` for constructed DTO fields and static
    /// class methods, ignoring unrelated `writes.dynamic` bracket writes on
    /// other objects (H2).
    fn unless_assigned_value(&mut self, key: &str, v: Value<'a>, class: ClassRef<'a>) -> Value<'a> {
        if self.field_written_for_value(key, class)
            && !self.value_reaches_db_in_ctx(&v)
            && !matches!(v, Value::Mutable(_))
        {
            Value::Unknown
        } else {
            v
        }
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
                    if self.is_active_ambient_store_class(class)
                        || self.is_verified_ambient_store_class_method(class, key)
                    {
                        return v;
                    }
                    return self.unless_assigned_value(key, v, class);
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
                    if let Some(v) = self.ambient_store_get_client(class, key) {
                        return v;
                    }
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
        // Reject any accessor named `key` or any DB-tainted write to `key`/class
        // (process-dependent checks must not be cached across processes).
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
        let cache_key = (class.key(), key.to_owned());
        if let Some(&cached) = self.ambient_static_audit_cache.get(&cache_key) {
            return cached;
        }
        let ok = self.ambient_wrapper_method_unwritten_static(class, key);
        self.ambient_static_audit_cache.insert(cache_key, ok);
        ok
    }

    fn ambient_wrapper_method_unwritten_static(&mut self, class: ClassRef<'a>, key: &str) -> bool {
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
        // Audit `class`'s own body: constructor may only write non-`key` static
        // fields on `this` and optionally return `this` or a verified read-only
        // `get`-trap `new Proxy(this, { get })`; other members may not write
        // `this[key]`, write `this` dynamically, read `__proto__`/`constructor`/
        // `prototype`, or hand `this` out.
        let Some(proxy_span) = audit_ambient_class_body(self, class, class_sym, key) else {
            return false;
        };
        // When the project has ZERO un-scoped dynamic writes, ZERO static writes
        // or accessors to `key`, ZERO `this_fields` writes on `class.key`, ZERO
        // global/symbol/builtin tampering, and ZERO static writes/accessors to
        // runtime/proxy/ALS/Prisma/reflection methods or global constructors:
        // - `AmbientMethodWriteAudit` still runs in full across all files (with
        //   benign builtin rules enabled),
        // - `audit_runtime_base_imports` still runs in full,
        // - holder classes are audited by `HolderFieldIntegrityAudit` +
        //   `holder_class_decorators_safe` + DI-override checks (Regime 2),
        //   instead of full Regime 1 dynamic-write escape isolation.
        let no_dynamic_writes = !self.writes.writes_dynamic()
            && !self.writes.writes_prop_or_field_static(key)
            && !self.writes.accessor(key)
            && !self.writes.symbol_tampered
            && !self
                .writes
                .this_fields
                .iter()
                .any(|(c, f)| c.key() == class.key() && f == key)
            && [
                "has",
                "add",
                "delete",
                "clear",
                "bind",
                "call",
                "apply",
                "get",
                "getStore",
                "run",
                "$transaction",
                "_transactionWithCallback",
                "prototype",
                "__proto__",
                "constructor",
                "Proxy",
                "Reflect",
                "Object",
                "Function",
                "eval",
                "AsyncLocalStorage",
                "Set",
                "RegExp",
                "test",
                "exec",
                "structuredClone",
                "Array",
                "Buffer",
                "defineProperty",
                "getOwnPropertyDescriptor",
                "getPrototypeOf",
                "hasOwnProperty",
                "toString",
                "getMetadata",
                "hasMetadata",
                "getMetadataKeys",
                "getOwnMetadata",
                "hasOwnMetadata",
                "getOwnMetadataKeys",
            ]
            .iter()
            .all(|p| !self.writes.writes_prop_or_accessor_static(p));
        // Compute the project-wide transitive closure of classes holding
        // `class` (e.g. `OrdersRepo -> OrdersService -> OrdersController`).
        let Some(tracked) = self.collect_tracked_holders(class, class_sym) else {
            return false;
        };
        // Reject any tracked holder class (or any ancestor in its `extends`
        // chain) that defines a getter/setter, `accessor`, computed member,
        // initialized property for a holder field, or an unresolved superclass
        // (so constructor `this.db = db` cannot be intercepted by a base setter).
        if !self.holder_field_superclass_chain_safe(&tracked) {
            return false;
        }
        // Audit every imported `PrismaClient` and `AsyncLocalStorage` binding
        // across the project so `(PrismaClient as any)[p][k] = ...` and
        // `(AsyncLocalStorage as any)[p][r] = ...` fail closed.
        if !self.audit_runtime_base_imports() {
            return false;
        }
        // Collect spans of unexported top-level helper functions in `class.file`
        // that are exclusively referenced from the verified constructor `Proxy`
        // (already structurally audited by `is_safe_ambient_proxy_new`).
        let proxy_helper_spans: Vec<Span> = proxy_span
            .map(|ps| collect_exclusive_proxy_helper_spans(&self.p.files[class.file], ps))
            .unwrap_or_default();
        // Whole-project AST audit: always enforce reflection, global-root,
        // prototype, `.constructor`, `.call`/`.apply`/`.bind`, and
        // blocked-receiver checks; when `no_dynamic_writes` holds, relax only
        // audited benign builtin uses.
        let mut used_member_eval = false;
        let mut has_non_method_this = false;
        for (file, source) in self.p.files.iter().enumerate() {
            let sem = &source.semantic;
            let mut write_audit = AmbientMethodWriteAudit {
                p: self.p,
                file,
                sem,
                imports: &source.imports,
                key,
                proxy_span: (file == class.file).then_some(proxy_span).flatten(),
                proxy_helper_spans: if file == class.file {
                    &proxy_helper_spans
                } else {
                    &[]
                },
                allow_benign_builtins: no_dynamic_writes,
                allowed_callee_spans: HashSet::new(),
                allowed_object_spans: HashSet::new(),
                allowed_proto_spans: HashSet::new(),
                allowed_reflect_spans: HashSet::new(),
                allowed_eval_member_spans: HashSet::new(),
                used_member_eval: false,
                has_non_method_this: false,
                class_depth: 0,
                next_fn_is_class_method: false,
                non_class_fn_depth: 0,
                unsafe_found: false,
            };
            write_audit.visit_program(source.program);
            if write_audit.unsafe_found {
                return false;
            }
            used_member_eval |= write_audit.used_member_eval;
            has_non_method_this |= write_audit.has_non_method_this;
        }
        // Allowing `<obj>.eval(...)` (e.g. Redis Lua) requires that no
        // standalone non-method `function` can return sloppy-mode `this`
        // (`globalThis`).
        if used_member_eval && has_non_method_this {
            return false;
        }
        if no_dynamic_writes {
            return self
                .audit_tracked_holders_no_dynamic_writes(class, class_sym, proxy_span, &tracked);
        }
        // Regime 1 (`!no_dynamic_writes`): full escape isolation so tracked
        // classes/instances can never reach an unrelated dynamic write.
        let mut ctor_new_spans: HashMap<FileId, Vec<(Span, ClassSym)>> = HashMap::new();
        let mut factory_new_spans: HashMap<FileId, HashSet<Span>> = HashMap::new();
        let mut factory_arg_spans: HashMap<FileId, HashSet<Span>> = HashMap::new();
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
                && !self.holder_class_decorators_safe(cref, &tracked)
            {
                return false;
            }
            let Some(class_refs) = self.module_references(cls_file, cls_sym) else {
                return false;
            };
            for (at, node) in class_refs {
                let sem = &self.p.files[at].semantic;
                if let Some(ref_info) = safe_ambient_class_ref(
                    self,
                    at,
                    node,
                    is_primary && at == class.file,
                    proxy_span,
                    is_primary,
                    &tracked,
                ) {
                    if let Some(mod_cls) = ref_info.module_cls {
                        module_classes.insert(mod_cls);
                    }
                    if let Some((new_span, arg_spans)) = ref_info.factory_provider {
                        factory_new_spans.entry(at).or_default().insert(new_span);
                        factory_arg_spans.entry(at).or_default().extend(arg_spans);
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
        // Audit every `@Module` class registering a tracked class (transitively
        // through parent `@Module({ imports/exports })` classes): each may only
        // be referenced inside `@Module({ imports/exports: [...] })` or
        // `NestFactory.create(Mod, ...)`.
        let mut mod_queue: Vec<ClassSym> = module_classes.iter().copied().collect();
        while let Some((mod_file, mod_sym)) = mod_queue.pop() {
            let Some(mod_refs) = self.module_references(mod_file, mod_sym) else {
                return false;
            };
            for (at, node) in mod_refs {
                let Some(parent_mod) = is_safe_module_class_ref(self, at, node) else {
                    return false;
                };
                if let Some(pm) = parent_mod
                    && module_classes.insert(pm)
                {
                    mod_queue.push(pm);
                }
            }
        }
        for file in 0..self.p.files.len() {
            if !audit_ambient_instances_in_file(
                self,
                file,
                &tracked,
                ctor_new_spans.get(&file),
                factory_new_spans.get(&file),
                factory_arg_spans.get(&file),
            ) {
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

    /// Resolves a class's direct `extends Parent` heritage statically using `&self`.
    fn resolve_static_super_class(&self, cls: ClassRef<'a>) -> Option<ClassRef<'a>> {
        let heritage = cls.class.heritage.as_ref()?;
        let Expression::Identifier(id) = strip_parens(&heritage.expression) else {
            return None;
        };
        let (df, ds) = self.declaration_through_barrels(cls.file, id)?;
        let AstKind::Class(c) = self.p.files[df].semantic.symbol_declaration(ds).kind() else {
            return None;
        };
        Some(ClassRef { file: df, class: c })
    }

    /// Verifies that no tracked holder class or any ancestor in its `extends`
    /// chain defines a getter, setter, `accessor`, computed member, or
    /// initialized property for a holder field, and that every ancestor class
    /// resolves to a project class.
    fn holder_field_superclass_chain_safe(&self, tracked: &TrackedHolders<'a>) -> bool {
        for (&cls_id, fields) in &tracked.fields {
            let Some(&cls) = tracked.class_refs.get(&cls_id) else {
                return false;
            };
            let mut queue: Vec<ClassRef<'a>> = vec![cls];
            let mut seen: HashSet<usize> = HashSet::new();
            while let Some(c) = queue.pop() {
                if !seen.insert(c.key()) {
                    continue;
                }
                for elem in &c.class.body.body {
                    match elem {
                        ClassElement::MethodDefinition(m)
                            if matches!(
                                m.kind,
                                MethodDefinitionKind::Get | MethodDefinitionKind::Set
                            ) =>
                        {
                            let bad = match m
                                .key
                                .static_name()
                                .and_then(|n| n.as_str().map(str::to_owned))
                            {
                                Some(name) => fields.contains_key(&name),
                                None => true,
                            };
                            if bad {
                                return false;
                            }
                        }
                        ClassElement::AccessorProperty(a) => {
                            let bad = match a
                                .key
                                .static_name()
                                .and_then(|n| n.as_str().map(str::to_owned))
                            {
                                Some(name) => fields.contains_key(&name),
                                None => true,
                            };
                            if bad {
                                return false;
                            }
                        }
                        ClassElement::PropertyDefinition(p) if !p.r#static => {
                            let bad = match p
                                .key
                                .static_name()
                                .and_then(|n| n.as_str().map(str::to_owned))
                            {
                                Some(name) => fields.contains_key(&name) && p.value.is_some(),
                                None => true,
                            };
                            if bad {
                                return false;
                            }
                        }
                        _ => {}
                    }
                }
                if let Some(heritage) = &c.class.heritage {
                    match strip_parens(&heritage.expression) {
                        Expression::CallExpression(call) => {
                            let mut bases = Vec::new();
                            if !self.collect_mixin_base_classes(c.file, call, 0, &mut bases) {
                                return false;
                            }
                            queue.extend(bases);
                        }
                        _ => {
                            let Some(parent) = self.resolve_static_super_class(c) else {
                                return false;
                            };
                            queue.push(parent);
                        }
                    }
                }
            }
        }
        true
    }

    /// Regime 2 (`no_dynamic_writes`) holder integrity audit:
    /// 1. Enforces full Regime 1 escape isolation on the primary ambient class
    ///    and its `@Module` registrations, plus transitive confinement of every
    ///    primary ambient client instance across the project.
    /// 2. Requires every tracked class to be unmutated, unredeclared, and carry
    ///    only audited metadata/param decorators.
    /// 3. Rejects every static write or accessor anywhere in the project on any
    ///    holder field name (blocks `Object.assign(h, { db: plain })`, `h.db = ...`).
    /// 4. Audits every NestJS custom provider object `{ provide: ..., ... }` in
    ///    the project: `provide:` must be a statically-known non-tracked token
    ///    (or an identity `{ provide: C, useClass/useExisting: C }` on a tracked
    ///    non-primary class).
    /// 5. Audits holder field and `this` integrity on every tracked holder class.
    fn audit_tracked_holders_no_dynamic_writes(
        &self,
        primary_class: ClassRef<'a>,
        primary_sym: SymbolId,
        proxy_span: Option<Span>,
        tracked: &TrackedHolders<'a>,
    ) -> bool {
        let primary_id = (primary_class.file, primary_sym);
        for &(cls_file, cls_sym) in &tracked.classes {
            let is_primary = (cls_file, cls_sym) == primary_id;
            let cls_sem = &self.p.files[cls_file].semantic;
            if cls_sem.scoping().symbol_redeclarations(cls_sym).len() > 1
                || self.is_mutated(cls_file, cls_sym)
            {
                return false;
            }
            if !is_primary
                && let Some(&cref) = tracked.class_refs.get(&(cls_file, cls_sym))
                && !self.holder_class_decorators_safe(cref, tracked)
            {
                return false;
            }
        }
        // 1. Full Regime 1 class-reference isolation for the primary ambient
        //    class and its `@Module` registrations (blocks `provider(DbService, fake)`,
        //    `DbService.prototype`, aliasing `DbService`, etc.).
        let mut primary_new_spans: HashMap<FileId, Vec<Span>> = HashMap::new();
        let mut primary_factory_new_spans: HashMap<FileId, HashSet<Span>> = HashMap::new();
        let mut primary_factory_arg_spans: HashMap<FileId, HashSet<Span>> = HashMap::new();
        let mut module_classes: HashSet<ClassSym> = HashSet::new();
        let Some(primary_refs) = self.module_references(primary_class.file, primary_sym) else {
            return false;
        };
        for (at, node) in primary_refs {
            let sem = &self.p.files[at].semantic;
            let Some(ref_info) = safe_ambient_class_ref(
                self,
                at,
                node,
                at == primary_class.file,
                proxy_span,
                true,
                tracked,
            ) else {
                return false;
            };
            if let Some(mod_cls) = ref_info.module_cls {
                module_classes.insert(mod_cls);
            }
            if let Some((new_span, arg_spans)) = ref_info.factory_provider {
                primary_factory_new_spans
                    .entry(at)
                    .or_default()
                    .insert(new_span);
                primary_factory_arg_spans
                    .entry(at)
                    .or_default()
                    .extend(arg_spans);
            }
            if let Some(new_span) = new_expr_of_callee_node(sem, node) {
                primary_new_spans.entry(at).or_default().push(new_span);
            }
        }
        let mut mod_queue: Vec<ClassSym> = module_classes.iter().copied().collect();
        while let Some((mod_file, mod_sym)) = mod_queue.pop() {
            let Some(mod_refs) = self.module_references(mod_file, mod_sym) else {
                return false;
            };
            for (at, node) in mod_refs {
                let Some(parent_mod) = is_safe_module_class_ref(self, at, node) else {
                    return false;
                };
                if let Some(pm) = parent_mod
                    && module_classes.insert(pm)
                {
                    mod_queue.push(pm);
                }
            }
        }
        // 2. Reject any non-fresh static write or accessor anywhere in the
        //    project to any holder field name (catches `Object.assign(h, { db: plain })`,
        //    `svc.db = fake`, `Object.prototype.db = ...`, etc.).
        //    For primary ambient fields, any non-fresh static write fails closed;
        //    for transitive holder fields, allow only when every holder class
        //    declaring that field has zero escaping references (so no external
        //    write can alias an instance of it even under TS type erasure) AND
        //    every write is a direct `this.f = ...` / `id.f = ...` on a disjoint
        //    concrete non-tracked class (never `Object.assign` or prototype).
        for (&cls_id, fields) in &tracked.fields {
            for (field_name, target) in fields {
                if self.writes.accessor(field_name) {
                    return false;
                }
                if self.writes.writes_prop_or_accessor_static(field_name) {
                    let disjoint_ok = *target != Some(primary_id)
                        && self.holder_class_instances_never_escape(cls_id, tracked)
                        && self.all_non_fresh_writes_to_field_are_disjoint_typed(
                            field_name, tracked, false, false,
                        );
                    if !disjoint_ok {
                        return false;
                    }
                }
            }
        }
        // Reject any non-fresh static write (or dynamic accessor) anywhere in
        // the project to any method name of a tracked holder class (catches
        // monkeypatching `(repo as any).markShipped = ...` or
        // `(s as any).orders.markShipped = ...`). An unrelated non-ancestor
        // class's static `get foo()` cannot intercept a tracked holder method
        // because `holder_field_superclass_chain_safe` already verifies the
        // tracked class and its entire superclass chain have no accessors and
        // `AmbientMethodWriteAudit` blocks `defineProperty`/`prototype`/`__defineGetter__`.
        for (&cls_id, methods) in &tracked.methods {
            for method_name in methods {
                if self.writes.writes_prop_or_field_static(method_name) {
                    let disjoint_ok = cls_id != primary_id
                        && self.holder_class_instances_never_escape(cls_id, tracked)
                        && self.all_non_fresh_writes_to_field_are_disjoint_typed(
                            method_name,
                            tracked,
                            false,
                            false,
                        );
                    if !disjoint_ok {
                        return false;
                    }
                }
            }
        }
        // Reject any non-fresh static write (or dynamic accessor) anywhere in
        // the project to a tracked entity's Prisma delegate name (e.g.
        // `t.db.order = ...`) or Prisma query/mutation method name unless every
        // write is a direct `this.<prop> = ...` on a disjoint concrete
        // non-tracked class or fresh literal/constructed local (never trusting
        // TS type annotations or destructuring/for-in/for-of targets).
        const PRISMA_DELEGATE_METHODS: &[&str] = &[
            "create",
            "createMany",
            "createManyAndReturn",
            "update",
            "updateMany",
            "updateManyAndReturn",
            "delete",
            "deleteMany",
            "upsert",
            "findUnique",
            "findUniqueOrThrow",
            "findFirst",
            "findFirstOrThrow",
            "findMany",
            "$queryRaw",
            "$executeRaw",
            "$queryRawUnsafe",
            "$executeRawUnsafe",
        ];
        for ent in &self.ents {
            let mut chars = ent.name.chars();
            let del = match chars.next() {
                Some(first) => format!("{}{}", first.to_ascii_lowercase(), chars.as_str()),
                None => continue,
            };
            if self.writes.writes_prop_or_field_static(&del)
                && !self.all_non_fresh_writes_to_field_are_disjoint_typed(&del, tracked, true, true)
            {
                return false;
            }
        }
        for &pm in PRISMA_DELEGATE_METHODS {
            if self.writes.writes_prop_or_field_static(pm)
                && !self.all_non_fresh_writes_to_field_are_disjoint_typed(pm, tracked, true, false)
            {
                return false;
            }
        }
        // 3. Audit EVERY custom provider object `{ provide: X, ... }` across the
        //    project: reject computed/spread keys, non-static `provide:` tokens
        //    (e.g. helper param `provide: token`, `provide: Tokens.Db`, `DbService!`),
        //    any override of `primary_id`, and any non-identity replacement of a
        //    tracked holder class.
        for (file, source) in self.p.files.iter().enumerate() {
            let sem = &source.semantic;
            for node in sem.nodes().iter() {
                let AstKind::ObjectExpression(obj) = node.kind() else {
                    continue;
                };
                let mut provide_expr: Option<&'a Expression<'a>> = None;
                let mut has_provider_binding_key = false;
                let mut has_computed_or_spread = false;
                for prop in &obj.properties {
                    match prop {
                        ObjectPropertyKind::ObjectProperty(p) => {
                            if p.key.is_specific_static_name("provide") {
                                provide_expr = Some(&p.value);
                            } else if let Some(k) = p.key.static_name() {
                                if matches!(
                                    k.as_str(),
                                    Some("useValue" | "useFactory" | "useClass" | "useExisting")
                                ) {
                                    has_provider_binding_key = true;
                                }
                            } else {
                                has_computed_or_spread = true;
                            }
                        }
                        _ => {
                            has_computed_or_spread = true;
                        }
                    }
                }
                if has_provider_binding_key && has_computed_or_spread {
                    return false;
                }
                let Some(provide_expr) = provide_expr else {
                    continue;
                };
                if has_computed_or_spread {
                    return false;
                }
                // Only unwrap plain parentheses (reject `DbService!`, `as any`, etc.).
                let mut pe = provide_expr;
                while let Expression::ParenthesizedExpression(p) = pe {
                    pe = &p.expression;
                }
                match pe {
                    Expression::StringLiteral(_) => {
                        if self.provider_obj_exposes_tracked(file, obj, None, tracked, false) {
                            return false;
                        }
                        continue;
                    }
                    Expression::Identifier(id) => {
                        if self.is_nestjs_core_import(file, pe, "APP_GUARD")
                            || self.is_nestjs_core_import(file, pe, "APP_INTERCEPTOR")
                            || self.is_nestjs_core_import(file, pe, "APP_FILTER")
                            || self.is_nestjs_core_import(file, pe, "APP_PIPE")
                        {
                            continue;
                        }
                        if let Some((df, ds)) = self.declaration_through_barrels(file, id) {
                            if (df, ds) == primary_id {
                                return false;
                            }
                            if tracked.classes.contains(&(df, ds)) {
                                // Only allow exact identity `{ provide: C, useClass/useExisting: C }`.
                                let mut saw_identity = false;
                                for p in &obj.properties {
                                    let ObjectPropertyKind::ObjectProperty(op) = p else {
                                        return false;
                                    };
                                    match op
                                        .key
                                        .static_name()
                                        .and_then(|n| n.as_str().map(str::to_owned))
                                        .as_deref()
                                    {
                                        Some("provide") => {}
                                        Some("useClass" | "useExisting") => {
                                            saw_identity = true;
                                            let mut ve = &op.value;
                                            while let Expression::ParenthesizedExpression(par) = ve
                                            {
                                                ve = &par.expression;
                                            }
                                            let ok = matches!(
                                                ve,
                                                Expression::Identifier(vid)
                                                    if self.declaration_through_barrels(file, vid)
                                                        == Some((df, ds))
                                            );
                                            if !ok {
                                                return false;
                                            }
                                        }
                                        _ => return false,
                                    }
                                }
                                if !saw_identity {
                                    return false;
                                }
                                continue;
                            }
                            // Non-tracked project symbol: must be a class declaration
                            // or an unmutated `const` string/Symbol injection token
                            // (rejects function parameters like `provide: token`),
                            // and cannot alias/inject a tracked holder class whose
                            // holder fields may be mutated or the primary ambient client.
                            if self.provider_obj_exposes_tracked(file, obj, None, tracked, false) {
                                return false;
                            }
                            let dsem = &self.p.files[df].semantic;
                            let is_safe_token_decl = match dsem.symbol_declaration(ds).kind() {
                                AstKind::Class(_) => true,
                                AstKind::VariableDeclarator(vd)
                                    if !dsem.scoping().symbol_is_mutated(ds)
                                        && dsem.scoping().symbol_redeclarations(ds).len() <= 1 =>
                                {
                                    vd.init.as_ref().is_some_and(|init| {
                                        let init = strip_parens(init);
                                        matches!(init, Expression::StringLiteral(_))
                                            || crate::extract::writes::is_safe_symbol_key_expr(
                                                self.p, df, dsem, init, false,
                                            )
                                    })
                                }
                                _ => false,
                            };
                            if !is_safe_token_decl {
                                return false;
                            }
                            continue;
                        }
                        // External package import token (e.g. `HttpService` from `@nestjs/axios`):
                        // cannot alias/inject ANY tracked holder class.
                        if self.provider_obj_exposes_tracked(file, obj, None, tracked, true) {
                            return false;
                        }
                        let is_external_pkg_token = self
                            .symbol_of(file, id)
                            .and_then(|s| self.p.files[file].imports.get(&s))
                            .is_some_and(|imp| {
                                !imp.specifier.starts_with('.')
                                    && !imp.specifier.starts_with('/')
                                    && self.p.resolve(file, &imp.specifier).is_none()
                            });
                        if !is_external_pkg_token {
                            return false;
                        }
                    }
                    _ => return false,
                }
            }
        }
        // 4. Transitive confinement of every primary ambient client instance
        //    across the project (blocks passing `this.db` / `db` to `apply(...)`,
        //    dynamic reflection helpers, `Object.defineProperty`, external code).
        for file in 0..self.p.files.len() {
            if !audit_primary_instances_in_file_regime2(
                self,
                file,
                primary_id,
                tracked,
                primary_new_spans.get(&file),
                primary_factory_new_spans.get(&file),
                primary_factory_arg_spans.get(&file),
            ) {
                return false;
            }
        }
        // 5. Audit holder field & `this` integrity on every tracked holder class.
        for (&cls_id, fields) in &tracked.fields {
            let Some(&cls) = tracked.class_refs.get(&cls_id) else {
                return false;
            };
            let own_methods = tracked.methods.get(&cls_id).cloned().unwrap_or_default();
            let own_private_methods = collect_private_methods(cls.class);
            let mut audit = HolderFieldIntegrityAudit {
                ex: self,
                file: cls.file,
                cls_ref: cls,
                primary_id,
                fields,
                own_methods: &own_methods,
                own_private_methods: &own_private_methods,
                tracked,
                in_constructor: false,
                ctor_tracked_params: HashMap::new(),
                unsafe_found: false,
            };
            audit.visit_class(cls.class);
            if audit.unsafe_found {
                return false;
            }
        }
        true
    }

    /// Returns `true` iff no instance of tracked holder `cls_id` can escape to
    /// external/unrelated code (every class reference passes
    /// `safe_ambient_class_ref`, no `new Cls(...)` or param/var typed `Cls`
    /// escapes, and no holder field pointing to `cls_id` escapes).
    fn holder_class_instances_never_escape(
        &self,
        cls_id: ClassSym,
        tracked: &TrackedHolders<'a>,
    ) -> bool {
        let Some(refs) = self.module_references(cls_id.0, cls_id.1) else {
            return false;
        };
        for (at, node) in refs {
            let sem = &self.p.files[at].semantic;
            if new_expr_of_callee_node(sem, node).is_some() {
                return false;
            }
            if safe_ambient_class_ref(self, at, node, false, None, false, tracked).is_none() {
                return false;
            }
        }
        // Ensure no other class holds `cls_id` in a field and no param/var is
        // typed as `cls_id` outside a constructor.
        for fields in tracked.fields.values() {
            if fields.values().any(|t| *t == Some(cls_id)) {
                return false;
            }
        }
        for (file, source) in self.p.files.iter().enumerate() {
            let sem = &source.semantic;
            for node in sem.nodes().iter() {
                match node.kind() {
                    AstKind::FormalParameter(p) => {
                        let mut visited = HashSet::new();
                        if p.type_annotation.as_deref().is_some_and(|t| {
                            self.type_matches_tracked(
                                file,
                                &t.type_annotation,
                                &HashSet::from([cls_id]),
                                0,
                                &mut visited,
                            ) == Some(Some(cls_id))
                        }) {
                            return false;
                        }
                    }
                    AstKind::VariableDeclarator(d) => {
                        let mut visited = HashSet::new();
                        if d.type_annotation.as_deref().is_some_and(|t| {
                            self.type_matches_tracked(
                                file,
                                &t.type_annotation,
                                &HashSet::from([cls_id]),
                                0,
                                &mut visited,
                            ) == Some(Some(cls_id))
                        }) {
                            return false;
                        }
                    }
                    _ => {}
                }
            }
        }
        true
    }

    /// Returns `true` iff every write/assign to property `field_name` across
    /// the entire project is either:
    /// - `this.<field_name> = ...` inside a non-tracked class (not an ancestor
    ///   of any tracked class), OR
    /// - `id.<field_name> = ...` where `id` is a local/parameter with an
    ///   explicit type annotation resolving to a concrete non-tracked project
    ///   class or interface (never `any`, `unknown`, `object`, union, generic,
    ///   or any tracked class/ancestor), OR
    /// - a fresh local object literal `{ <field_name>: ... }` / fresh
    ///   `Object.assign(freshThis, ...)`.
    ///
    /// Rejects `Object.assign(nonFresh, { <field_name>: ... })`, `delete`,
    /// computed writes, prototype writes, and untyped/`any` writes.
    fn all_non_fresh_writes_to_field_are_disjoint_typed(
        &self,
        field_name: &str,
        tracked: &TrackedHolders<'a>,
        strict_no_annotated_alias: bool,
        for_prisma_delegate: bool,
    ) -> bool {
        // Collect all tracked classes AND all their ancestor classes so a write
        // typed as a base class of a tracked holder is also rejected.
        let mut forbidden_classes: HashSet<ClassSym> = tracked.classes.clone();
        for &cref in tracked.class_refs.values() {
            let mut cur = cref;
            let mut seen = HashSet::new();
            while seen.insert(cur.key()) {
                if let Some(parent) = self.resolve_static_super_class(cur) {
                    if let Some(pid) = parent.class.id.as_ref().and_then(|i| i.symbol_id.get()) {
                        forbidden_classes.insert((parent.file, pid));
                    }
                    cur = parent;
                } else {
                    break;
                }
            }
        }
        let is_disjoint_type = |file: FileId, ty: &'a TSType<'a>| -> bool {
            let TSType::TSTypeReference(r) = ty else {
                return false;
            };
            let TSTypeName::IdentifierReference(id) = &r.type_name else {
                return false;
            };
            let Some((df, ds)) = self.declaration_through_barrels(file, id) else {
                return false;
            };
            if forbidden_classes.contains(&(df, ds)) {
                return false;
            }
            matches!(
                self.p.files[df].semantic.symbol_declaration(ds).kind(),
                AstKind::Class(_)
            )
        };
        for (file, source) in self.p.files.iter().enumerate() {
            let sem = &source.semantic;
            let nodes = sem.nodes();
            for node in nodes.iter() {
                match node.kind() {
                    AstKind::AssignmentExpression(a) => {
                        let Some(simple) = a.left.as_simple_assignment_target() else {
                            if assignment_target_writes_member(&a.left, field_name) {
                                return false;
                            }
                            continue;
                        };
                        let Some(m) = simple_target_member(simple) else {
                            continue;
                        };
                        if !m
                            .static_property_name()
                            .and_then(|n| n.as_str())
                            .is_some_and(|s| s == field_name)
                        {
                            continue;
                        }
                        // For a Prisma delegate name (e.g. `user`), assigning a plain
                        // data object literal (`request.user = { id, email, status }`)
                        // with no spreads, no computed keys, no method properties,
                        // no `__proto__`, and no Prisma delegate method keys can never
                        // install a working DB delegate on `tx` (any subsequent
                        // `tx.<delegate>.<op>(...)` would throw `TypeError`).
                        if for_prisma_delegate
                            && a.operator == oxc_ast::ast::AssignmentOperator::Assign
                            && is_non_delegate_plain_object_lit(&a.right)
                        {
                            continue;
                        }
                        match strip_parens(m.object()) {
                            Expression::ThisExpression(_) => {
                                let ok =
                                    enclosing_class_ref(self, file, node.id()).is_some_and(|cls| {
                                        cls.class
                                            .id
                                            .as_ref()
                                            .and_then(|i| i.symbol_id.get())
                                            .is_some_and(|sym| {
                                                !forbidden_classes.contains(&(cls.file, sym))
                                            })
                                    });
                                if !ok {
                                    return false;
                                }
                            }
                            Expression::Identifier(id) => {
                                let Some(sym) = id
                                    .reference_id
                                    .get()
                                    .and_then(|r| sem.scoping().get_reference(r).symbol_id())
                                else {
                                    return false;
                                };
                                if sem.scoping().symbol_is_mutated(sym) {
                                    return false;
                                }
                                let ok = match sem.symbol_declaration(sym).kind() {
                                    AstKind::FormalParameter(p) => {
                                        !strict_no_annotated_alias
                                            && p.type_annotation.as_deref().is_some_and(|t| {
                                                is_disjoint_type(file, &t.type_annotation)
                                            })
                                    }
                                    AstKind::VariableDeclarator(vd) => {
                                        (!strict_no_annotated_alias
                                            && vd.type_annotation.as_deref().is_some_and(|t| {
                                                is_disjoint_type(file, &t.type_annotation)
                                            }))
                                            || vd.init.as_ref().is_some_and(|init| {
                                                match strip_parens(init) {
                                                    Expression::ObjectExpression(_) => true,
                                                    Expression::NewExpression(n) => {
                                                        if !strict_no_annotated_alias {
                                                            true
                                                        } else {
                                                            matches!(
                                                                strip_parens(&n.callee),
                                                                Expression::Identifier(cid)
                                                                    if self
                                                                        .declaration_through_barrels(
                                                                            file, cid,
                                                                        )
                                                                        .is_some_and(|(df, ds)| {
                                                                            !forbidden_classes
                                                                                .contains(&(df, ds))
                                                                                && matches!(
                                                                                    self.p.files[df]
                                                                                        .semantic
                                                                                        .symbol_declaration(ds)
                                                                                        .kind(),
                                                                                    AstKind::Class(_)
                                                                                )
                                                                        })
                                                            )
                                                        }
                                                    }
                                                    Expression::CallExpression(get_req_call) => {
                                                        self.is_execution_context_get_request(
                                                            file,
                                                            get_req_call,
                                                        )
                                                    }
                                                    _ => false,
                                                }
                                            })
                                    }
                                    _ => false,
                                };
                                if !ok {
                                    return false;
                                }
                            }
                            _ => return false,
                        }
                    }
                    AstKind::ForInStatement(fi) => {
                        if let Some(t) = fi.left.as_assignment_target()
                            && assignment_target_writes_member(t, field_name)
                        {
                            return false;
                        }
                    }
                    AstKind::ForOfStatement(fo) => {
                        if let Some(t) = fo.left.as_assignment_target()
                            && assignment_target_writes_member(t, field_name)
                        {
                            return false;
                        }
                    }
                    AstKind::UpdateExpression(u) => {
                        if let Some(m) = simple_target_member(&u.argument)
                            && m.static_property_name()
                                .and_then(|n| n.as_str())
                                .is_some_and(|s| s == field_name)
                        {
                            return false;
                        }
                    }
                    AstKind::UnaryExpression(u) if u.operator == UnaryOperator::Delete => {
                        if let Some(m) = strip_parens(&u.argument).as_member_expression()
                            && m.static_property_name()
                                .and_then(|n| n.as_str())
                                .is_some_and(|s| s == field_name)
                        {
                            return false;
                        }
                    }
                    AstKind::CallExpression(c) => {
                        // Reject `Object.assign(nonFresh, { <field_name>: ... })`.
                        if let Expression::StaticMemberExpression(m) = strip_parens(&c.callee)
                            && m.property.name == "assign"
                            && is_unshadowed_global(sem, &m.object, "Object")
                        {
                            let touches_field = c.arguments.iter().skip(1).any(|arg| {
                                matches!(
                                    arg.as_expression().map(strip_parens),
                                    Some(Expression::ObjectExpression(o))
                                        if o.properties.iter().any(|p| match p {
                                            ObjectPropertyKind::ObjectProperty(op) => {
                                                op.key.is_specific_static_name(field_name)
                                            }
                                            _ => false,
                                        })
                                )
                            });
                            if touches_field {
                                let fresh_target = c
                                    .arguments
                                    .first()
                                    .and_then(Argument::as_expression)
                                    .map(strip_parens)
                                    .is_some_and(|e| matches!(e, Expression::ObjectExpression(_)));
                                if !fresh_target {
                                    return false;
                                }
                            }
                        }
                    }
                    _ => {}
                }
            }
        }
        true
    }

    /// NestJS guard/interceptor pattern:
    /// `const req = context.switchToHttp().getRequest(); req.user = ...`
    /// Safe even under TS type erasure when nothing in the project defines or
    /// writes `switchToHttp`/`getRequest` and `context` is an unmutated
    /// parameter typed as `@nestjs/common`'s `ExecutionContext`.
    fn is_execution_context_get_request(
        &self,
        file: FileId,
        get_req_call: &oxc_ast::ast::CallExpression<'a>,
    ) -> bool {
        if self.writes.defines_method("switchToHttp")
            || self.writes.defines_method("getRequest")
            || self.writes.writes_prop_or_accessor_static("switchToHttp")
            || self.writes.writes_prop_or_accessor_static("getRequest")
            || !get_req_call.arguments.is_empty()
        {
            return false;
        }
        let Some(gm) = strip_parens(&get_req_call.callee).as_member_expression() else {
            return false;
        };
        if gm.static_property_name().and_then(|n| n.as_str()) != Some("getRequest") {
            return false;
        }
        let Expression::CallExpression(sw_call) = strip_parens(gm.object()) else {
            return false;
        };
        if !sw_call.arguments.is_empty() {
            return false;
        }
        let Some(sm) = strip_parens(&sw_call.callee).as_member_expression() else {
            return false;
        };
        if sm.static_property_name().and_then(|n| n.as_str()) != Some("switchToHttp") {
            return false;
        }
        let Expression::Identifier(ctx_id) = strip_parens(sm.object()) else {
            return false;
        };
        let sem = &self.p.files[file].semantic;
        let Some(csym) = ctx_id
            .reference_id
            .get()
            .and_then(|r| sem.scoping().get_reference(r).symbol_id())
        else {
            return false;
        };
        if sem.scoping().symbol_is_mutated(csym) {
            return false;
        }
        let AstKind::FormalParameter(fp) = sem.symbol_declaration(csym).kind() else {
            return false;
        };
        let Some(ta) = fp.type_annotation.as_deref() else {
            return false;
        };
        let TSType::TSTypeReference(tr) = &ta.type_annotation else {
            return false;
        };
        let TSTypeName::IdentifierReference(tid) = &tr.type_name else {
            return false;
        };
        self.symbol_of(file, tid)
            .and_then(|ts| self.p.files[file].imports.get(&ts))
            .is_some_and(|imp| {
                imp.specifier == "@nestjs/common"
                    && matches!(&imp.name, crate::project::ImportName::Named(n) if n == "ExecutionContext")
            })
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

    fn is_verified_external_nestjs_decorator(
        &self,
        file: FileId,
        expr: &'a Expression<'a>,
    ) -> bool {
        self.is_pkg_import_matching(file, expr, "@gvrs/nestjs-hcaptcha", |n| {
            n == "VerifyCaptcha"
        })
    }

    fn is_pkg_import_matching(
        &self,
        file: FileId,
        expr: &'a Expression<'a>,
        pkg: &str,
        pred: impl Fn(&str) -> bool,
    ) -> bool {
        match strip_parens(expr) {
            Expression::Identifier(id) => self
                .symbol_of(file, id)
                .and_then(|s| self.p.files[file].imports.get(&s))
                .is_some_and(|imp| {
                    imp.specifier == pkg
                        && matches!(&imp.name, crate::project::ImportName::Named(n) if pred(n))
                }),
            _ => false,
        }
    }

    fn is_safe_holder_decorator_expr(
        &self,
        file: FileId,
        expr: &'a Expression<'a>,
        pos: HolderDecPos,
        depth: u32,
    ) -> bool {
        if depth > 4 {
            return false;
        }
        let callee = match strip_parens(expr) {
            Expression::CallExpression(c) => strip_parens(&c.callee),
            other => other,
        };
        const CLASS_COMMON: &[&str] = &[
            "Injectable",
            "Controller",
            "Global",
            "UseGuards",
            "UseInterceptors",
            "UsePipes",
            "UseFilters",
            "SetMetadata",
            "SerializeOptions",
        ];
        const METHOD_COMMON: &[&str] = &[
            "Get",
            "Post",
            "Put",
            "Patch",
            "Delete",
            "Options",
            "Head",
            "All",
            "HttpCode",
            "Header",
            "Redirect",
            "Render",
            "Sse",
            "UseGuards",
            "UseInterceptors",
            "UsePipes",
            "UseFilters",
            "SetMetadata",
            "SerializeOptions",
            "Version",
        ];
        const PARAM_COMMON: &[&str] = &[
            "Param",
            "Body",
            "Query",
            "Headers",
            "Req",
            "Request",
            "Res",
            "Response",
            "Ip",
            "HostParam",
            "UploadedFile",
            "UploadedFiles",
            "Inject",
            "Optional",
            "Session",
            "Next",
        ];
        const PROP_COMMON: &[&str] = &["Inject", "Optional"];
        let common_list = match pos {
            HolderDecPos::Class => CLASS_COMMON,
            HolderDecPos::Method => METHOD_COMMON,
            HolderDecPos::Param => PARAM_COMMON,
            HolderDecPos::Prop => PROP_COMMON,
        };
        if common_list
            .iter()
            .any(|name| self.is_nestjs_common_import(file, callee, name))
        {
            return true;
        }
        // Standard metadata-only ecosystem decorators.
        match pos {
            HolderDecPos::Class => {
                if self.is_pkg_import_matching(file, callee, "@nestjs/swagger", |n| {
                    n.starts_with("Api")
                }) || self.is_pkg_import_matching(file, callee, "@nestjs/throttler", |n| {
                    matches!(n, "Throttle" | "SkipThrottle")
                }) || self
                    .is_pkg_import_matching(file, callee, "@nestjs/bullmq", |n| n == "Processor")
                    || self
                        .is_pkg_import_matching(file, callee, "@nestjs/bull", |n| n == "Processor")
                {
                    return true;
                }
            }
            HolderDecPos::Method => {
                if self.is_pkg_import_matching(file, callee, "@nestjs/swagger", |n| {
                    n.starts_with("Api")
                }) || self.is_pkg_import_matching(file, callee, "@nestjs/microservices", |n| {
                    matches!(
                        n,
                        "MessagePattern" | "EventPattern" | "GrpcMethod" | "GrpcStreamMethod"
                    )
                }) || self.is_pkg_import_matching(file, callee, "@nestjs/schedule", |n| {
                    matches!(n, "Cron" | "Interval" | "Timeout")
                }) || self.is_pkg_import_matching(file, callee, "@nestjs/throttler", |n| {
                    matches!(n, "Throttle" | "SkipThrottle")
                }) || self.is_pkg_import_matching(file, callee, "@nestjs/bullmq", |n| {
                    matches!(n, "OnWorkerEvent" | "OnQueueEvent")
                }) || self.is_pkg_import_matching(file, callee, "@nestjs/bull", |n| {
                    matches!(n, "Process" | "OnQueueEvent")
                }) || self.is_verified_external_nestjs_decorator(file, callee)
                {
                    return true;
                }
            }
            HolderDecPos::Param => {
                if self.is_pkg_import_matching(file, callee, "@nestjs/microservices", |n| {
                    matches!(n, "Payload" | "Ctx")
                }) {
                    return true;
                }
            }
            HolderDecPos::Prop => {}
        }
        // Project-defined NestJS metadata / param decorators MUST be invoked
        // as calls (`@Foo(...)`, never bare `@Foo`, which passes the class or
        // prototype directly to `Foo`):
        // - `export const Foo = createParamDecorator(...)` (Param position)
        // - `export const Foo = (...) => SetMetadata(...)` (Class / Method)
        // - `export function Foo(...) { return applyDecorators(d1, d2, ...); }`
        let Expression::CallExpression(_) = strip_parens(expr) else {
            return false;
        };
        let Expression::Identifier(id) = callee else {
            return false;
        };
        let Some((decl_file, decl_sym)) = self.declaration_through_barrels(file, id) else {
            return false;
        };
        let decl_sem = &self.p.files[decl_file].semantic;
        if decl_sem.scoping().symbol_is_mutated(decl_sym)
            || decl_sem.scoping().symbol_redeclarations(decl_sym).len() > 1
        {
            return false;
        }
        let ret_expr: Option<&'a Expression<'a>> =
            match decl_sem.symbol_declaration(decl_sym).kind() {
                AstKind::VariableDeclarator(vd) => {
                    let Some(init) = vd.init.as_ref().map(strip_parens) else {
                        return false;
                    };
                    match init {
                        Expression::CallExpression(c)
                            if pos == HolderDecPos::Param
                                && self.is_nestjs_common_import(
                                    decl_file,
                                    &c.callee,
                                    "createParamDecorator",
                                ) =>
                        {
                            return true;
                        }
                        Expression::ArrowFunctionExpression(a) if !a.r#async => {
                            if let Some(e) = a.body.as_expression() {
                                Some(e)
                            } else if let oxc_ast::ast::ArrowFunctionBody::FunctionBody(b) = &a.body
                            {
                                extract_single_return_after_consts(&b.statements)
                            } else {
                                None
                            }
                        }
                        Expression::FunctionExpression(f) if !f.r#async && !f.generator => f
                            .body
                            .as_ref()
                            .and_then(|b| extract_single_return_after_consts(&b.statements)),
                        _ => None,
                    }
                }
                AstKind::Function(f) if !f.r#async && !f.generator => f
                    .body
                    .as_ref()
                    .and_then(|b| extract_single_return_after_consts(&b.statements)),
                _ => None,
            };
        let Some(ret_expr) = ret_expr else {
            return false;
        };
        match strip_parens(ret_expr) {
            Expression::CallExpression(c)
                if matches!(pos, HolderDecPos::Class | HolderDecPos::Method)
                    && self.is_nestjs_common_import(decl_file, &c.callee, "SetMetadata") =>
            {
                true
            }
            Expression::CallExpression(c)
                if matches!(pos, HolderDecPos::Class | HolderDecPos::Method)
                    && self.is_nestjs_common_import(decl_file, &c.callee, "applyDecorators") =>
            {
                c.arguments.iter().all(|arg| {
                    arg.as_expression().is_some_and(|e| {
                        self.is_safe_holder_decorator_expr(decl_file, e, pos, depth + 1)
                    })
                })
            }
            other => self.is_safe_holder_decorator_expr(decl_file, other, pos, depth + 1),
        }
    }

    /// Checks that an `@Inject(...)` decorator on a constructor parameter or
    /// property whose declared type matches a tracked class in `tracked` does
    /// not override the DI token with a different token (e.g. `@Inject('RAW_DB')`
    /// on `db: DbService` or `@Inject('SHIP_REPO')` on `shipper: OrdersRepo`).
    fn tracked_inject_decorator_safe(
        &self,
        file: FileId,
        dec: &'a Decorator<'a>,
        ty: Option<&'a TSTypeAnnotation<'a>>,
        tracked: &TrackedHolders<'a>,
    ) -> bool {
        let Some(ty) = ty else {
            return true;
        };
        let mut visited = HashSet::new();
        let Some(expected) =
            self.type_matches_tracked(file, &ty.type_annotation, &tracked.classes, 0, &mut visited)
        else {
            return true;
        };
        let (callee, args): (&'a Expression<'a>, &'a [Argument<'a>]) =
            match strip_parens(&dec.expression) {
                Expression::CallExpression(c) => (strip_parens(&c.callee), c.arguments.as_slice()),
                other => (other, &[]),
            };
        if !self.is_nestjs_common_import(file, callee, "Inject") {
            return true;
        }
        let Some(expected_cls) = expected else {
            // Ambiguous / `any` / `unknown` / interface type with `@Inject`:
            // handled by DI `opaque_injection` when called, never treated as a
            // verified tracked class.
            return true;
        };
        // `@Inject()` without an argument injects by declared type.
        let Some(first_arg) = args.first() else {
            return true;
        };
        if args.len() > 1 {
            return false;
        }
        let Some(arg_expr) = first_arg.as_expression() else {
            return false;
        };
        // Unwrap `forwardRef(() => Class)` if present.
        let token_expr = match strip_parens(arg_expr) {
            Expression::CallExpression(c)
                if self.is_nestjs_common_import(file, strip_parens(&c.callee), "forwardRef")
                    && c.arguments.len() == 1 =>
            {
                match c.arguments[0].as_expression().map(strip_parens) {
                    Some(Expression::ArrowFunctionExpression(a)) => {
                        let Some(body_expr) = a.body.as_expression() else {
                            return false;
                        };
                        strip_parens(body_expr)
                    }
                    _ => return false,
                }
            }
            other => other,
        };
        let Expression::Identifier(id) = token_expr else {
            return false;
        };
        self.declaration_through_barrels(file, id) == Some(expected_cls)
    }

    /// Strict positive allowlist for every decorator (class, method, property,
    /// accessor, and parameter including rest) on a transitive holder class.
    fn holder_class_decorators_safe(
        &self,
        cref: ClassRef<'a>,
        tracked: &TrackedHolders<'a>,
    ) -> bool {
        let file = cref.file;
        let check_dec = |d: &'a Decorator<'a>, pos: HolderDecPos| -> bool {
            self.is_safe_holder_decorator_expr(file, &d.expression, pos, 0)
        };
        if !cref
            .class
            .decorators
            .iter()
            .all(|d| check_dec(d, HolderDecPos::Class))
        {
            return false;
        }
        for elem in &cref.class.body.body {
            match elem {
                ClassElement::MethodDefinition(m) => {
                    if !m
                        .decorators
                        .iter()
                        .all(|d| check_dec(d, HolderDecPos::Method))
                    {
                        return false;
                    }
                    let is_ctor = m.kind == MethodDefinitionKind::Constructor;
                    for p in &m.value.params.items {
                        if !p.decorators.iter().all(|d| {
                            check_dec(d, HolderDecPos::Param)
                                && (!is_ctor
                                    || self.tracked_inject_decorator_safe(
                                        file,
                                        d,
                                        p.type_annotation.as_deref(),
                                        tracked,
                                    ))
                        }) {
                            return false;
                        }
                    }
                    if let Some(rest) = &m.value.params.rest
                        && !rest
                            .decorators
                            .iter()
                            .all(|d| check_dec(d, HolderDecPos::Param))
                    {
                        return false;
                    }
                }
                ClassElement::PropertyDefinition(p) => {
                    if !p.decorators.iter().all(|d| {
                        check_dec(d, HolderDecPos::Prop)
                            && (p.r#static
                                || self.tracked_inject_decorator_safe(
                                    file,
                                    d,
                                    p.type_annotation.as_deref(),
                                    tracked,
                                ))
                    }) {
                        return false;
                    }
                }
                ClassElement::AccessorProperty(p) => {
                    if !p.decorators.iter().all(|d| {
                        check_dec(d, HolderDecPos::Prop)
                            && (p.r#static
                                || self.tracked_inject_decorator_safe(
                                    file,
                                    d,
                                    p.type_annotation.as_deref(),
                                    tracked,
                                ))
                    }) {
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
    pub(super) fn audit_runtime_base_imports(&self) -> bool {
        let is_als_spec = |s: &str| matches!(s, "node:async_hooks" | "async_hooks");
        let is_process_spec = |s: &str| matches!(s, "node:process" | "process");
        let is_prisma_spec = |s: &str| s == "@prisma/client" || s.contains("prisma/client");
        let is_nestjs_core_spec = |s: &str| {
            s == "@nestjs/core"
                || s.starts_with("@nestjs/core/")
                || s.contains("nestjs-discovery")
                || s.contains("nestjs-plus/discovery")
        };
        // Closed positive allowlist for `@nestjs/core` exports that cannot
        // enumerate or extract arbitrary DI container instances (`DiscoveryService`,
        // `DiscoveryModule`, `ModulesContainer`, `ModuleRef`, `MetadataScanner`,
        // `LazyModuleLoader`, etc. fail closed).
        let is_safe_nestjs_core_export = |n: &str| {
            matches!(
                n,
                "NestFactory"
                    | "HttpAdapterHost"
                    | "BaseExceptionFilter"
                    | "Reflector"
                    | "REQUEST"
                    | "INQUIRER"
                    | "APP_GUARD"
                    | "APP_PIPE"
                    | "APP_FILTER"
                    | "APP_INTERCEPTOR"
                    | "NestApplication"
                    | "AbstractHttpAdapter"
            )
        };
        // Closed positive allowlist for Node builtins that cannot load or mutate
        // in-process runtime modules (`node:vm`, `node:module`, `node:inspector`,
        // `node:v8`, `node:repl`, `node:worker_threads`, or any unknown `node:*`
        // fail closed).
        let is_disallowed_node_builtin = |s: &str| {
            if let Some(rest) = s.strip_prefix("node:") {
                !matches!(rest, "async_hooks" | "process") && !is_safe_node_builtin_name(rest)
            } else {
                matches!(
                    s,
                    "vm" | "module"
                        | "inspector"
                        | "inspector/promises"
                        | "v8"
                        | "repl"
                        | "worker_threads"
                )
            }
        };

        // Precompute which local files transitively `export *` a Prisma client
        // package so `import * as db from './database'` cannot hide
        // `db.PrismaClient.prototype` mutation.
        let mut prisma_star_files: Vec<bool> = self
            .p
            .files
            .iter()
            .enumerate()
            .map(|(file, src)| {
                src.star_exports
                    .iter()
                    .any(|s| is_prisma_spec(s) && self.p.resolve(file, s).is_none())
            })
            .collect();
        let mut changed = true;
        while changed {
            changed = false;
            for (file, src) in self.p.files.iter().enumerate() {
                if prisma_star_files[file] {
                    continue;
                }
                if src
                    .star_exports
                    .iter()
                    .filter_map(|s| self.p.resolve(file, s))
                    .any(|target| prisma_star_files[target])
                {
                    prisma_star_files[file] = true;
                    changed = true;
                }
            }
        }

        for (file, source) in self.p.files.iter().enumerate() {
            let sem = &source.semantic;
            let nodes = sem.nodes();
            // Reject direct `export *` and `export { ... } from` re-exports of
            // sensitive/disallowed Node builtins, `@nestjs/core`, or PrismaClient.
            if source.star_exports.iter().any(|s| {
                is_als_spec(s)
                    || is_process_spec(s)
                    || is_disallowed_node_builtin(s)
                    || is_nestjs_core_spec(s)
            }) {
                return false;
            }
            for exp in source.exports.values() {
                if let crate::project::Export::From { specifier, name } = exp {
                    if is_als_spec(specifier)
                        || is_process_spec(specifier)
                        || is_disallowed_node_builtin(specifier)
                        || is_nestjs_core_spec(specifier)
                    {
                        return false;
                    }
                    if is_prisma_spec(specifier)
                        && matches!(
                            name,
                            crate::project::ImportName::Named(n)
                                if n == "PrismaClient" || n == "default"
                        )
                    {
                        return false;
                    }
                    if is_prisma_spec(specifier)
                        && matches!(
                            name,
                            crate::project::ImportName::Namespace
                                | crate::project::ImportName::Default
                        )
                    {
                        return false;
                    }
                }
            }
            let mut allowed_create_require_spans: HashSet<Span> = HashSet::new();
            for (&sym, imp) in &source.imports {
                let als_spec = is_als_spec(&imp.specifier);
                let process_spec = is_process_spec(&imp.specifier);
                let disallowed_builtin = is_disallowed_node_builtin(&imp.specifier);
                let prisma_spec = is_prisma_spec(&imp.specifier);
                let prisma_barrel = self
                    .p
                    .resolve(file, &imp.specifier)
                    .is_some_and(|target| prisma_star_files[target]);
                let has_value_ref = sem
                    .scoping()
                    .get_resolved_references(sym)
                    .any(|r| r.is_value());
                // Allow `import { createRequire } from 'node:module'` ONLY when
                // every value reference exclusively calls `.resolve(...)` (never
                // invoking `require(...)` to load a module) and is not re-exported.
                let is_resolve_only_create_require =
                    matches!(imp.specifier.as_str(), "node:module" | "module")
                        && matches!(
                            &imp.name,
                            crate::project::ImportName::Named(n) if n == "createRequire"
                        )
                        && has_value_ref
                        && !sem.scoping().symbol_is_mutated(sym)
                        && !source
                            .exports
                            .values()
                            .any(|e| matches!(e, crate::project::Export::Local(s) if *s == sym))
                        && is_resolve_only_create_require_binding(
                            source,
                            sym,
                            &mut allowed_create_require_spans,
                        );
                // Reject any value-used import from a disallowed Node builtin
                // (`node:vm`, `node:module`, `node:inspector`, `node:v8`, etc.).
                if disallowed_builtin && has_value_ref && !is_resolve_only_create_require {
                    return false;
                }
                // Positive allowlist for `node:process` / `process`: only safe
                // named properties (rejects `default`, `Default`, `Namespace`,
                // `getBuiltinModule`, `mainModule`, `binding`, etc.).
                if process_spec && has_value_ref {
                    let allowed_proc = matches!(
                        &imp.name,
                        crate::project::ImportName::Named(n)
                            if RuntimeDynamicLoadAudit::is_safe_process_prop(n)
                    );
                    if !allowed_proc {
                        return false;
                    }
                }
                // Positive allowlist for `node:async_hooks` / `async_hooks`:
                // only `AsyncLocalStorage` (rejects `default`, `Default`, `Namespace`).
                if als_spec && has_value_ref {
                    let allowed_als = matches!(
                        &imp.name,
                        crate::project::ImportName::Named(n) if n == "AsyncLocalStorage"
                    );
                    if !allowed_als {
                        return false;
                    }
                }
                // Positive allowlist for `@nestjs/core` (blocks `DiscoveryService`,
                // `ModulesContainer`, `ModuleRef`, `DiscoveryModule`, subpath
                // imports, and namespace/default imports) plus strict auditing
                // of `NestFactory` application instances.
                if is_nestjs_core_spec(&imp.specifier) && has_value_ref {
                    if imp.specifier != "@nestjs/core" {
                        return false;
                    }
                    let allowed_core = matches!(
                        &imp.name,
                        crate::project::ImportName::Named(n) if is_safe_nestjs_core_export(n)
                    );
                    if !allowed_core {
                        return false;
                    }
                    if matches!(
                        &imp.name,
                        crate::project::ImportName::Named(n) if n == "NestFactory"
                    ) {
                        if sem.scoping().symbol_is_mutated(sym)
                            || source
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
                            if !self.is_safe_nest_factory_use(file, r.node_id()) {
                                return false;
                            }
                        }
                    }
                }
                // Reject namespace/default (including `{ default as x }`) imports
                // of Prisma client or a local barrel that `export *`s Prisma client.
                if (prisma_spec || prisma_barrel)
                    && (matches!(
                        &imp.name,
                        crate::project::ImportName::Namespace | crate::project::ImportName::Default
                    ) || matches!(
                        &imp.name,
                        crate::project::ImportName::Named(n) if n == "default"
                    ))
                    && has_value_ref
                {
                    return false;
                }
                let is_prisma_client = matches!(
                    &imp.name,
                    crate::project::ImportName::Named(n) if n == "PrismaClient"
                );
                let is_als = als_spec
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
                    if is_als {
                        if self.is_safe_als_new_use(file, node) {
                            continue;
                        }
                        return false;
                    }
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
                        if is_extends || is_safe_readonly_prisma_proto_member(sem, node) {
                            continue;
                        }
                    }
                    return false;
                }
            }
            // Reject `require('node:async_hooks')` / `require('@prisma/client')`,
            // dynamic `require(x)` / `import(x)`, or `createRequire(...)`.
            let mut dyn_load = RuntimeDynamicLoadAudit {
                sem,
                imports: &source.imports,
                symbol_tampered: self.writes.symbol_tampered,
                allowed_create_require_spans,
                unsafe_found: false,
            };
            dyn_load.visit_program(source.program);
            if dyn_load.unsafe_found {
                return false;
            }
        }
        true
    }

    /// Audits every value reference to `NestFactory` imported from `@nestjs/core`:
    /// it must call `.create(...)`, `.createApplicationContext(...)`, or
    /// `.createMicroservice(...)`, and the resulting application binding cannot
    /// extract project classes/controllers via `.get(...)`, `.resolve(...)`, or
    /// `.select(...)`.
    fn is_safe_nest_factory_use(&self, file: FileId, node: NodeId) -> bool {
        let sem = &self.p.files[file].semantic;
        let nodes = sem.nodes();
        let mut cur = node;
        while matches!(
            nodes.parent_kind(cur),
            AstKind::ParenthesizedExpression(_)
                | AstKind::TSAsExpression(_)
                | AstKind::TSSatisfiesExpression(_)
                | AstKind::TSNonNullExpression(_)
                | AstKind::TSTypeAssertion(_)
        ) {
            cur = nodes.parent_id(cur);
        }
        let parent = nodes.parent_id(cur);
        let AstKind::StaticMemberExpression(m) = nodes.kind(parent) else {
            return false;
        };
        if m.object.span() != nodes.kind(cur).span()
            || !matches!(
                m.property.name.as_str(),
                "create" | "createApplicationContext" | "createMicroservice"
            )
        {
            return false;
        }
        let call_id = nodes.parent_id(parent);
        let AstKind::CallExpression(call) = nodes.kind(call_id) else {
            return false;
        };
        if strip_parens(&call.callee).span() != m.span {
            return false;
        }
        // Unwrap optional `await` / parens / TS casts around `NestFactory.create*(...)`.
        let mut res_id = call_id;
        loop {
            let p = nodes.parent_id(res_id);
            if p == res_id {
                return false;
            }
            match nodes.kind(p) {
                AstKind::ParenthesizedExpression(_)
                | AstKind::TSAsExpression(_)
                | AstKind::TSSatisfiesExpression(_)
                | AstKind::TSNonNullExpression(_)
                | AstKind::TSTypeAssertion(_)
                | AstKind::AwaitExpression(_) => res_id = p,
                AstKind::ExpressionStatement(_) => return true,
                AstKind::VariableDeclarator(vd) => {
                    if !matches!(
                        nodes.parent_kind(p),
                        AstKind::VariableDeclaration(decl)
                            if decl.kind == VariableDeclarationKind::Const
                    ) {
                        return false;
                    }
                    let Some(id) = vd.id.get_binding_identifier() else {
                        return false;
                    };
                    let Some(app_sym) = id.symbol_id.get() else {
                        return false;
                    };
                    return self.is_safe_nest_app_binding(file, app_sym, 0);
                }
                _ => return false,
            }
        }
    }

    /// Ensures a NestJS application binding (`const app = await NestFactory.create(...)`,
    /// or a helper parameter receiving it) only invokes safe bootstrap/HTTP/Swagger
    /// methods or `.get(ExternalPackageToken)` (never `.get(LocalClass)`,
    /// `.get('token')`, `.resolve(...)`, `.select(...)`, or arbitrary escapes).
    fn is_safe_nest_app_binding(&self, file: FileId, app_sym: SymbolId, depth: u32) -> bool {
        if depth > 4 {
            return false;
        }
        let source = &self.p.files[file];
        let sem = &source.semantic;
        let nodes = sem.nodes();
        if sem.scoping().symbol_is_mutated(app_sym)
            || sem.scoping().symbol_redeclarations(app_sym).len() > 1
            || source
                .exports
                .values()
                .any(|e| matches!(e, crate::project::Export::Local(s) if *s == app_sym))
        {
            return false;
        }
        for r in sem.scoping().get_resolved_references(app_sym) {
            if !r.is_value() {
                continue;
            }
            let mut cur = r.node_id();
            while matches!(
                nodes.parent_kind(cur),
                AstKind::ParenthesizedExpression(_)
                    | AstKind::TSAsExpression(_)
                    | AstKind::TSSatisfiesExpression(_)
                    | AstKind::TSNonNullExpression(_)
                    | AstKind::TSTypeAssertion(_)
            ) {
                cur = nodes.parent_id(cur);
            }
            let cur_span = nodes.kind(cur).span();
            let parent = nodes.parent_id(cur);
            match nodes.kind(parent) {
                AstKind::StaticMemberExpression(m) if m.object.span() == cur_span => {
                    let call_id = nodes.parent_id(parent);
                    let AstKind::CallExpression(call) = nodes.kind(call_id) else {
                        return false;
                    };
                    if strip_parens(&call.callee).span() != m.span {
                        return false;
                    }
                    let method = m.property.name.as_str();
                    if method == "get" {
                        if call.arguments.len() != 1 {
                            return false;
                        }
                        let Some(Expression::Identifier(tok_id)) =
                            call.arguments[0].as_expression().map(strip_parens)
                        else {
                            return false;
                        };
                        let Some(tok_sym) = tok_id
                            .reference_id
                            .get()
                            .and_then(|tr| sem.scoping().get_reference(tr).symbol_id())
                        else {
                            return false;
                        };
                        let Some(imp) = source.imports.get(&tok_sym) else {
                            return false;
                        };
                        // Token must come from an external package (e.g.
                        // `ConfigService` from `@nestjs/config` or
                        // `HttpAdapterHost` from `@nestjs/core`), never a local
                        // project file or Prisma client.
                        if self.p.resolve(file, &imp.specifier).is_some()
                            || imp.specifier == "@prisma/client"
                            || imp.specifier.contains("prisma/client")
                        {
                            return false;
                        }
                        let crate::project::ImportName::Named(tok_name) = &imp.name else {
                            return false;
                        };
                        if self.external_token_is_overridden_in_project(&imp.specifier, tok_name) {
                            return false;
                        }
                        continue;
                    }
                    // Read-only / server-returning accessors that do not return
                    // `this` or a container-holding microservice instance.
                    if matches!(
                        method,
                        "getHttpAdapter" | "getUrl" | "getHttpServer" | "listen"
                    ) {
                        continue;
                    }
                    // Chainable/fluent bootstrap methods (including `init()` and
                    // `connectMicroservice()`, which return `app` / `INestMicroservice`
                    // carrying the internal DI container) are only safe when their
                    // return value is discarded (statement-level call, optionally
                    // wrapped in `await` or `void`).
                    let safe_discarded_bootstrap = matches!(
                        method,
                        "use"
                            | "useGlobalPipes"
                            | "useGlobalInterceptors"
                            | "useGlobalFilters"
                            | "useGlobalGuards"
                            | "enableShutdownHooks"
                            | "enableCors"
                            | "enableVersioning"
                            | "setGlobalPrefix"
                            | "connectMicroservice"
                            | "startAllMicroservices"
                            | "register"
                            | "init"
                            | "close"
                            | "useLogger"
                            | "flushLogs"
                            | "setBaseViewsDir"
                            | "setViewEngine"
                            | "useStaticAssets"
                            | "useWebSocketAdapter"
                            | "useBodyParser"
                            | "disable"
                            | "enable"
                    );
                    if !safe_discarded_bootstrap || !is_discarded_call_result(nodes, call_id) {
                        return false;
                    }
                }
                AstKind::CallExpression(call) => {
                    let Some(arg_idx) = call
                        .arguments
                        .iter()
                        .position(|a| a.as_expression().is_some_and(|e| e.span() == cur_span))
                    else {
                        return false;
                    };
                    match strip_parens(&call.callee) {
                        Expression::StaticMemberExpression(m)
                            if matches!(m.property.name.as_str(), "createDocument" | "setup")
                                && self.is_pkg_import_matching(
                                    file,
                                    strip_parens(&m.object),
                                    "@nestjs/swagger",
                                    |n| n == "SwaggerModule",
                                ) => {}
                        Expression::Identifier(fn_id) => {
                            let Some((fn_file, fn_sym)) =
                                self.declaration_through_barrels(file, fn_id)
                            else {
                                return false;
                            };
                            let fn_sem = &self.p.files[fn_file].semantic;
                            if fn_sem.scoping().symbol_is_mutated(fn_sym)
                                || fn_sem.scoping().symbol_redeclarations(fn_sym).len() > 1
                            {
                                return false;
                            }
                            let AstKind::Function(func) = fn_sem.symbol_declaration(fn_sym).kind()
                            else {
                                return false;
                            };
                            let Some(param) = func.params.items.get(arg_idx) else {
                                return false;
                            };
                            let Some(param_sym) = param
                                .pattern
                                .get_binding_identifier()
                                .and_then(|id| id.symbol_id.get())
                            else {
                                return false;
                            };
                            if !self.is_safe_nest_app_binding(fn_file, param_sym, depth + 1) {
                                return false;
                            }
                        }
                        _ => return false,
                    }
                }
                _ => return false,
            }
        }
        true
    }

    /// Whether a custom provider object `{ provide: X, ... }` aliases or injects
    /// a tracked holder class under a different token in a way that could expose
    /// it to mutation:
    /// - `useExisting: TrackedClass` is always rejected (aliases an existing
    ///   tracked singleton under an unrelated token).
    /// - When `strict_external` is true (`provide: ExternalPkgToken`), any
    ///   `useClass` or `inject` referencing a tracked class is rejected.
    /// - Otherwise (`provide:` is a local class/const/string token), `useClass`
    ///   and `inject` are rejected when the referenced tracked class is the
    ///   primary ambient client OR has any holder field whose property name is
    ///   written anywhere in the project (or if `inject` uses `forwardRef` /
    ///   non-static expressions).
    fn provider_obj_exposes_tracked(
        &self,
        file: FileId,
        obj: &'a oxc_ast::ast::ObjectExpression<'a>,
        allowed_cls: Option<ClassSym>,
        tracked: &TrackedHolders<'a>,
        strict_external: bool,
    ) -> bool {
        let cls_has_written_holder_member = |root: ClassSym| -> bool {
            let mut stack = vec![root];
            let mut seen = HashSet::new();
            while let Some(cls) = stack.pop() {
                if !seen.insert(cls) {
                    continue;
                }
                if cls == tracked.primary {
                    return true;
                }
                let Some(fields) = tracked.fields.get(&cls) else {
                    return true;
                };
                if fields.is_empty() {
                    return true;
                }
                for (f, target) in fields {
                    if self.writes.accessor(f)
                        || (self.writes.writes_prop_or_field_static(f)
                            && !self.all_non_fresh_writes_to_field_are_disjoint_typed(
                                f, tracked, true, false,
                            ))
                    {
                        return true;
                    }
                    match target {
                        Some(child) if *child != tracked.primary => stack.push(*child),
                        Some(_) => {}
                        None => match tracked.field_target_sets.get(&(cls, f.clone())) {
                            Some(Some(children)) => {
                                for &child in children {
                                    if child != tracked.primary {
                                        stack.push(child);
                                    }
                                }
                            }
                            _ => {
                                // Genuinely unknown/interface holder field: conservatively
                                // traverse every non-primary tracked class in the project.
                                for &other in &tracked.classes {
                                    if other != tracked.primary {
                                        stack.push(other);
                                    }
                                }
                            }
                        },
                    }
                }
                if let Some(methods) = tracked.methods.get(&cls)
                    && methods.iter().any(|m| {
                        self.writes.writes_prop_or_field_static(m)
                            && !self.all_non_fresh_writes_to_field_are_disjoint_typed(
                                m, tracked, true, false,
                            )
                    })
                {
                    return true;
                }
            }
            false
        };
        let check_expr = |e: &'a Expression<'a>, reject_all_tracked: bool| -> bool {
            let e = strip_parens(e);
            match e {
                Expression::Identifier(id) => self
                    .declaration_through_barrels(file, id)
                    .is_some_and(|cls| {
                        tracked.classes.contains(&cls)
                            && Some(cls) != allowed_cls
                            && (reject_all_tracked || cls_has_written_holder_member(cls))
                    }),
                Expression::CallExpression(c)
                    if self.is_nestjs_common_import(
                        file,
                        strip_parens(&c.callee),
                        "forwardRef",
                    ) =>
                {
                    // Reject `forwardRef(() => TrackedClass)` inside `inject:`
                    // / `useExisting:`.
                    true
                }
                _ => false,
            }
        };
        let factory_is_pure_param_array = obj.properties.iter().any(|p| {
            let ObjectPropertyKind::ObjectProperty(op) = p else {
                return false;
            };
            if !op.key.is_specific_static_name("useFactory") {
                return false;
            }
            let (params, ret_expr) = match strip_parens(&op.value) {
                Expression::ArrowFunctionExpression(a) if !a.r#async => {
                    let ret = if let Some(e) = a.body.as_expression() {
                        Some(e)
                    } else if let oxc_ast::ast::ArrowFunctionBody::FunctionBody(b) = &a.body {
                        match b.statements.as_slice() {
                            [Statement::ReturnStatement(r)] => r.argument.as_ref(),
                            _ => None,
                        }
                    } else {
                        None
                    };
                    (&a.params, ret)
                }
                Expression::FunctionExpression(f) if !f.r#async && !f.generator => {
                    let ret = f.body.as_ref().and_then(|b| match b.statements.as_slice() {
                        [Statement::ReturnStatement(r)] => r.argument.as_ref(),
                        _ => None,
                    });
                    (&f.params, ret)
                }
                _ => return false,
            };
            if params.rest.is_some() {
                return false;
            }
            let sem = &self.p.files[file].semantic;
            let param_syms: HashSet<SymbolId> = params
                .items
                .iter()
                .filter_map(|p| {
                    p.pattern
                        .get_binding_identifier()
                        .and_then(|id| id.symbol_id.get())
                })
                .collect();
            if param_syms.len() != params.items.len() {
                return false;
            }
            let Some(Expression::ArrayExpression(arr)) = ret_expr.map(strip_parens) else {
                return false;
            };
            arr.elements.iter().all(|el| {
                matches!(
                    el.as_expression().map(strip_parens),
                    Some(Expression::Identifier(id))
                        if id
                            .reference_id
                            .get()
                            .and_then(|r| sem.scoping().get_reference(r).symbol_id())
                            .is_some_and(|s| param_syms.contains(&s))
                )
            })
        });
        for prop in &obj.properties {
            let ObjectPropertyKind::ObjectProperty(op) = prop else {
                continue;
            };
            match op
                .key
                .static_name()
                .and_then(|n| n.as_str().map(str::to_owned))
                .as_deref()
            {
                Some("useExisting") => {
                    if check_expr(&op.value, strict_external) {
                        return true;
                    }
                }
                Some("useClass") => {
                    if check_expr(&op.value, strict_external) {
                        return true;
                    }
                }
                Some("inject") => {
                    let Expression::ArrayExpression(arr) = strip_parens(&op.value) else {
                        return true;
                    };
                    let reject_all_for_inject = strict_external || !factory_is_pure_param_array;
                    for el in &arr.elements {
                        let Some(el_expr) = el.as_expression().map(strip_parens) else {
                            return true;
                        };
                        if check_expr(el_expr, reject_all_for_inject) {
                            return true;
                        }
                        // `{ token: OrdersController, optional: true }`
                        if let Expression::ObjectExpression(tok_obj) = el_expr {
                            for tp in &tok_obj.properties {
                                if let ObjectPropertyKind::ObjectProperty(top) = tp
                                    && top.key.is_specific_static_name("token")
                                    && check_expr(&top.value, reject_all_for_inject)
                                {
                                    return true;
                                }
                            }
                        }
                    }
                }
                _ => {}
            }
        }
        false
    }

    /// Whether any custom provider object `{ provide: Tok, ... }` in the project
    /// binds the external package token `(specifier, name)` — if so, `app.get(Tok)`
    /// cannot assume it returns the package's own instance.
    fn external_token_is_overridden_in_project(&self, specifier: &str, name: &str) -> bool {
        for (f, src) in self.p.files.iter().enumerate() {
            let sem = &src.semantic;
            for node in sem.nodes().iter() {
                let AstKind::ObjectExpression(obj) = node.kind() else {
                    continue;
                };
                for prop in &obj.properties {
                    let ObjectPropertyKind::ObjectProperty(op) = prop else {
                        continue;
                    };
                    if !op.key.is_specific_static_name("provide") {
                        continue;
                    }
                    let Expression::Identifier(id) = strip_parens(&op.value) else {
                        continue;
                    };
                    let matches_tok = id
                        .reference_id
                        .get()
                        .and_then(|r| sem.scoping().get_reference(r).symbol_id())
                        .and_then(|sym| self.p.files[f].imports.get(&sym))
                        .is_some_and(|imp| {
                            imp.specifier == specifier
                                && matches!(
                                    &imp.name,
                                    crate::project::ImportName::Named(n) if n == name
                                )
                        });
                    if matches_tok {
                        return true;
                    }
                }
            }
        }
        false
    }

    /// Whether `sym` in `file` is a verified named import of `expected_name`
    /// (e.g. `"Prisma"` or `"PrismaClient"`) from an external/generated Prisma
    /// client module (never a local project source file shadowing `prisma/client`).
    pub(super) fn is_verified_prisma_import(
        &self,
        file: FileId,
        sym: SymbolId,
        expected_name: &str,
    ) -> bool {
        let Some(imp) = self.p.files[file].imports.get(&sym) else {
            return false;
        };
        if !matches!(&imp.name, crate::project::ImportName::Named(n) if n == expected_name) {
            return false;
        }
        let is_prisma_spec = |s: &str| s == "@prisma/client" || s.contains("prisma/client");
        if is_prisma_spec(&imp.specifier) && self.p.resolve(file, &imp.specifier).is_none() {
            return true;
        }
        // Allow re-exporting through a local barrel that `export *`s an
        // external/generated Prisma client and does not locally shadow `expected_name`.
        let mut stack = Vec::new();
        let mut seen = HashSet::new();
        if let Some(target) = self.p.resolve(file, &imp.specifier) {
            stack.push(target);
        } else {
            return false;
        }
        let mut found_external_prisma = false;
        while let Some(cur) = stack.pop() {
            if !seen.insert(cur) {
                continue;
            }
            let src = &self.p.files[cur];
            if src.exports.contains_key(expected_name) {
                return false;
            }
            for spec in &src.star_exports {
                if let Some(next) = self.p.resolve(cur, spec) {
                    stack.push(next);
                } else if is_prisma_spec(spec) {
                    found_external_prisma = true;
                } else {
                    return false;
                }
            }
        }
        found_external_prisma
    }

    /// Ensures `new AsyncLocalStorage()` cannot escape to
    /// `Object.getPrototypeOf(als).getStore = ...` or arbitrary aliases: it
    /// must directly initialize an unmutated `const` binding or a `static`
    /// class property whose every value use is `.getStore()` or `.run(...)`.
    fn is_safe_als_new_use(&self, file: FileId, node: NodeId) -> bool {
        let sem = &self.p.files[file].semantic;
        let Some(new_span) = new_expr_of_callee_node(sem, node) else {
            return false;
        };
        let nodes = sem.nodes();
        let mut cur = node;
        while nodes.kind(cur).span() != new_span {
            let parent = nodes.parent_id(cur);
            if parent == cur {
                return false;
            }
            cur = parent;
        }
        let mut parent = nodes.parent_id(cur);
        while matches!(
            nodes.kind(parent),
            AstKind::ParenthesizedExpression(_)
                | AstKind::TSAsExpression(_)
                | AstKind::TSSatisfiesExpression(_)
        ) {
            cur = parent;
            parent = nodes.parent_id(cur);
        }
        let cur_span = nodes.kind(cur).span();
        match nodes.kind(parent) {
            AstKind::VariableDeclarator(d)
                if d.init.as_ref().is_some_and(|i| i.span() == cur_span) =>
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
                if !is_const
                    || sem.scoping().symbol_is_mutated(sym)
                    || sem.scoping().symbol_redeclarations(sym).len() > 1
                {
                    return false;
                }
                let is_root = sem.scoping().symbol_scope_id(sym) == sem.scoping().root_scope_id();
                if is_root {
                    let Some(refs) = self.module_references(file, sym) else {
                        return false;
                    };
                    refs.into_iter()
                        .all(|(rf, rn)| is_safe_als_instance_member(&self.p.files[rf].semantic, rn))
                } else {
                    sem.scoping()
                        .get_resolved_references(sym)
                        .all(|r| !r.is_value() || is_safe_als_instance_member(sem, r.node_id()))
                }
            }
            AstKind::PropertyDefinition(p)
                if p.r#static && p.value.as_ref().is_some_and(|v| v.span() == cur_span) =>
            {
                let Some(prop_name) = p.key.static_name() else {
                    return false;
                };
                let Some(prop_name) = prop_name.as_str() else {
                    return false;
                };
                let body_node = nodes.parent_id(parent);
                let cls_node = nodes.parent_id(body_node);
                let AstKind::Class(c) = nodes.kind(cls_node) else {
                    return false;
                };
                let Some(cls_sym) = c.id.as_ref().and_then(|id| id.symbol_id.get()) else {
                    return false;
                };
                if sem.scoping().symbol_is_mutated(cls_sym)
                    || sem.scoping().symbol_redeclarations(cls_sym).len() > 1
                {
                    return false;
                }
                let Some(refs) = self.module_references(file, cls_sym) else {
                    return false;
                };
                // Any `Class.<prop_name>` across the project must strictly call `.getStore()` / `.run(...)`.
                for (rf, rn) in refs {
                    let rsem = &self.p.files[rf].semantic;
                    let rnodes = rsem.nodes();
                    let rspan = rnodes.kind(rn).span();
                    let m_node = rnodes.parent_id(rn);
                    if let AstKind::StaticMemberExpression(m) = rnodes.kind(m_node)
                        && m.object.span() == rspan
                        && m.property.name == prop_name
                        && (is_member_written_or_deleted(rsem, m_node)
                            || !is_safe_als_instance_member(rsem, m_node))
                    {
                        return false;
                    }
                }
                // Inside `c`, every `this.<prop_name>` must also strictly call `.getStore()` / `.run(...)`.
                let mut this_check = AlsThisPropAudit {
                    sem,
                    prop_name,
                    unsafe_found: false,
                };
                this_check.visit_class(c);
                !this_check.unsafe_found
            }
            _ => false,
        }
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
        let mut field_target_sets: HashMap<(ClassSym, String), Option<Vec<ClassSym>>> =
            HashMap::new();
        let record_target = |sets: &mut HashMap<(ClassSym, String), Option<Vec<ClassSym>>>,
                             cls_id: ClassSym,
                             name: &str,
                             target: Option<ClassSym>| {
            let key = (cls_id, name.to_owned());
            match (sets.get_mut(&key), target) {
                (None, Some(t)) => {
                    sets.insert(key, Some(vec![t]));
                }
                (None, None) => {
                    sets.insert(key, None);
                }
                (Some(Some(vec)), Some(t)) => {
                    if !vec.contains(&t) {
                        vec.push(t);
                    }
                }
                (Some(slot), None) => {
                    *slot = None;
                }
                (Some(None), Some(_)) => {}
            }
        };
        classes.insert((ambient_class.file, ambient_sym));
        class_refs.insert((ambient_class.file, ambient_sym), ambient_class);

        // Precompute direct subclass edges once in O(N) so subclass propagation
        // inside the fixpoint loop is O(edges) instead of O(N^2 * passes).
        let mut direct_subclasses: HashMap<usize, Vec<ClassRef<'a>>> = HashMap::new();
        let mut wild_subclasses: Vec<ClassRef<'a>> = Vec::new();
        for i in 0..self.classes.all.len() {
            let sub = self.classes.all[i];
            let Some(heritage) = &sub.class.heritage else {
                continue;
            };
            match strip_parens(&heritage.expression) {
                Expression::Identifier(id) => match self.super_class(sub) {
                    Some(parent) => {
                        direct_subclasses.entry(parent.key()).or_default().push(sub);
                    }
                    None => {
                        let outside = self.symbol_of(sub.file, id).is_none()
                            || self.imported_name(sub.file, id).is_some();
                        if !outside {
                            wild_subclasses.push(sub);
                        }
                    }
                },
                Expression::CallExpression(call) => {
                    let mut bases = Vec::new();
                    if self.collect_mixin_base_classes(sub.file, call, 0, &mut bases) {
                        for b in bases {
                            direct_subclasses.entry(b.key()).or_default().push(sub);
                        }
                    } else {
                        wild_subclasses.push(sub);
                    }
                }
                _ => wild_subclasses.push(sub),
            }
        }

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
                    record_target(&mut field_target_sets, cls_id, name, *target);
                    match entry.get_mut(name) {
                        None => {
                            entry.insert(name.clone(), *target);
                            changed = true;
                        }
                        Some(existing) if existing.is_some() && *existing != *target => {
                            *existing = None;
                            changed = true;
                        }
                        Some(_) => {}
                    }
                }
                // Propagate holder fields to any subclass of `c` via BFS on `direct_subclasses`
                // plus any `wild_subclasses` with unknown heritage.
                let mut seen_subs: HashSet<usize> = HashSet::new();
                seen_subs.insert(c.key());
                let mut queue: Vec<ClassRef<'a>> = Vec::new();
                if let Some(subs) = direct_subclasses.get(&c.key()) {
                    for &s in subs {
                        if seen_subs.insert(s.key()) {
                            queue.push(s);
                        }
                    }
                }
                for &s in &wild_subclasses {
                    if seen_subs.insert(s.key()) {
                        queue.push(s);
                    }
                }
                let mut qi = 0;
                while qi < queue.len() {
                    let sub = queue[qi];
                    qi += 1;
                    let sub_sym = sub.class.id.as_ref()?.symbol_id.get()?;
                    let sub_id = (sub.file, sub_sym);
                    if classes.insert(sub_id) {
                        changed = true;
                    }
                    class_refs.entry(sub_id).or_insert(sub);
                    let sub_entry = fields.entry(sub_id).or_default();
                    for (name, target) in &found_fields {
                        record_target(&mut field_target_sets, sub_id, name, *target);
                        match sub_entry.get_mut(name) {
                            None => {
                                sub_entry.insert(name.clone(), *target);
                                changed = true;
                            }
                            Some(existing) if existing.is_some() && *existing != *target => {
                                *existing = None;
                                changed = true;
                            }
                            Some(_) => {}
                        }
                    }
                    if let Some(next_subs) = direct_subclasses.get(&sub.key()) {
                        for &ns in next_subs {
                            if seen_subs.insert(ns.key()) {
                                queue.push(ns);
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
            field_target_sets,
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
        let mut visited = HashSet::new();
        let from_ty = ty.and_then(|t| {
            self.type_matches_tracked(file, &t.type_annotation, targets, 0, &mut visited)
        });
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
        visited: &mut HashSet<(FileId, SymbolId)>,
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
                        && visited.insert(decl)
                    {
                        let inner = self.type_matches_tracked(
                            decl.0,
                            &alias.type_annotation,
                            targets,
                            depth + 1,
                            visited,
                        );
                        acc = merge_tracked_match(acc, inner);
                    }
                }
                if let Some(args) = &r.type_arguments {
                    for param in &args.params {
                        let inner =
                            self.type_matches_tracked(file, param, targets, depth + 1, visited);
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
                        self.type_matches_tracked(file, t, targets, depth + 1, visited),
                    );
                }
                acc
            }
            TSType::TSIntersectionType(i) => {
                let mut acc = None;
                for t in &i.types {
                    acc = merge_tracked_match(
                        acc,
                        self.type_matches_tracked(file, t, targets, depth + 1, visited),
                    );
                }
                acc
            }
            TSType::TSParenthesizedType(p) => {
                self.type_matches_tracked(file, &p.type_annotation, targets, depth + 1, visited)
            }
            TSType::TSTypeOperatorType(o) => {
                self.type_matches_tracked(file, &o.type_annotation, targets, depth + 1, visited)
            }
            TSType::TSArrayType(a) => {
                self.type_matches_tracked(file, &a.element_type, targets, depth + 1, visited)
            }
            TSType::TSTupleType(t) => {
                let mut acc = None;
                for el in &t.element_types {
                    let inner = match el {
                        TSTupleElement::TSOptionalType(o) => self.type_matches_tracked(
                            file,
                            &o.type_annotation,
                            targets,
                            depth + 1,
                            visited,
                        ),
                        TSTupleElement::TSRestType(r) => self.type_matches_tracked(
                            file,
                            &r.type_annotation,
                            targets,
                            depth + 1,
                            visited,
                        ),
                        TSTupleElement::TSNamedTupleMember(m) => match &m.element_type {
                            TSTupleElement::TSOptionalType(o) => self.type_matches_tracked(
                                file,
                                &o.type_annotation,
                                targets,
                                depth + 1,
                                visited,
                            ),
                            TSTupleElement::TSRestType(r) => self.type_matches_tracked(
                                file,
                                &r.type_annotation,
                                targets,
                                depth + 1,
                                visited,
                            ),
                            other => other.as_ts_type().and_then(|inner| {
                                self.type_matches_tracked(file, inner, targets, depth + 1, visited)
                            }),
                        },
                        other => other.as_ts_type().and_then(|inner| {
                            self.type_matches_tracked(file, inner, targets, depth + 1, visited)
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
                                    visited,
                                )
                            })
                        }
                        oxc_ast::ast::TSSignature::TSIndexSignature(i) => self
                            .type_matches_tracked(
                                file,
                                &i.type_annotation.type_annotation,
                                targets,
                                depth + 1,
                                visited,
                            ),
                        _ => None,
                    };
                    acc = merge_tracked_match(acc, inner);
                }
                acc
            }
            TSType::TSIndexedAccessType(i) => {
                let a =
                    self.type_matches_tracked(file, &i.object_type, targets, depth + 1, visited);
                let b = self.type_matches_tracked(file, &i.index_type, targets, depth + 1, visited);
                merge_tracked_match(a, b)
            }
            TSType::TSConditionalType(c) => {
                let a = self.type_matches_tracked(file, &c.true_type, targets, depth + 1, visited);
                let b = self.type_matches_tracked(file, &c.false_type, targets, depth + 1, visited);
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
    /// Exact set of concrete target classes per `(holder_class, field_name)`
    /// (`None` only when a single field declaration matched an unknown/multiple target).
    field_target_sets: HashMap<(ClassSym, String), Option<Vec<ClassSym>>>,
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
        in_transaction_branch: false,
        in_raw_methods_branch: false,
        helper_depth: 0,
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
    /// Inside an `if (prop === '$transaction')` branch.
    in_transaction_branch: bool,
    /// Inside an `if (... && RAW_METHODS.has(prop))` branch where `RAW_METHODS`
    /// only contains Prisma raw SQL method names.
    in_raw_methods_branch: bool,
    /// Nesting depth when auditing same-file helper functions.
    helper_depth: u32,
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

    /// If `e` is an unmutated, non-exported `const SET = new Set(['a', 'b', ...])`
    /// in `self.file` whose every runtime use is `SET.has(...)`, returns its
    /// static string elements.
    fn const_string_set_literals(&self, e: &Expression<'a>) -> Option<Vec<String>> {
        let sym = self.ref_sym(e)?;
        let scoping = self.sem.scoping();
        if scoping.symbol_is_mutated(sym)
            || scoping.symbol_redeclarations(sym).len() > 1
            || self.ex.p.files[self.file]
                .exports
                .values()
                .any(|exp| matches!(exp, crate::project::Export::Local(s) if *s == sym))
        {
            return None;
        }
        let decl = self.sem.symbol_declaration(sym);
        let AstKind::VariableDeclarator(d) = decl.kind() else {
            return None;
        };
        let is_const = matches!(
            self.sem.nodes().parent_kind(decl.id()),
            AstKind::VariableDeclaration(vd) if vd.kind == VariableDeclarationKind::Const
        );
        if !is_const {
            return None;
        }
        let Expression::NewExpression(new_expr) = strip_parens(d.init.as_ref()?) else {
            return None;
        };
        if !is_unshadowed_global(self.sem, &new_expr.callee, "Set") {
            return None;
        }
        let [arg0] = new_expr.arguments.as_slice() else {
            return None;
        };
        let Expression::ArrayExpression(arr) = strip_parens(arg0.as_expression()?) else {
            return None;
        };
        let mut items = Vec::with_capacity(arr.elements.len());
        for elem in &arr.elements {
            let Expression::StringLiteral(s) = strip_parens(elem.as_expression()?) else {
                return None;
            };
            items.push(s.value.as_str()?.to_owned());
        }
        // Every value reference to `SET` must be strictly `SET.has(...)`.
        let nodes = self.sem.nodes();
        for r in scoping.get_resolved_references(sym) {
            if !r.is_value() {
                continue;
            }
            let rnode = r.node_id();
            let rspan = nodes.kind(rnode).span();
            let parent = nodes.parent_id(rnode);
            let AstKind::StaticMemberExpression(m) = nodes.kind(parent) else {
                return None;
            };
            if m.object.span() != rspan
                || m.property.name != "has"
                || is_member_written_or_deleted(self.sem, parent)
            {
                return None;
            }
            let call_node = nodes.parent_id(parent);
            let AstKind::CallExpression(c) = nodes.kind(call_node) else {
                return None;
            };
            if c.callee.span() != m.span {
                return None;
            }
        }
        Some(items)
    }

    fn verified_const_set_has_prop(
        &self,
        c: &'a oxc_ast::ast::CallExpression<'a>,
    ) -> Option<Vec<String>> {
        if c.arguments.len() != 1
            || c.arguments
                .iter()
                .any(|a| matches!(a, Argument::SpreadElement(_)))
        {
            return None;
        }
        let Expression::StaticMemberExpression(m) = strip_parens(&c.callee) else {
            return None;
        };
        if m.property.name != "has" {
            return None;
        }
        let arg0 = c.arguments[0].as_expression()?;
        if !self.is_prop_ident(arg0) {
            return None;
        }
        self.const_string_set_literals(&m.object)
    }

    /// Whether `e` is strictly `prop === '<expected>'` (or `'<expected>' === prop`).
    fn is_strict_prop_eq_literal(&self, e: &'a Expression<'a>, expected: &str) -> bool {
        let Expression::BinaryExpression(b) = strip_parens(e) else {
            return false;
        };
        if b.operator != oxc_ast::ast::BinaryOperator::StrictEquality {
            return false;
        }
        let check = |a: &'a Expression<'a>, lit: &'a Expression<'a>| {
            self.is_prop_ident(a)
                && matches!(
                    strip_parens(lit),
                    Expression::StringLiteral(s) if s.value.as_str() == Some(expected)
                )
        };
        check(&b.left, &b.right) || check(&b.right, &b.left)
    }

    /// Whether `e` guards `prop` as belonging to a verified `const` literal `Set`
    /// containing only Prisma raw SQL method names (`$queryRaw`, `$queryRawUnsafe`,
    /// `$queryRawTyped`, `$executeRaw`, `$executeRawUnsafe`).
    fn is_raw_methods_guard(&self, e: &'a Expression<'a>) -> bool {
        const PRISMA_RAW_METHODS: &[&str] = &[
            "$queryRaw",
            "$queryRawUnsafe",
            "$queryRawTyped",
            "$executeRaw",
            "$executeRawUnsafe",
        ];
        match strip_parens(e) {
            Expression::CallExpression(c) => {
                self.verified_const_set_has_prop(c).is_some_and(|xs| {
                    !xs.is_empty() && xs.iter().all(|s| PRISMA_RAW_METHODS.contains(&s.as_str()))
                })
            }
            Expression::LogicalExpression(l) if l.operator == LogicalOperator::And => {
                (self.is_safe_cond(&l.left) && self.is_raw_methods_guard(&l.right))
                    || (self.is_raw_methods_guard(&l.left) && self.is_safe_cond(&l.right))
            }
            _ => false,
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
                if !self.is_safe_cond(&i.test) {
                    return false;
                }
                let prev_tx = self.in_transaction_branch;
                let prev_raw = self.in_raw_methods_branch;
                if self.is_strict_prop_eq_literal(&i.test, "$transaction") {
                    self.in_transaction_branch = true;
                }
                if self.is_raw_methods_guard(&i.test) {
                    self.in_raw_methods_branch = true;
                }
                let then_ok = self.check_stmt(&i.consequent);
                self.in_transaction_branch = prev_tx;
                self.in_raw_methods_branch = prev_raw;
                then_ok && i.alternate.as_ref().is_none_or(|alt| self.check_stmt(alt))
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
                        matches!(
                            b.operator,
                            oxc_ast::ast::BinaryOperator::StrictEquality
                                | oxc_ast::ast::BinaryOperator::StrictInequality
                        ) && self.is_prop_ident(a)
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
                    || self.verified_const_set_has_prop(c).is_some()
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
                if let Some(m) = strip_parens(&c.callee).as_member_expression() {
                    return match m.static_property_name().and_then(|n| n.as_str()) {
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
                    };
                }
                self.is_safe_proxy_helper_call(c)
            }
            Expression::ConditionalExpression(c) => {
                self.is_safe_cond(&c.test)
                    && self.is_safe_return_expr(&c.consequent)
                    && self.is_safe_return_expr(&c.alternate)
            }
            _ => false,
        }
    }

    fn lookup_local_helper(&self, e: &Expression<'a>) -> Option<&'a Function<'a>> {
        let sym = self.ref_sym(e)?;
        let scoping = self.sem.scoping();
        if scoping.symbol_is_mutated(sym)
            || scoping.symbol_redeclarations(sym).len() > 1
            || self.ex.p.files[self.file]
                .exports
                .values()
                .any(|exp| matches!(exp, crate::project::Export::Local(s) if *s == sym))
        {
            return None;
        }
        let AstKind::Function(f) = self.sem.symbol_declaration(sym).kind() else {
            return None;
        };
        if f.r#async || f.generator || f.body.is_none() {
            return None;
        }
        Some(f)
    }

    fn is_safe_proxy_helper_call(&self, c: &'a oxc_ast::ast::CallExpression<'a>) -> bool {
        if self.helper_depth >= 2 {
            return false;
        }
        let Some(f) = self.lookup_local_helper(&c.callee) else {
            return false;
        };
        if f.params.rest.is_some()
            || f.params.items.iter().any(|p| p.initializer.is_some())
            || f.params.items.len() != c.arguments.len()
        {
            return false;
        }
        let Some(body) = &f.body else {
            return false;
        };
        // Form 1: direct client-forwarding helper `rawFromTransaction(tx, prop)`
        if c.arguments.len() == 2
            && c.arguments[0]
                .as_expression()
                .is_some_and(|a| self.is_safe_client_expr(a))
            && c.arguments[1]
                .as_expression()
                .is_some_and(|a| self.is_prop_ident(a))
        {
            let Some(p0) = f.params.items[0]
                .pattern
                .get_binding_identifier()
                .and_then(|id| id.symbol_id.get())
            else {
                return false;
            };
            let Some(p1) = f.params.items[1]
                .pattern
                .get_binding_identifier()
                .and_then(|id| id.symbol_id.get())
            else {
                return false;
            };
            if self.sem.scoping().symbol_is_mutated(p0)
                || self.sem.scoping().symbol_is_mutated(p1)
                || !body.statements.last().is_some_and(stmt_always_returns)
            {
                return false;
            }
            let mut safe_clients = HashSet::new();
            safe_clients.insert(p0);
            let mut nested = SafeProxyGetAudit {
                ex: self.ex,
                file: self.file,
                client_class: self.client_class,
                class_sym: self.class_sym,
                sem: self.sem,
                prop_sym: p1,
                receiver_sym: None,
                in_transaction_branch: false,
                in_raw_methods_branch: false,
                helper_depth: self.helper_depth + 1,
                safe_stores: HashMap::new(),
                safe_clients,
                safe_values: HashSet::new(),
            };
            return body.statements.iter().all(|s| nested.check_stmt(s));
        }
        // Form 2: throw-or-forward guard helper inside `RAW_METHODS` branch
        // (`rawOutsideTransaction(prop, Reflect.get(target, prop, receiver), receiver)`)
        if self.in_raw_methods_branch
            && c.arguments.len() == 3
            && c.arguments[0]
                .as_expression()
                .is_some_and(|a| self.is_prop_ident(a))
            && c.arguments[1]
                .as_expression()
                .is_some_and(|a| self.is_safe_return_expr(a))
            && c.arguments[2]
                .as_expression()
                .is_some_and(|a| self.is_safe_receiver_expr(a))
        {
            return self.is_safe_raw_guard_helper(f, body);
        }
        // Form 3: `$transaction` forwarding helper inside `prop === '$transaction'` branch
        // (`transactionFromContext(receiver)`)
        if self.in_transaction_branch
            && c.arguments.len() == 1
            && c.arguments[0]
                .as_expression()
                .is_some_and(|a| self.is_safe_receiver_expr(a))
        {
            return self.is_safe_tx_forwarding_helper(f, body);
        }
        false
    }

    fn is_safe_raw_guard_helper(
        &self,
        f: &'a Function<'a>,
        body: &'a oxc_ast::ast::FunctionBody<'a>,
    ) -> bool {
        let Some(p0) = f.params.items[0]
            .pattern
            .get_binding_identifier()
            .and_then(|id| id.symbol_id.get())
        else {
            return false;
        };
        let Some(fn_sym) = f.params.items[1]
            .pattern
            .get_binding_identifier()
            .and_then(|id| id.symbol_id.get())
        else {
            return false;
        };
        let Some(recv_sym) = f.params.items[2]
            .pattern
            .get_binding_identifier()
            .and_then(|id| id.symbol_id.get())
        else {
            return false;
        };
        if self.sem.scoping().symbol_is_mutated(p0)
            || self.sem.scoping().symbol_is_mutated(fn_sym)
            || self.sem.scoping().symbol_is_mutated(recv_sym)
        {
            return false;
        }
        let [Statement::ReturnStatement(ret)] = body.statements.as_slice() else {
            return false;
        };
        let Some(Expression::ArrowFunctionExpression(arrow)) =
            ret.argument.as_ref().map(strip_parens)
        else {
            return false;
        };
        if arrow.r#async || !arrow.params.items.is_empty() {
            return false;
        }
        let Some(args_sym) = arrow
            .params
            .rest
            .as_ref()
            .and_then(|r| r.rest.argument.get_binding_identifier())
            .and_then(|id| id.symbol_id.get())
        else {
            return false;
        };
        if self.sem.scoping().symbol_is_mutated(args_sym) {
            return false;
        }
        let oxc_ast::ast::ArrowFunctionBody::FunctionBody(ab) = &arrow.body else {
            return false;
        };
        let Some((last, init_stmts)) = ab.statements.split_last() else {
            return false;
        };
        // Last statement must be `return fn_sym.apply(recv_sym, args_sym)`.
        let Statement::ReturnStatement(last_ret) = last else {
            return false;
        };
        let Some(Expression::CallExpression(apply_call)) =
            last_ret.argument.as_ref().map(strip_parens)
        else {
            return false;
        };
        let Expression::StaticMemberExpression(apply_m) = strip_parens(&apply_call.callee) else {
            return false;
        };
        if apply_m.property.name != "apply"
            || self.ref_sym(&apply_m.object) != Some(fn_sym)
            || apply_call.arguments.len() != 2
            || apply_call.arguments[0]
                .as_expression()
                .is_none_or(|a| self.ref_sym(a) != Some(recv_sym))
            || apply_call.arguments[1]
                .as_expression()
                .is_none_or(|a| self.ref_sym(a) != Some(args_sym))
        {
            return false;
        }
        // Preceding statements may only be pure `const` bindings or
        // `if (<pure>) { throw new Error(...); }` guards with zero mutations.
        let mut pure = PureNoMutationAudit::new(self.ex, self.file, self.sem);
        pure.string_syms.insert(p0);
        pure.array_syms.insert(args_sym);
        for stmt in init_stmts {
            match stmt {
                Statement::VariableDeclaration(vd) if vd.kind == VariableDeclarationKind::Const => {
                    for d in &vd.declarations {
                        let Some(init) = &d.init else {
                            return false;
                        };
                        let kind = pure.eval_and_audit_expr(init);
                        if pure.unsafe_found {
                            return false;
                        }
                        if let BindingPattern::BindingIdentifier(id) = &d.id
                            && let Some(sym) = id.symbol_id.get()
                        {
                            match kind {
                                PureKind::String => {
                                    pure.string_syms.insert(sym);
                                }
                                PureKind::StringOrUndefined => {
                                    pure.string_or_undef_syms.insert(sym);
                                }
                                _ => {}
                            }
                        } else if !matches!(&d.id, BindingPattern::ArrayPattern(_)) {
                            return false;
                        }
                    }
                }
                Statement::IfStatement(i) if i.alternate.is_none() => {
                    pure.check_expr(&i.test);
                    if pure.unsafe_found {
                        return false;
                    }
                    let saved = pure.enter_truthy_narrowing(&i.test);
                    let throw_ok = is_pure_throw_error_stmt(&i.consequent, &mut pure);
                    pure.restore_narrowing(saved);
                    if !throw_ok || pure.unsafe_found {
                        return false;
                    }
                }
                _ => return false,
            }
        }
        true
    }

    fn is_safe_tx_forwarding_helper(
        &self,
        f: &'a Function<'a>,
        body: &'a oxc_ast::ast::FunctionBody<'a>,
    ) -> bool {
        let Some(svc_sym) = f.params.items[0]
            .pattern
            .get_binding_identifier()
            .and_then(|id| id.symbol_id.get())
        else {
            return false;
        };
        if self.sem.scoping().symbol_is_mutated(svc_sym) {
            return false;
        }
        let [Statement::ReturnStatement(ret)] = body.statements.as_slice() else {
            return false;
        };
        let Some(Expression::ArrowFunctionExpression(arrow)) =
            ret.argument.as_ref().map(strip_parens)
        else {
            return false;
        };
        if arrow.r#async
            || arrow.params.rest.is_some()
            || !(1..=2).contains(&arrow.params.items.len())
            || arrow.params.items.iter().any(|p| p.initializer.is_some())
        {
            return false;
        }
        let Some(arg_sym) = arrow.params.items[0]
            .pattern
            .get_binding_identifier()
            .and_then(|id| id.symbol_id.get())
        else {
            return false;
        };
        let opt_sym = match arrow.params.items.get(1) {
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
        if self.sem.scoping().symbol_is_mutated(arg_sym)
            || opt_sym.is_some_and(|s| self.sem.scoping().symbol_is_mutated(s))
        {
            return false;
        }
        match &arrow.body {
            oxc_ast::ast::ArrowFunctionBody::FunctionBody(ab) => {
                if !ab.statements.last().is_some_and(stmt_always_returns) {
                    return false;
                }
                let mut tx_locals: HashSet<SymbolId> = HashSet::new();
                for stmt in &ab.statements {
                    if !self.check_tx_forwarding_stmt(
                        stmt,
                        svc_sym,
                        arg_sym,
                        opt_sym,
                        &mut tx_locals,
                    ) {
                        return false;
                    }
                }
                true
            }
            other => other
                .as_expression()
                .is_some_and(|e| self.is_client_tx_call(e, svc_sym, arg_sym, opt_sym)),
        }
    }

    fn check_tx_forwarding_stmt(
        &self,
        stmt: &'a Statement<'a>,
        svc_sym: SymbolId,
        arg_sym: SymbolId,
        opt_sym: Option<SymbolId>,
        tx_locals: &mut HashSet<SymbolId>,
    ) -> bool {
        match stmt {
            Statement::BlockStatement(b) => b
                .body
                .iter()
                .all(|s| self.check_tx_forwarding_stmt(s, svc_sym, arg_sym, opt_sym, tx_locals)),
            Statement::VariableDeclaration(vd) if vd.kind == VariableDeclarationKind::Const => {
                for d in &vd.declarations {
                    let BindingPattern::BindingIdentifier(id) = &d.id else {
                        return false;
                    };
                    let Some(sym) = id.symbol_id.get() else {
                        return false;
                    };
                    if self.sem.scoping().symbol_is_mutated(sym) {
                        return false;
                    }
                    let Some(init) = &d.init else {
                        return false;
                    };
                    if !self.is_safe_client_expr(init) {
                        return false;
                    }
                    tx_locals.insert(sym);
                }
                true
            }
            Statement::IfStatement(i) if i.alternate.is_none() => {
                // `if (typeof arg === 'function') return svc.<wrapper>(arg, options?);`
                if self.is_typeof_function_check(&i.test, arg_sym) {
                    return self.is_wrapper_return_stmt(&i.consequent, svc_sym, arg_sym, opt_sym);
                }
                // `if (!tx || !Array.isArray(arg)) return clientTransaction(svc, arg, options?);`
                if self.is_tx_array_fallback_cond(&i.test, arg_sym, tx_locals) {
                    return self.is_client_tx_return_stmt(&i.consequent, svc_sym, arg_sym, opt_sym);
                }
                false
            }
            Statement::ReturnStatement(r) => r.argument.as_ref().is_some_and(|arg| {
                self.is_client_tx_call(arg, svc_sym, arg_sym, opt_sym)
                    || self.is_sequential_array_await_iife(arg, arg_sym)
            }),
            _ => false,
        }
    }

    fn is_typeof_function_check(&self, e: &'a Expression<'a>, arg_sym: SymbolId) -> bool {
        let Expression::BinaryExpression(b) = strip_parens(e) else {
            return false;
        };
        if b.operator != oxc_ast::ast::BinaryOperator::StrictEquality {
            return false;
        }
        let check = |a: &'a Expression<'a>, lit: &'a Expression<'a>| {
            matches!(
                strip_parens(a),
                Expression::UnaryExpression(u)
                    if u.operator == UnaryOperator::Typeof && self.ref_sym(&u.argument) == Some(arg_sym)
            ) && matches!(
                strip_parens(lit),
                Expression::StringLiteral(s) if s.value.as_str() == Some("function")
            )
        };
        check(&b.left, &b.right) || check(&b.right, &b.left)
    }

    fn is_tx_array_fallback_cond(
        &self,
        e: &'a Expression<'a>,
        arg_sym: SymbolId,
        tx_locals: &HashSet<SymbolId>,
    ) -> bool {
        match strip_parens(e) {
            Expression::LogicalExpression(l) if l.operator == LogicalOperator::Or => {
                self.is_tx_array_fallback_cond(&l.left, arg_sym, tx_locals)
                    && self.is_tx_array_fallback_cond(&l.right, arg_sym, tx_locals)
            }
            Expression::UnaryExpression(u) if u.operator == UnaryOperator::LogicalNot => {
                match strip_parens(&u.argument) {
                    Expression::Identifier(_) => self
                        .ref_sym(&u.argument)
                        .is_some_and(|s| tx_locals.contains(&s)),
                    Expression::CallExpression(c) => {
                        c.arguments.len() == 1
                            && c.arguments[0]
                                .as_expression()
                                .is_some_and(|a| self.ref_sym(a) == Some(arg_sym))
                            && matches!(
                                strip_parens(&c.callee),
                                Expression::StaticMemberExpression(m)
                                    if m.property.name == "isArray"
                                        && is_unshadowed_global(self.sem, &m.object, "Array")
                            )
                    }
                    _ => false,
                }
            }
            _ => false,
        }
    }

    fn is_wrapper_return_stmt(
        &self,
        stmt: &'a Statement<'a>,
        svc_sym: SymbolId,
        arg_sym: SymbolId,
        opt_sym: Option<SymbolId>,
    ) -> bool {
        let ret = match stmt {
            Statement::ReturnStatement(r) => r,
            Statement::BlockStatement(b) => match b.body.as_slice() {
                [Statement::ReturnStatement(r)] => r,
                _ => return false,
            },
            _ => return false,
        };
        let Some(Expression::CallExpression(c)) = ret.argument.as_ref().map(strip_parens) else {
            return false;
        };
        let Expression::StaticMemberExpression(m) = strip_parens(&c.callee) else {
            return false;
        };
        if self.ref_sym(&m.object) != Some(svc_sym) {
            return false;
        }
        let full = format!("{}.{}", self.client_class.name(), m.property.name.as_str());
        if self.ex.wrapper_name(Some(&full)).is_none() {
            return false;
        }
        self.args_match_tx_forward(&c.arguments, arg_sym, opt_sym)
    }

    fn is_client_tx_return_stmt(
        &self,
        stmt: &'a Statement<'a>,
        svc_sym: SymbolId,
        arg_sym: SymbolId,
        opt_sym: Option<SymbolId>,
    ) -> bool {
        let ret = match stmt {
            Statement::ReturnStatement(r) => r,
            Statement::BlockStatement(b) => match b.body.as_slice() {
                [Statement::ReturnStatement(r)] => r,
                _ => return false,
            },
            _ => return false,
        };
        ret.argument
            .as_ref()
            .is_some_and(|e| self.is_client_tx_call(e, svc_sym, arg_sym, opt_sym))
    }

    fn args_match_tx_forward(
        &self,
        args: &'a [Argument<'a>],
        arg_sym: SymbolId,
        opt_sym: Option<SymbolId>,
    ) -> bool {
        if args.is_empty() || args.len() > 2 {
            return false;
        }
        let arg0_ok = args[0]
            .as_expression()
            .is_some_and(|e| self.ref_sym(e) == Some(arg_sym));
        let arg1_ok = match args.get(1) {
            None => true,
            Some(a) => {
                opt_sym.is_some()
                    && a.as_expression()
                        .is_some_and(|e| self.ref_sym(e) == opt_sym)
            }
        };
        arg0_ok && arg1_ok
    }

    /// Recognizes `PrismaClient.prototype.$transaction.call(svc, arg, options?)`
    /// or a same-file non-exported helper doing strictly that.
    fn is_client_tx_call(
        &self,
        e: &'a Expression<'a>,
        svc_sym: SymbolId,
        arg_sym: SymbolId,
        opt_sym: Option<SymbolId>,
    ) -> bool {
        let Expression::CallExpression(c) = strip_parens(e) else {
            return false;
        };
        if c.arguments
            .iter()
            .any(|a| matches!(a, Argument::SpreadElement(_)))
        {
            return false;
        }
        // Direct `PrismaClient.prototype.$transaction.call(svc, arg, opt?)`
        if let Expression::StaticMemberExpression(m) = strip_parens(&c.callee)
            && m.property.name == "call"
            && self.is_prisma_proto_tx_expr(&m.object, None)
            && c.arguments.len() >= 2
            && c.arguments[0]
                .as_expression()
                .is_some_and(|a| self.ref_sym(a) == Some(svc_sym))
            && self.args_match_tx_forward(&c.arguments[1..], arg_sym, opt_sym)
        {
            return true;
        }
        // Same-file helper `clientTransaction(svc, arg, opt?)`
        let Some(f) = self.lookup_local_helper(&c.callee) else {
            return false;
        };
        if f.params.rest.is_some()
            || f.params.items.iter().any(|p| p.initializer.is_some())
            || !(2..=3).contains(&f.params.items.len())
            || c.arguments.len() < 2
            || c.arguments.len() > f.params.items.len()
        {
            return false;
        }
        if c.arguments[0]
            .as_expression()
            .is_none_or(|a| self.ref_sym(a) != Some(svc_sym))
            || !self.args_match_tx_forward(&c.arguments[1..], arg_sym, opt_sym)
        {
            return false;
        }
        let Some(p_svc) = f.params.items[0]
            .pattern
            .get_binding_identifier()
            .and_then(|id| id.symbol_id.get())
        else {
            return false;
        };
        let Some(p_arg) = f.params.items[1]
            .pattern
            .get_binding_identifier()
            .and_then(|id| id.symbol_id.get())
        else {
            return false;
        };
        let p_opt = f.params.items.get(2).and_then(|p| {
            p.pattern
                .get_binding_identifier()
                .and_then(|id| id.symbol_id.get())
        });
        if self.sem.scoping().symbol_is_mutated(p_svc)
            || self.sem.scoping().symbol_is_mutated(p_arg)
            || p_opt.is_some_and(|s| self.sem.scoping().symbol_is_mutated(s))
        {
            return false;
        }
        let Some(body) = &f.body else {
            return false;
        };
        let mut tx_fn_sym: Option<SymbolId> = None;
        let Some((last, init_stmts)) = body.statements.split_last() else {
            return false;
        };
        for stmt in init_stmts {
            let Statement::VariableDeclaration(vd) = stmt else {
                return false;
            };
            if vd.kind != VariableDeclarationKind::Const || vd.declarations.len() != 1 {
                return false;
            }
            let d = &vd.declarations[0];
            let BindingPattern::BindingIdentifier(id) = &d.id else {
                return false;
            };
            let Some(sym) = id.symbol_id.get() else {
                return false;
            };
            if self.sem.scoping().symbol_is_mutated(sym) {
                return false;
            }
            let Some(init) = &d.init else {
                return false;
            };
            if !self.is_prisma_proto_tx_expr(init, None) {
                return false;
            }
            tx_fn_sym = Some(sym);
        }
        let Statement::ReturnStatement(ret) = last else {
            return false;
        };
        let Some(Expression::CallExpression(call)) = ret.argument.as_ref().map(strip_parens) else {
            return false;
        };
        let Expression::StaticMemberExpression(m) = strip_parens(&call.callee) else {
            return false;
        };
        m.property.name == "call"
            && self.is_prisma_proto_tx_expr(&m.object, tx_fn_sym)
            && call.arguments.len() >= 2
            && call.arguments[0]
                .as_expression()
                .is_some_and(|a| self.ref_sym(a) == Some(p_svc))
            && self.args_match_tx_forward(&call.arguments[1..], p_arg, p_opt)
    }

    fn is_prisma_proto_tx_expr(&self, e: &'a Expression<'a>, alias: Option<SymbolId>) -> bool {
        if let Some(a) = alias
            && self.ref_sym(e) == Some(a)
        {
            return true;
        }
        let Expression::StaticMemberExpression(m) = strip_parens(e) else {
            return false;
        };
        if m.property.name != "$transaction" {
            return false;
        }
        let Expression::StaticMemberExpression(proto) = strip_parens(&m.object) else {
            return false;
        };
        if proto.property.name != "prototype" {
            return false;
        }
        self.ref_sym(&proto.object).is_some_and(|sym| {
            self.ex
                .is_verified_prisma_import(self.file, sym, "PrismaClient")
        })
    }

    /// Recognizes `(async () => { const results = []; for (const q of arg) { results.push(await q); } return results; })()`.
    fn is_sequential_array_await_iife(&self, e: &'a Expression<'a>, arg_sym: SymbolId) -> bool {
        let Expression::CallExpression(c) = strip_parens(e) else {
            return false;
        };
        if !c.arguments.is_empty() {
            return false;
        }
        let Expression::ArrowFunctionExpression(arrow) = strip_parens(&c.callee) else {
            return false;
        };
        if !arrow.r#async || !arrow.params.items.is_empty() || arrow.params.rest.is_some() {
            return false;
        }
        let oxc_ast::ast::ArrowFunctionBody::FunctionBody(ab) = &arrow.body else {
            return false;
        };
        let [
            Statement::VariableDeclaration(vd),
            Statement::ForOfStatement(fo),
            Statement::ReturnStatement(ret),
        ] = ab.statements.as_slice()
        else {
            return false;
        };
        if vd.kind != VariableDeclarationKind::Const || vd.declarations.len() != 1 {
            return false;
        }
        let BindingPattern::BindingIdentifier(res_id) = &vd.declarations[0].id else {
            return false;
        };
        let Some(res_sym) = res_id.symbol_id.get() else {
            return false;
        };
        if self.sem.scoping().symbol_is_mutated(res_sym)
            || !vd.declarations[0]
                .init
                .as_ref()
                .map(strip_parens)
                .is_some_and(
                    |i| matches!(i, Expression::ArrayExpression(a) if a.elements.is_empty()),
                )
        {
            return false;
        }
        if self.ref_sym(&fo.right) != Some(arg_sym) {
            return false;
        }
        let ForStatementLeft::VariableDeclaration(loop_vd) = &fo.left else {
            return false;
        };
        if loop_vd.declarations.len() != 1 {
            return false;
        }
        let BindingPattern::BindingIdentifier(q_id) = &loop_vd.declarations[0].id else {
            return false;
        };
        let Some(q_sym) = q_id.symbol_id.get() else {
            return false;
        };
        let push_stmt = match &fo.body {
            Statement::BlockStatement(b) => match b.body.as_slice() {
                [s] => s,
                _ => return false,
            },
            s => s,
        };
        let Statement::ExpressionStatement(es) = push_stmt else {
            return false;
        };
        let Expression::CallExpression(push_c) = strip_parens(&es.expression) else {
            return false;
        };
        let Expression::StaticMemberExpression(push_m) = strip_parens(&push_c.callee) else {
            return false;
        };
        if push_m.property.name != "push"
            || self.ref_sym(&push_m.object) != Some(res_sym)
            || push_c.arguments.len() != 1
        {
            return false;
        }
        let Some(Expression::AwaitExpression(aw)) =
            push_c.arguments[0].as_expression().map(strip_parens)
        else {
            return false;
        };
        self.ref_sym(&aw.argument) == Some(q_sym)
            && ret
                .argument
                .as_ref()
                .is_some_and(|a| self.ref_sym(a) == Some(res_sym))
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum PureKind {
    String,
    StringOrUndefined,
    Undefined,
    Other,
}

impl PureKind {
    fn join(self, other: Self) -> Self {
        match (self, other) {
            (Self::String, Self::String) => Self::String,
            (Self::Undefined, Self::Undefined) => Self::Undefined,
            (Self::String | Self::StringOrUndefined, Self::Undefined | Self::StringOrUndefined)
            | (Self::Undefined | Self::StringOrUndefined, Self::String | Self::StringOrUndefined) => {
                Self::StringOrUndefined
            }
            _ => Self::Other,
        }
    }
}

struct PureNarrowingSnapshot {
    added_strings: Vec<SymbolId>,
    added_arrays: Vec<SymbolId>,
    added_array_members: Vec<(SymbolId, String)>,
}

/// Strict read-only purity audit for throw-or-forward guard helpers inside
/// `RAW_METHODS` branches of an ambient client `Proxy`. Rejects every property
/// mutation, `delete`, `this`, `with`, function/class/object escapes, and any
/// call outside verified RegExp `.test(string)`, string-proven methods,
/// `Array.isArray`, narrowed `Array.join(stringLit)`, verified `Prisma.sql`,
/// or audited same-file pure helpers.
struct PureNoMutationAudit<'x, 'p, 'a> {
    ex: &'x Extractor<'p, 'a>,
    file: FileId,
    sem: &'x Semantic<'a>,
    visited_helpers: HashMap<SymbolId, PureKind>,
    active_helpers: HashSet<SymbolId>,
    string_syms: HashSet<SymbolId>,
    string_or_undef_syms: HashSet<SymbolId>,
    array_syms: HashSet<SymbolId>,
    array_member_narrowed: HashSet<(SymbolId, String)>,
    return_kind: Option<PureKind>,
    depth: u32,
    unsafe_found: bool,
}

impl<'x, 'p, 'a> PureNoMutationAudit<'x, 'p, 'a> {
    fn new(ex: &'x Extractor<'p, 'a>, file: FileId, sem: &'x Semantic<'a>) -> Self {
        Self {
            ex,
            file,
            sem,
            visited_helpers: HashMap::new(),
            active_helpers: HashSet::new(),
            string_syms: HashSet::new(),
            string_or_undef_syms: HashSet::new(),
            array_syms: HashSet::new(),
            array_member_narrowed: HashSet::new(),
            return_kind: None,
            depth: 0,
            unsafe_found: false,
        }
    }

    fn ref_sym(&self, e: &Expression<'_>) -> Option<SymbolId> {
        let Expression::Identifier(id) = strip_parens(e) else {
            return None;
        };
        id.reference_id
            .get()
            .and_then(|r| self.sem.scoping().get_reference(r).symbol_id())
    }

    fn check_expr(&mut self, e: &Expression<'a>) {
        if !self.unsafe_found {
            self.visit_expression(e);
        }
    }

    fn eval_and_audit_expr(&mut self, e: &Expression<'a>) -> PureKind {
        self.check_expr(e);
        if self.unsafe_found {
            return PureKind::Other;
        }
        self.expr_kind(e)
    }

    fn is_verified_regexp_expr(&self, e: &Expression<'_>) -> bool {
        match strip_parens(e) {
            Expression::RegExpLiteral(_) => true,
            Expression::NewExpression(n) => {
                is_unshadowed_global(self.sem, &n.callee, "RegExp")
                    && (1..=2).contains(&n.arguments.len())
                    && n.arguments.iter().all(|a| {
                        a.as_expression().is_some_and(|e| {
                            matches!(strip_parens(e), Expression::StringLiteral(_))
                        })
                    })
            }
            Expression::Identifier(_) => self.ref_sym(e).is_some_and(|sym| {
                !self.sem.scoping().symbol_is_mutated(sym)
                    && self.sem.scoping().symbol_redeclarations(sym).len() <= 1
                    && matches!(
                        self.sem.symbol_declaration(sym).kind(),
                        AstKind::VariableDeclarator(d)
                            if matches!(&d.id, BindingPattern::BindingIdentifier(_))
                                && d.init.as_ref().is_some_and(|i| self.is_verified_regexp_expr(i))
                    )
            }),
            _ => false,
        }
    }

    fn is_verified_prisma_sql_call(&self, c: &CallExpression<'_>) -> bool {
        let Expression::StaticMemberExpression(m) = strip_parens(&c.callee) else {
            return false;
        };
        m.property.name == "sql"
            && self
                .ref_sym(&m.object)
                .is_some_and(|sym| self.ex.is_verified_prisma_import(self.file, sym, "Prisma"))
    }

    fn is_verified_string_array_expr(&self, e: &Expression<'_>) -> bool {
        match strip_parens(e) {
            Expression::Identifier(_) => self
                .ref_sym(e)
                .is_some_and(|sym| self.array_syms.contains(&sym)),
            Expression::StaticMemberExpression(m) => {
                let prop = m.property.name.as_str();
                if prop == "strings"
                    && matches!(
                        strip_parens(&m.object),
                        Expression::CallExpression(c) if self.is_verified_prisma_sql_call(c)
                    )
                {
                    return true;
                }
                !self.ex.writes.accessor(prop)
                    && self.ref_sym(&m.object).is_some_and(|sym| {
                        self.array_member_narrowed.contains(&(sym, prop.to_owned()))
                    })
            }
            _ => false,
        }
    }

    fn expr_kind(&self, e: &Expression<'_>) -> PureKind {
        match strip_parens(e) {
            Expression::StringLiteral(_) | Expression::TemplateLiteral(_) => PureKind::String,
            Expression::Identifier(id) => {
                if id.name == "undefined"
                    && id
                        .reference_id
                        .get()
                        .and_then(|r| self.sem.scoping().get_reference(r).symbol_id())
                        .is_none()
                {
                    return PureKind::Undefined;
                }
                if let Some(sym) = self.ref_sym(e) {
                    if self.string_syms.contains(&sym) {
                        return PureKind::String;
                    }
                    if self.string_or_undef_syms.contains(&sym) {
                        return PureKind::StringOrUndefined;
                    }
                    if !self.sem.scoping().symbol_is_mutated(sym)
                        && self.sem.scoping().symbol_redeclarations(sym).len() <= 1
                        && let AstKind::VariableDeclarator(d) =
                            self.sem.symbol_declaration(sym).kind()
                        && matches!(&d.id, BindingPattern::BindingIdentifier(_))
                        && let Some(init) = &d.init
                        && matches!(strip_parens(init), Expression::StringLiteral(_))
                    {
                        return PureKind::String;
                    }
                }
                PureKind::Other
            }
            Expression::ComputedMemberExpression(m)
                if self.expr_kind(&m.object) == PureKind::String =>
            {
                PureKind::String
            }
            Expression::CallExpression(c) => match strip_parens(&c.callee) {
                Expression::StaticMemberExpression(m) => {
                    let prop = m.property.name.as_str();
                    if (self.expr_kind(&m.object) == PureKind::String
                        && matches!(
                            prop,
                            "trim" | "replace" | "slice" | "toLowerCase" | "toUpperCase" | "charAt"
                        ))
                        || (prop == "join" && self.is_verified_string_array_expr(&m.object))
                    {
                        PureKind::String
                    } else {
                        PureKind::Other
                    }
                }
                Expression::Identifier(_) => self
                    .ref_sym(&c.callee)
                    .and_then(|sym| self.visited_helpers.get(&sym).copied())
                    .unwrap_or(PureKind::Other),
                _ => PureKind::Other,
            },
            _ => PureKind::Other,
        }
    }

    fn is_verified_string_expr(&self, e: &Expression<'_>) -> bool {
        self.expr_kind(e) == PureKind::String
    }

    fn is_pure_numeric_expr(&self, e: &Expression<'_>) -> bool {
        match strip_parens(e) {
            Expression::NumericLiteral(_) => true,
            Expression::Identifier(_) => self.ref_sym(e).is_some_and(|sym| {
                self.sem.scoping().symbol_scope_id(sym) != self.sem.scoping().root_scope_id()
            }),
            Expression::UnaryExpression(u)
                if matches!(
                    u.operator,
                    UnaryOperator::UnaryNegation | UnaryOperator::UnaryPlus
                ) =>
            {
                self.is_pure_numeric_expr(&u.argument)
            }
            Expression::BinaryExpression(b) => {
                self.is_pure_numeric_expr(&b.left) && self.is_pure_numeric_expr(&b.right)
            }
            Expression::StaticMemberExpression(m) if m.property.name == "length" => {
                self.is_verified_string_expr(&m.object)
                    || self.is_verified_string_array_expr(&m.object)
            }
            _ => false,
        }
    }

    fn collect_truthy_narrowings(
        &self,
        e: &Expression<'_>,
        strings: &mut Vec<SymbolId>,
        arrays: &mut Vec<SymbolId>,
        array_members: &mut Vec<(SymbolId, String)>,
    ) {
        match strip_parens(e) {
            Expression::LogicalExpression(l) if l.operator == LogicalOperator::And => {
                self.collect_truthy_narrowings(&l.left, strings, arrays, array_members);
                self.collect_truthy_narrowings(&l.right, strings, arrays, array_members);
            }
            Expression::BinaryExpression(b)
                if b.operator == oxc_ast::ast::BinaryOperator::StrictEquality =>
            {
                let mut check = |a: &Expression<'_>, lit: &Expression<'_>| {
                    if let Expression::UnaryExpression(u) = strip_parens(a)
                        && u.operator == UnaryOperator::Typeof
                        && matches!(
                            strip_parens(lit),
                            Expression::StringLiteral(s) if s.value.as_str() == Some("string")
                        )
                        && let Some(sym) = self.ref_sym(&u.argument)
                    {
                        strings.push(sym);
                    }
                };
                check(&b.left, &b.right);
                check(&b.right, &b.left);
            }
            Expression::CallExpression(c)
                if c.arguments.len() == 1
                    && matches!(
                        strip_parens(&c.callee),
                        Expression::StaticMemberExpression(m)
                            if m.property.name == "isArray"
                                && is_unshadowed_global(self.sem, &m.object, "Array")
                    ) =>
            {
                if let Some(arg) = c.arguments[0].as_expression() {
                    match strip_parens(arg) {
                        Expression::Identifier(_) => {
                            if let Some(sym) = self.ref_sym(arg) {
                                arrays.push(sym);
                            }
                        }
                        Expression::StaticMemberExpression(m) => {
                            let prop = m.property.name.as_str();
                            if !self.ex.writes.accessor(prop)
                                && let Some(sym) = self.ref_sym(&m.object)
                            {
                                array_members.push((sym, prop.to_owned()));
                            }
                        }
                        _ => {}
                    }
                }
            }
            Expression::Identifier(_) => {
                if let Some(sym) = self.ref_sym(e)
                    && self.string_or_undef_syms.contains(&sym)
                {
                    strings.push(sym);
                }
            }
            _ => {}
        }
    }

    fn enter_truthy_narrowing(&mut self, test: &Expression<'_>) -> PureNarrowingSnapshot {
        let mut strings = Vec::new();
        let mut arrays = Vec::new();
        let mut array_members = Vec::new();
        self.collect_truthy_narrowings(test, &mut strings, &mut arrays, &mut array_members);
        let mut added_strings = Vec::new();
        for s in strings {
            if self.string_syms.insert(s) {
                added_strings.push(s);
            }
        }
        let mut added_arrays = Vec::new();
        for a in arrays {
            if self.array_syms.insert(a) {
                added_arrays.push(a);
            }
        }
        let mut added_array_members = Vec::new();
        for am in array_members {
            if self.array_member_narrowed.insert(am.clone()) {
                added_array_members.push(am);
            }
        }
        PureNarrowingSnapshot {
            added_strings,
            added_arrays,
            added_array_members,
        }
    }

    fn restore_narrowing(&mut self, snap: PureNarrowingSnapshot) {
        for s in snap.added_strings {
            self.string_syms.remove(&s);
        }
        for a in snap.added_arrays {
            self.array_syms.remove(&a);
        }
        for am in snap.added_array_members {
            self.array_member_narrowed.remove(&am);
        }
    }
}

fn is_pure_throw_error_stmt<'a>(
    stmt: &'a Statement<'a>,
    pure: &mut PureNoMutationAudit<'_, '_, 'a>,
) -> bool {
    let throw_stmt = match stmt {
        Statement::ThrowStatement(t) => t,
        Statement::BlockStatement(b) => match b.body.as_slice() {
            [Statement::ThrowStatement(t)] => t,
            _ => return false,
        },
        _ => return false,
    };
    let Expression::NewExpression(n) = strip_parens(&throw_stmt.argument) else {
        return false;
    };
    if !is_unshadowed_global(pure.sem, &n.callee, "Error") {
        return false;
    }
    for arg in &n.arguments {
        let Some(e) = arg.as_expression() else {
            return false;
        };
        pure.check_expr(e);
        if pure.unsafe_found {
            return false;
        }
    }
    true
}

impl<'a> Visit<'a> for PureNoMutationAudit<'_, '_, 'a> {
    fn visit_with_statement(&mut self, _: &WithStatement<'a>) {
        self.unsafe_found = true;
    }

    fn visit_this_expression(&mut self, _: &oxc_ast::ast::ThisExpression) {
        self.unsafe_found = true;
    }

    fn visit_object_expression(&mut self, _: &oxc_ast::ast::ObjectExpression<'a>) {
        self.unsafe_found = true;
    }

    fn visit_object_pattern(&mut self, _: &ObjectPattern<'a>) {
        self.unsafe_found = true;
    }

    fn visit_variable_declarator(&mut self, it: &oxc_ast::ast::VariableDeclarator<'a>) {
        if self.unsafe_found {
            return;
        }
        if let Some(init) = &it.init {
            let kind = self.eval_and_audit_expr(init);
            if self.unsafe_found {
                return;
            }
            if let BindingPattern::BindingIdentifier(id) = &it.id
                && let Some(sym) = id.symbol_id.get()
            {
                match kind {
                    PureKind::String => {
                        self.string_syms.insert(sym);
                    }
                    PureKind::StringOrUndefined => {
                        self.string_or_undef_syms.insert(sym);
                    }
                    _ => {}
                }
            }
        }
        self.visit_binding_pattern(&it.id);
    }

    fn visit_if_statement(&mut self, it: &oxc_ast::ast::IfStatement<'a>) {
        if self.unsafe_found {
            return;
        }
        self.visit_expression(&it.test);
        if self.unsafe_found {
            return;
        }
        let saved = self.enter_truthy_narrowing(&it.test);
        self.visit_statement(&it.consequent);
        self.restore_narrowing(saved);
        if !self.unsafe_found
            && let Some(alt) = &it.alternate
        {
            self.visit_statement(alt);
        }
    }

    fn visit_logical_expression(&mut self, it: &oxc_ast::ast::LogicalExpression<'a>) {
        if self.unsafe_found {
            return;
        }
        self.visit_expression(&it.left);
        if self.unsafe_found {
            return;
        }
        if it.operator == LogicalOperator::And {
            let saved = self.enter_truthy_narrowing(&it.left);
            self.visit_expression(&it.right);
            self.restore_narrowing(saved);
        } else {
            self.visit_expression(&it.right);
        }
    }

    fn visit_return_statement(&mut self, it: &oxc_ast::ast::ReturnStatement<'a>) {
        if self.unsafe_found {
            return;
        }
        let kind = match &it.argument {
            Some(arg) => self.eval_and_audit_expr(arg),
            None => PureKind::Undefined,
        };
        if !self.unsafe_found {
            self.return_kind = Some(match self.return_kind {
                Some(prev) => prev.join(kind),
                None => kind,
            });
        }
    }

    fn visit_assignment_expression(&mut self, it: &AssignmentExpression<'a>) {
        // Allow assigning only to local (non-root, non-global) plain `Identifier`s
        // (e.g. `i += 1`, `out += c`). If a `string_syms` variable is assigned a
        // non-string value, drop it from `string_syms`.
        let target_sym = match &it.left {
            AssignmentTarget::AssignmentTargetIdentifier(id) => id
                .reference_id
                .get()
                .and_then(|r| self.sem.scoping().get_reference(r).symbol_id())
                .filter(|&sym| {
                    self.sem.scoping().symbol_scope_id(sym) != self.sem.scoping().root_scope_id()
                }),
            _ => None,
        };
        let Some(sym) = target_sym else {
            self.unsafe_found = true;
            return;
        };
        let rhs_kind = self.eval_and_audit_expr(&it.right);
        if self.unsafe_found {
            return;
        }
        if self.string_syms.contains(&sym)
            && !(matches!(
                it.operator,
                oxc_ast::ast::AssignmentOperator::Assign
                    | oxc_ast::ast::AssignmentOperator::Addition
            ) && rhs_kind == PureKind::String)
        {
            self.string_syms.remove(&sym);
        }
    }

    fn visit_update_expression(&mut self, it: &UpdateExpression<'a>) {
        let target_sym = match &it.argument {
            SimpleAssignmentTarget::AssignmentTargetIdentifier(id) => id
                .reference_id
                .get()
                .and_then(|r| self.sem.scoping().get_reference(r).symbol_id())
                .filter(|&sym| {
                    self.sem.scoping().symbol_scope_id(sym) != self.sem.scoping().root_scope_id()
                }),
            _ => None,
        };
        let Some(sym) = target_sym else {
            self.unsafe_found = true;
            return;
        };
        self.string_syms.remove(&sym);
        walk::walk_update_expression(self, it);
    }

    fn visit_new_expression(&mut self, it: &NewExpression<'a>) {
        if is_unshadowed_global(self.sem, &it.callee, "Error") {
            walk::walk_new_expression(self, it);
            return;
        }
        if is_unshadowed_global(self.sem, &it.callee, "RegExp")
            && (1..=2).contains(&it.arguments.len())
            && it.arguments.iter().all(|a| {
                a.as_expression()
                    .is_some_and(|e| matches!(strip_parens(e), Expression::StringLiteral(_)))
            })
        {
            return;
        }
        self.unsafe_found = true;
    }

    fn visit_function(&mut self, _: &Function<'a>, _: oxc_semantic::ScopeFlags) {
        self.unsafe_found = true;
    }

    fn visit_arrow_function_expression(&mut self, _: &oxc_ast::ast::ArrowFunctionExpression<'a>) {
        self.unsafe_found = true;
    }

    fn visit_member_expression(&mut self, it: &MemberExpression<'a>) {
        if matches!(
            it.static_property_name().and_then(|n| n.as_str()),
            Some("__proto__" | "prototype" | "constructor")
        ) {
            self.unsafe_found = true;
            return;
        }
        walk::walk_member_expression(self, it);
    }

    fn visit_unary_expression(&mut self, it: &UnaryExpression<'a>) {
        if it.operator == UnaryOperator::Delete {
            self.unsafe_found = true;
            return;
        }
        walk::walk_unary_expression(self, it);
    }

    fn visit_identifier_reference(&mut self, it: &IdentifierReference<'a>) {
        if let Some(r) = it.reference_id.get()
            && !self.sem.scoping().get_reference(r).is_value()
        {
            return;
        }
        let Some(sym) = it
            .reference_id
            .get()
            .and_then(|r| self.sem.scoping().get_reference(r).symbol_id())
        else {
            // Only allow safe primitive/constructor globals (never `eval`,
            // `Function`, `Proxy`, `Reflect`, `Object`, `Set`, `process`, etc.).
            if !matches!(it.name.as_str(), "undefined" | "Array" | "Error" | "RegExp") {
                self.unsafe_found = true;
            }
            return;
        };
        // Reject referencing imports, functions, classes, or module-level
        // non-primitive/non-RegExp objects (such as a fake `{ test() { ... } }`
        // or passing a function declaration as a `.replace` callback). Direct
        // calls to verified same-file helpers and `Prisma.sql` handle their
        // own callee without delegating here.
        if self.ex.p.files[self.file].imports.contains_key(&sym) {
            self.unsafe_found = true;
            return;
        }
        let decl = self.sem.symbol_declaration(sym);
        match decl.kind() {
            AstKind::Function(_) | AstKind::Class(_) => {
                self.unsafe_found = true;
            }
            AstKind::VariableDeclarator(d)
                if self.sem.scoping().symbol_scope_id(sym)
                    == self.sem.scoping().root_scope_id() =>
            {
                let safe_const = !self.sem.scoping().symbol_is_mutated(sym)
                    && self.sem.scoping().symbol_redeclarations(sym).len() <= 1
                    && matches!(&d.id, BindingPattern::BindingIdentifier(_))
                    && d.init.as_ref().is_some_and(|init| {
                        self.is_verified_regexp_expr(init)
                            || matches!(
                                strip_parens(init),
                                Expression::StringLiteral(_)
                                    | Expression::NumericLiteral(_)
                                    | Expression::BooleanLiteral(_)
                            )
                    });
                if !safe_const {
                    self.unsafe_found = true;
                }
            }
            _ => {}
        }
    }

    fn visit_call_expression(&mut self, it: &CallExpression<'a>) {
        if self.unsafe_found {
            return;
        }
        let callee = strip_parens(&it.callee);
        match callee {
            Expression::StaticMemberExpression(m) => {
                let prop = m.property.name.as_str();
                // Builtin methods called inside `rawOutsideTransaction` are only
                // pure when the project has no static or dynamic write/accessor
                // that could replace the method on its prototype or `Prisma`.
                if self.ex.writes.writes(prop) || self.ex.writes.accessor(prop) {
                    self.unsafe_found = true;
                    return;
                }
                if is_unshadowed_global(self.sem, &m.object, "Array") && prop == "isArray" {
                    if it.arguments.len() != 1
                        || matches!(it.arguments[0], Argument::SpreadElement(_))
                    {
                        self.unsafe_found = true;
                        return;
                    }
                    for arg in &it.arguments {
                        self.visit_argument(arg);
                    }
                    return;
                }
                if self.is_verified_prisma_sql_call(it) {
                    if self.ex.writes.writes("strings") || self.ex.writes.accessor("strings") {
                        self.unsafe_found = true;
                        return;
                    }
                    for arg in &it.arguments {
                        self.visit_argument(arg);
                    }
                    return;
                }
                // Audit the receiver first so any nested calls/expressions inside
                // it (e.g. `stripLiteralsAndComments(text).trim()`) are audited
                // and their `visited_helpers` return kinds are recorded.
                self.visit_expression(&m.object);
                if self.unsafe_found {
                    return;
                }
                let has_spread = it
                    .arguments
                    .iter()
                    .any(|a| matches!(a, Argument::SpreadElement(_)));
                if has_spread {
                    self.unsafe_found = true;
                    return;
                }
                for arg in &it.arguments {
                    self.visit_argument(arg);
                    if self.unsafe_found {
                        return;
                    }
                }
                // `re.test(str)`: requires a proven RegExp literal/const receiver
                // AND a proven string argument (so `re.test(evilObj)` cannot
                // trigger an arbitrary `toString()`).
                if prop == "test" {
                    let ok = self.is_verified_regexp_expr(&m.object)
                        && it.arguments.len() == 1
                        && it.arguments[0]
                            .as_expression()
                            .is_some_and(|a| self.is_verified_string_expr(a));
                    if !ok {
                        self.unsafe_found = true;
                    }
                    return;
                }
                // `arr.join(sep?)`: requires a proven string array (`Prisma.sql(...).strings`
                // or `Array.isArray`-narrowed binding/member) and string-literal separator.
                if prop == "join" {
                    let ok = self.is_verified_string_array_expr(&m.object)
                        && it.arguments.len() <= 1
                        && it.arguments.first().is_none_or(|a| {
                            a.as_expression().is_some_and(|e| {
                                matches!(strip_parens(e), Expression::StringLiteral(_))
                            })
                        });
                    if !ok {
                        self.unsafe_found = true;
                    }
                    return;
                }
                // String methods require a proven string receiver and strictly
                // non-callback arguments.
                if self.is_verified_string_expr(&m.object) {
                    let ok = match prop {
                        "trim" | "toLowerCase" | "toUpperCase" => it.arguments.is_empty(),
                        "replace" => {
                            it.arguments.len() == 2
                                && it.arguments[0].as_expression().is_some_and(|p| {
                                    self.is_verified_regexp_expr(p)
                                        || self.is_verified_string_expr(p)
                                })
                                && it.arguments[1]
                                    .as_expression()
                                    .is_some_and(|r| self.is_verified_string_expr(r))
                        }
                        "match" | "split" => {
                            (1..=2).contains(&it.arguments.len())
                                && it.arguments[0].as_expression().is_some_and(|p| {
                                    self.is_verified_regexp_expr(p)
                                        || self.is_verified_string_expr(p)
                                })
                                && it.arguments.get(1).is_none_or(|lim| {
                                    lim.as_expression()
                                        .is_some_and(|e| self.is_pure_numeric_expr(e))
                                })
                        }
                        "indexOf" | "startsWith" | "endsWith" | "includes" => {
                            (1..=2).contains(&it.arguments.len())
                                && it.arguments[0]
                                    .as_expression()
                                    .is_some_and(|s| self.is_verified_string_expr(s))
                                && it.arguments.get(1).is_none_or(|pos| {
                                    pos.as_expression()
                                        .is_some_and(|e| self.is_pure_numeric_expr(e))
                                })
                        }
                        "slice" => {
                            (1..=2).contains(&it.arguments.len())
                                && it.arguments.iter().all(|a| {
                                    a.as_expression()
                                        .is_some_and(|e| self.is_pure_numeric_expr(e))
                                })
                        }
                        "charAt" => {
                            it.arguments.len() == 1
                                && it.arguments[0]
                                    .as_expression()
                                    .is_some_and(|e| self.is_pure_numeric_expr(e))
                        }
                        _ => false,
                    };
                    if !ok {
                        self.unsafe_found = true;
                    }
                    return;
                }
                self.unsafe_found = true;
            }
            Expression::Identifier(id) => {
                let sym = id
                    .reference_id
                    .get()
                    .and_then(|r| self.sem.scoping().get_reference(r).symbol_id());
                let Some(sym) = sym else {
                    self.unsafe_found = true;
                    return;
                };
                if self.sem.scoping().symbol_is_mutated(sym)
                    || self.sem.scoping().symbol_redeclarations(sym).len() > 1
                {
                    self.unsafe_found = true;
                    return;
                }
                let AstKind::Function(f) = self.sem.symbol_declaration(sym).kind() else {
                    self.unsafe_found = true;
                    return;
                };
                if f.r#async || f.generator || f.params.rest.is_some() {
                    self.unsafe_found = true;
                    return;
                }
                let Some(body) = &f.body else {
                    self.unsafe_found = true;
                    return;
                };
                // Audit arguments first and capture their proven kinds.
                let mut arg_kinds = Vec::with_capacity(it.arguments.len());
                let mut arg_arrays = Vec::with_capacity(it.arguments.len());
                for arg in &it.arguments {
                    let Some(e) = arg.as_expression() else {
                        self.unsafe_found = true;
                        return;
                    };
                    let kind = self.eval_and_audit_expr(e);
                    if self.unsafe_found {
                        return;
                    }
                    arg_kinds.push(kind);
                    arg_arrays.push(self.is_verified_string_array_expr(e));
                }
                if self.active_helpers.contains(&sym) || self.depth >= 4 {
                    self.unsafe_found = true;
                    return;
                }
                // Bind formal parameters whose call-site argument is proven
                // string or string-array, audit the body, and record its return kind.
                let mut added_strings = Vec::new();
                let mut added_arrays = Vec::new();
                for (idx, param) in f.params.items.iter().enumerate() {
                    if param.initializer.is_some() {
                        self.unsafe_found = true;
                        return;
                    }
                    let Some(p_sym) = param
                        .pattern
                        .get_binding_identifier()
                        .and_then(|bid| bid.symbol_id.get())
                    else {
                        self.unsafe_found = true;
                        return;
                    };
                    if arg_kinds.get(idx).copied() == Some(PureKind::String)
                        && self.string_syms.insert(p_sym)
                    {
                        added_strings.push(p_sym);
                    }
                    if arg_arrays.get(idx).copied() == Some(true) && self.array_syms.insert(p_sym) {
                        added_arrays.push(p_sym);
                    }
                }
                let prev_ret = self.return_kind.take();
                self.active_helpers.insert(sym);
                self.depth += 1;
                for s in &body.statements {
                    self.visit_statement(s);
                    if self.unsafe_found {
                        break;
                    }
                }
                self.depth -= 1;
                self.active_helpers.remove(&sym);
                let body_ret = self.return_kind.take().unwrap_or(PureKind::Undefined);
                self.return_kind = prev_ret;
                for s in added_strings {
                    self.string_syms.remove(&s);
                }
                for a in added_arrays {
                    self.array_syms.remove(&a);
                }
                if !self.unsafe_found {
                    self.visited_helpers
                        .entry(sym)
                        .and_modify(|prev| *prev = prev.join(body_ret))
                        .or_insert(body_ret);
                }
            }
            _ => {
                self.unsafe_found = true;
            }
        }
    }
}

/// Whether `als_node` (an expression producing an `AsyncLocalStorage` instance)
/// is used strictly for `.getStore()` or `.run(...)` (never mutated or leaked
/// to `Object.getPrototypeOf(als)` or any other call).
fn is_safe_als_instance_member(sem: &Semantic<'_>, als_node: NodeId) -> bool {
    let nodes = sem.nodes();
    let mut cur = als_node;
    let mut parent = nodes.parent_id(cur);
    while matches!(
        nodes.kind(parent),
        AstKind::ParenthesizedExpression(_)
            | AstKind::TSNonNullExpression(_)
            | AstKind::TSAsExpression(_)
            | AstKind::TSSatisfiesExpression(_)
            | AstKind::ChainExpression(_)
    ) {
        cur = parent;
        parent = nodes.parent_id(cur);
    }
    let span = nodes.kind(cur).span();
    let AstKind::StaticMemberExpression(m) = nodes.kind(parent) else {
        return false;
    };
    if m.object.span() != span
        || !matches!(m.property.name.as_str(), "getStore" | "run")
        || is_member_written_or_deleted(sem, parent)
    {
        return false;
    }
    let call_node = nodes.parent_id(parent);
    matches!(nodes.kind(call_node), AstKind::CallExpression(c) if c.callee.span() == m.span)
}

fn is_safe_node_builtin_name(name: &str) -> bool {
    matches!(
        name,
        "assert"
            | "assert/strict"
            | "buffer"
            | "child_process"
            | "cluster"
            | "constants"
            | "crypto"
            | "dgram"
            | "diagnostics_channel"
            | "dns"
            | "dns/promises"
            | "domain"
            | "events"
            | "fs"
            | "fs/promises"
            | "http"
            | "http2"
            | "https"
            | "net"
            | "os"
            | "path"
            | "path/posix"
            | "path/win32"
            | "perf_hooks"
            | "punycode"
            | "querystring"
            | "readline"
            | "readline/promises"
            | "sqlite"
            | "stream"
            | "stream/consumers"
            | "stream/promises"
            | "stream/web"
            | "string_decoder"
            | "timers"
            | "timers/promises"
            | "tls"
            | "trace_events"
            | "tty"
            | "url"
            | "util"
            | "util/types"
            | "wasi"
            | "zlib"
    )
}

/// Whether reading `.constructor` on `m` is one of the two harmless metadata
/// patterns: `x.constructor.name` or `registerDecorator({ target: x.constructor })`
/// from `class-validator`. Every other `.constructor` read (e.g.
/// `({}).constructor.constructor(...)`) fails closed.
fn is_safe_constructor_read(
    sem: &Semantic<'_>,
    imports: &HashMap<SymbolId, crate::project::Import>,
    m: &MemberExpression<'_>,
) -> bool {
    if !matches!(m, MemberExpression::StaticMemberExpression(_)) {
        return false;
    }
    let Some(nid) = find_node_by_span(sem, m.span()) else {
        return false;
    };
    let nodes = sem.nodes();
    let parent = nodes.parent_id(nid);
    match nodes.kind(parent) {
        AstKind::StaticMemberExpression(outer)
            if outer.object.span() == m.span()
                && outer.property.name == "name"
                && !is_member_written_or_deleted(sem, parent) =>
        {
            true
        }
        AstKind::ObjectProperty(prop)
            if prop.value.span() == m.span()
                && prop
                    .key
                    .static_name()
                    .is_some_and(|n| n.as_str() == Some("target")) =>
        {
            let obj_id = nodes.parent_id(parent);
            let call_id = nodes.parent_id(obj_id);
            let AstKind::CallExpression(call) = nodes.kind(call_id) else {
                return false;
            };
            let Expression::Identifier(callee_id) = strip_parens(&call.callee) else {
                return false;
            };
            callee_id
                .reference_id
                .get()
                .and_then(|r| sem.scoping().get_reference(r).symbol_id())
                .and_then(|sym| imports.get(&sym))
                .is_some_and(|imp| {
                    imp.specifier == "class-validator"
                        && matches!(
                            &imp.name,
                            crate::project::ImportName::Named(n) if n == "registerDecorator"
                        )
                })
        }
        _ => false,
    }
}

/// Whether `e` is a literal, primitive, or global builtin on which a computed
/// property lookup (`(/x/ as any)['__pro' + 'to__']`, `RegExp[k]`, `({})[k]`)
/// could reach prototype or constructor objects.
fn is_computed_key_blocked_receiver(sem: &Semantic<'_>, e: &Expression<'_>) -> bool {
    match strip_parens(e) {
        Expression::RegExpLiteral(_)
        | Expression::StringLiteral(_)
        | Expression::TemplateLiteral(_)
        | Expression::NumericLiteral(_)
        | Expression::BooleanLiteral(_)
        | Expression::NullLiteral(_)
        | Expression::BigIntLiteral(_)
        | Expression::ObjectExpression(_)
        | Expression::ArrayExpression(_)
        | Expression::ArrowFunctionExpression(_)
        | Expression::FunctionExpression(_) => true,
        Expression::Identifier(id) => {
            let is_global = id
                .reference_id
                .get()
                .and_then(|r| sem.scoping().get_reference(r).symbol_id())
                .is_none_or(|sym| sem.scoping().symbol_flags(sym).is_ambient());
            is_global
                && matches!(
                    id.name.as_str(),
                    "Object"
                        | "Array"
                        | "String"
                        | "RegExp"
                        | "Number"
                        | "Boolean"
                        | "Symbol"
                        | "BigInt"
                        | "Set"
                        | "Map"
                        | "WeakMap"
                        | "WeakSet"
                        | "Promise"
                        | "Function"
                        | "Reflect"
                        | "Proxy"
                        | "Error"
                        | "Date"
                        | "JSON"
                        | "Math"
                        | "Intl"
                        | "process"
                        | "module"
                        | "require"
                        | "globalThis"
                        | "global"
                        | "window"
                        | "self"
                )
        }
        _ => false,
    }
}

fn is_direct_resolve_call_on(sem: &Semantic<'_>, call_node: NodeId) -> bool {
    let nodes = sem.nodes();
    let mut cur = call_node;
    loop {
        let par = nodes.parent_id(cur);
        if par == cur {
            return false;
        }
        match nodes.kind(par) {
            AstKind::ParenthesizedExpression(_)
            | AstKind::TSAsExpression(_)
            | AstKind::TSSatisfiesExpression(_)
            | AstKind::TSNonNullExpression(_)
            | AstKind::TSTypeAssertion(_) => cur = par,
            AstKind::StaticMemberExpression(m)
                if m.object.span() == nodes.kind(cur).span() && m.property.name == "resolve" =>
            {
                let mut mcur = par;
                loop {
                    let mpar = nodes.parent_id(mcur);
                    if mpar == mcur {
                        return false;
                    }
                    match nodes.kind(mpar) {
                        AstKind::ParenthesizedExpression(_)
                        | AstKind::TSAsExpression(_)
                        | AstKind::TSSatisfiesExpression(_)
                        | AstKind::TSNonNullExpression(_)
                        | AstKind::TSTypeAssertion(_) => mcur = mpar,
                        AstKind::CallExpression(c) => {
                            return c.callee.span() == nodes.kind(mcur).span();
                        }
                        _ => return false,
                    }
                }
            }
            _ => return false,
        }
    }
}

/// Whether `sym` (an imported `createRequire` binding from `node:module` /
/// `module`) is used exclusively for `.resolve(...)` path lookup — either
/// directly (`createRequire(...).resolve(...)`) or returned from a non-exported,
/// unmutated same-file helper function whose every reference is a direct
/// `helper(...).resolve(...)` call.
fn is_resolve_only_create_require_binding(
    source: &crate::project::SourceFile<'_>,
    sym: SymbolId,
    allowed_spans: &mut HashSet<Span>,
) -> bool {
    let sem = &source.semantic;
    let nodes = sem.nodes();
    let scoping = sem.scoping();
    let mut local_spans = Vec::new();
    for r in scoping.get_resolved_references(sym) {
        if r.is_write() {
            return false;
        }
        if !r.is_value() {
            continue;
        }
        let nid = r.node_id();
        let mut cur = nid;
        let call_node = loop {
            let par = nodes.parent_id(cur);
            if par == cur {
                return false;
            }
            match nodes.kind(par) {
                AstKind::ParenthesizedExpression(_)
                | AstKind::TSAsExpression(_)
                | AstKind::TSSatisfiesExpression(_)
                | AstKind::TSNonNullExpression(_)
                | AstKind::TSTypeAssertion(_) => cur = par,
                AstKind::CallExpression(c) if c.callee.span() == nodes.kind(cur).span() => {
                    break par;
                }
                _ => return false,
            }
        };
        if is_direct_resolve_call_on(sem, call_node) {
            local_spans.push(nodes.kind(nid).span());
            continue;
        }
        // Check `return cond ? other : createRequire(...)` (or `return createRequire(...)`)
        // inside a non-exported, unmutated same-file `FunctionDeclaration` whose
        // every value reference is a direct `fn(...).resolve(...)` call.
        let mut up = call_node;
        let ret_node = loop {
            let par = nodes.parent_id(up);
            if par == up {
                return false;
            }
            match nodes.kind(par) {
                AstKind::ParenthesizedExpression(_)
                | AstKind::TSAsExpression(_)
                | AstKind::TSSatisfiesExpression(_)
                | AstKind::TSNonNullExpression(_)
                | AstKind::TSTypeAssertion(_) => up = par,
                AstKind::ConditionalExpression(cond)
                    if cond.consequent.span() == nodes.kind(up).span()
                        || cond.alternate.span() == nodes.kind(up).span() =>
                {
                    up = par;
                }
                AstKind::ReturnStatement(_) => break par,
                _ => return false,
            }
        };
        let Some(fn_sym) = nodes
            .ancestors(ret_node)
            .find_map(|a| match a.kind() {
                AstKind::Function(f) => Some(f.id.as_ref().and_then(|id| id.symbol_id.get())),
                AstKind::ArrowFunctionExpression(_) | AstKind::Class(_) | AstKind::Program(_) => {
                    Some(None)
                }
                _ => None,
            })
            .flatten()
        else {
            return false;
        };
        if scoping.symbol_is_mutated(fn_sym)
            || scoping.symbol_redeclarations(fn_sym).len() > 1
            || source
                .exports
                .values()
                .any(|e| matches!(e, crate::project::Export::Local(s) if *s == fn_sym))
        {
            return false;
        }
        let mut saw_fn_call = false;
        for fr in scoping.get_resolved_references(fn_sym) {
            if fr.is_write() {
                return false;
            }
            if !fr.is_value() {
                continue;
            }
            let mut fcur = fr.node_id();
            let fcall = loop {
                let fpar = nodes.parent_id(fcur);
                if fpar == fcur {
                    return false;
                }
                match nodes.kind(fpar) {
                    AstKind::ParenthesizedExpression(_)
                    | AstKind::TSAsExpression(_)
                    | AstKind::TSSatisfiesExpression(_)
                    | AstKind::TSNonNullExpression(_)
                    | AstKind::TSTypeAssertion(_) => fcur = fpar,
                    AstKind::CallExpression(c) if c.callee.span() == nodes.kind(fcur).span() => {
                        break fpar;
                    }
                    _ => return false,
                }
            };
            if !is_direct_resolve_call_on(sem, fcall) {
                return false;
            }
            saw_fn_call = true;
        }
        if !saw_fn_call {
            return false;
        }
        local_spans.push(nodes.kind(nid).span());
    }
    if local_spans.is_empty() {
        return false;
    }
    allowed_spans.extend(local_spans);
    true
}

struct RuntimeDynamicLoadAudit<'s> {
    sem: &'s Semantic<'s>,
    imports: &'s HashMap<SymbolId, crate::project::Import>,
    symbol_tampered: bool,
    allowed_create_require_spans: HashSet<Span>,
    unsafe_found: bool,
}

impl RuntimeDynamicLoadAudit<'_> {
    fn is_safe_dynamic_specifier_str(v: &str) -> bool {
        if let Some(rest) = v.strip_prefix("node:") {
            return is_safe_node_builtin_name(rest);
        }
        !v.contains("async_hooks")
            && !v.contains("prisma")
            && !v.starts_with("@nestjs/core")
            && !v.contains("nestjs-discovery")
            && !v.contains("nestjs-plus/discovery")
            && !matches!(
                v,
                "module"
                    | "process"
                    | "vm"
                    | "inspector"
                    | "inspector/promises"
                    | "v8"
                    | "repl"
                    | "worker_threads"
                    | "test"
            )
    }

    fn is_safe_dynamic_specifier(e: &Expression<'_>) -> bool {
        match strip_parens(e) {
            Expression::StringLiteral(s) => s
                .value
                .as_str()
                .is_some_and(Self::is_safe_dynamic_specifier_str),
            _ => false,
        }
    }

    fn is_dangerous_loader_prop(name: &str) -> bool {
        matches!(
            name,
            "getBuiltinModule"
                | "createRequire"
                | "mainModule"
                | "_load"
                | "_linkedBinding"
                | "dlopen"
        )
    }

    fn is_safe_process_prop(name: &str) -> bool {
        matches!(
            name,
            "env"
                | "cwd"
                | "stdout"
                | "stderr"
                | "stdin"
                | "pid"
                | "ppid"
                | "kill"
                | "exitCode"
                | "argv"
                | "on"
                | "once"
                | "off"
                | "removeListener"
                | "emit"
                | "exit"
                | "abort"
                | "execPath"
                | "memoryUsage"
                | "cpuUsage"
                | "resourceUsage"
                | "listenerCount"
                | "getActiveResourcesInfo"
                | "hrtime"
                | "uptime"
                | "version"
                | "versions"
                | "platform"
                | "arch"
                | "nextTick"
                | "title"
                | "umask"
                | "chdir"
                | "setMaxListeners"
        )
    }

    fn is_sensitive_global_prop(name: &str) -> bool {
        matches!(
            name,
            "process"
                | "module"
                | "require"
                | "Reflect"
                | "Object"
                | "Proxy"
                | "Function"
                | "eval"
                | "Set"
                | "RegExp"
                | "AsyncLocalStorage"
                | "PrismaClient"
                | "globalThis"
                | "global"
                | "window"
                | "self"
                | "Symbol"
                | "structuredClone"
                | "Array"
                | "Buffer"
                | "constructor"
                | "__proto__"
                | "prototype"
                | "Promise"
                | "Map"
                | "WeakMap"
                | "WeakSet"
                | "Error"
                | "TypeError"
                | "JSON"
                | "String"
                | "Number"
                | "Boolean"
                | "BigInt"
                | "Math"
                | "Date"
                | "WebAssembly"
                | "setTimeout"
                | "setInterval"
                | "setImmediate"
                | "queueMicrotask"
        )
    }

    fn is_global_or_ambient_ident(&self, id: &oxc_ast::ast::IdentifierReference<'_>) -> bool {
        let Some(ref_id) = id.reference_id.get() else {
            return true;
        };
        let Some(sym) = self.sem.scoping().get_reference(ref_id).symbol_id() else {
            return true;
        };
        self.sem.scoping().symbol_flags(sym).is_ambient()
    }

    fn unwrap_transparent_parent(&self, mut node: NodeId) -> (NodeId, NodeId) {
        let nodes = self.sem.nodes();
        loop {
            let parent = nodes.parent_id(node);
            if matches!(
                nodes.kind(parent),
                AstKind::ParenthesizedExpression(_)
                    | AstKind::TSAsExpression(_)
                    | AstKind::TSSatisfiesExpression(_)
                    | AstKind::TSNonNullExpression(_)
                    | AstKind::TSTypeAssertion(_)
            ) {
                node = parent;
            } else {
                return (node, parent);
            }
        }
    }

    fn is_local_const_symbol_expr(&self, e: &Expression<'_>) -> bool {
        if self.symbol_tampered {
            return false;
        }
        let Expression::Identifier(id) = strip_parens(e) else {
            return false;
        };
        let Some(sym) = id
            .reference_id
            .get()
            .and_then(|r| self.sem.scoping().get_reference(r).symbol_id())
        else {
            return false;
        };
        if self.sem.scoping().symbol_is_mutated(sym)
            || self.sem.scoping().symbol_redeclarations(sym).len() > 1
        {
            return false;
        }
        let AstKind::VariableDeclarator(d) = self.sem.symbol_declaration(sym).kind() else {
            return false;
        };
        let Some(init) = &d.init else {
            return false;
        };
        let Expression::CallExpression(c) = strip_parens(init) else {
            return false;
        };
        match strip_parens(&c.callee) {
            Expression::Identifier(_) => is_unshadowed_global(self.sem, &c.callee, "Symbol"),
            Expression::StaticMemberExpression(m) => {
                m.property.name == "for" && is_unshadowed_global(self.sem, &m.object, "Symbol")
            }
            _ => false,
        }
    }

    fn is_safe_process_use(&self, nid: NodeId) -> bool {
        let nodes = self.sem.nodes();
        let (cur, parent) = self.unwrap_transparent_parent(nid);
        let cur_span = nodes.kind(cur).span();
        match nodes.kind(parent) {
            AstKind::UnaryExpression(u) => u.operator == UnaryOperator::Typeof,
            AstKind::StaticMemberExpression(m) => {
                m.object.span() == cur_span
                    && Self::is_safe_process_prop(m.property.name.as_str())
                    && (m.property.name == "exitCode"
                        || !is_member_written_or_deleted(self.sem, parent))
            }
            _ => false,
        }
    }

    fn is_safe_module_use(&self, nid: NodeId) -> bool {
        let nodes = self.sem.nodes();
        let (cur, parent) = self.unwrap_transparent_parent(nid);
        let cur_span = nodes.kind(cur).span();
        match nodes.kind(parent) {
            AstKind::UnaryExpression(u) => u.operator == UnaryOperator::Typeof,
            AstKind::StaticMemberExpression(m) => {
                m.object.span() == cur_span && m.property.name == "exports"
            }
            _ => false,
        }
    }

    fn is_safe_global_obj_use(&self, nid: NodeId) -> bool {
        let nodes = self.sem.nodes();
        let (cur, parent) = self.unwrap_transparent_parent(nid);
        let cur_span = nodes.kind(cur).span();
        match nodes.kind(parent) {
            AstKind::UnaryExpression(u) => u.operator == UnaryOperator::Typeof,
            AstKind::StaticMemberExpression(m) => {
                m.object.span() == cur_span
                    && !Self::is_sensitive_global_prop(m.property.name.as_str())
            }
            AstKind::VariableDeclarator(vd)
                if vd.init.as_ref().is_some_and(|i| i.span() == cur_span) =>
            {
                let BindingPattern::BindingIdentifier(id) = &vd.id else {
                    return false;
                };
                let Some(sym) = id.symbol_id.get() else {
                    return false;
                };
                if self.sem.scoping().symbol_is_mutated(sym)
                    || self.sem.scoping().symbol_redeclarations(sym).len() > 1
                {
                    return false;
                }
                self.sem.scoping().get_resolved_references(sym).all(|r| {
                    if !r.is_value() {
                        return true;
                    }
                    let (rcur, rpar) = self.unwrap_transparent_parent(r.node_id());
                    let rspan = nodes.kind(rcur).span();
                    match nodes.kind(rpar) {
                        AstKind::StaticMemberExpression(m) => {
                            m.object.span() == rspan
                                && !Self::is_sensitive_global_prop(m.property.name.as_str())
                        }
                        AstKind::ComputedMemberExpression(m) => {
                            m.object.span() == rspan
                                && self.is_local_const_symbol_expr(&m.expression)
                        }
                        _ => false,
                    }
                })
            }
            _ => false,
        }
    }
}

impl<'a> Visit<'a> for RuntimeDynamicLoadAudit<'_> {
    fn visit_with_statement(&mut self, _: &WithStatement<'a>) {
        self.unsafe_found = true;
    }

    fn visit_ts_import_equals_declaration(
        &mut self,
        it: &oxc_ast::ast::TSImportEqualsDeclaration<'a>,
    ) {
        if let oxc_ast::ast::TSModuleReference::ExternalModuleReference(ext) = &it.module_reference
        {
            let safe = ext
                .expression
                .value
                .as_str()
                .is_some_and(Self::is_safe_dynamic_specifier_str);
            if !safe {
                self.unsafe_found = true;
                return;
            }
        }
        walk::walk_ts_import_equals_declaration(self, it);
    }

    fn visit_import_expression(&mut self, it: &oxc_ast::ast::ImportExpression<'a>) {
        if !Self::is_safe_dynamic_specifier(&it.source) {
            self.unsafe_found = true;
            return;
        }
        walk::walk_import_expression(self, it);
    }

    fn visit_member_expression(&mut self, it: &MemberExpression<'a>) {
        if let Some(name) = it.static_property_name().and_then(|n| n.as_str()) {
            if Self::is_dangerous_loader_prop(name) {
                self.unsafe_found = true;
                return;
            }
            if name == "constructor" && !is_safe_constructor_read(self.sem, self.imports, it) {
                self.unsafe_found = true;
                return;
            }
        }
        if let MemberExpression::ComputedMemberExpression(cm) = it
            && is_computed_key_blocked_receiver(self.sem, &cm.object)
            && !(matches!(strip_parens(&cm.object), Expression::ArrayExpression(_))
                && matches!(strip_parens(&cm.expression), Expression::NumericLiteral(_)))
            && !is_safe_object_literal_lookup(self.sem, cm)
        {
            self.unsafe_found = true;
            return;
        }
        walk::walk_member_expression(self, it);
    }

    fn visit_object_pattern(&mut self, it: &ObjectPattern<'a>) {
        for prop in &it.properties {
            if prop.key.static_name().is_some_and(|n| {
                n.as_str()
                    .is_some_and(|s| s == "constructor" || Self::is_dangerous_loader_prop(s))
            }) {
                self.unsafe_found = true;
                return;
            }
        }
        walk::walk_object_pattern(self, it);
    }

    fn visit_identifier_reference(&mut self, it: &oxc_ast::ast::IdentifierReference<'a>) {
        if let Some(ref_id) = it.reference_id.get()
            && !self.sem.scoping().get_reference(ref_id).is_value()
        {
            return;
        }
        if it.name == "createRequire" && !self.allowed_create_require_spans.contains(&it.span) {
            self.unsafe_found = true;
            return;
        }
        let Some(ref_id) = it.reference_id.get() else {
            walk::walk_identifier_reference(self, it);
            return;
        };
        let nid = self.sem.scoping().get_reference(ref_id).node_id();
        if self.is_global_or_ambient_ident(it) {
            match it.name.as_str() {
                "eval" | "Function" => {
                    self.unsafe_found = true;
                    return;
                }
                "require" => {
                    let (cur, parent) = self.unwrap_transparent_parent(nid);
                    let cur_span = self.sem.nodes().kind(cur).span();
                    let is_direct_callee = matches!(
                        self.sem.nodes().kind(parent),
                        AstKind::CallExpression(c) if strip_parens(&c.callee).span() == cur_span
                    );
                    if !is_direct_callee {
                        self.unsafe_found = true;
                        return;
                    }
                }
                "process" if !self.is_safe_process_use(nid) => {
                    self.unsafe_found = true;
                    return;
                }
                "module" if !self.is_safe_module_use(nid) => {
                    self.unsafe_found = true;
                    return;
                }
                "globalThis" | "global" | "window" | "self"
                    if !self.is_safe_global_obj_use(nid) =>
                {
                    self.unsafe_found = true;
                    return;
                }
                _ => {}
            }
        }
        walk::walk_identifier_reference(self, it);
    }

    fn visit_call_expression(&mut self, it: &CallExpression<'a>) {
        let callee = strip_parens(&it.callee);
        let is_global_require = matches!(
            callee,
            Expression::Identifier(id)
                if id.name == "require" && self.is_global_or_ambient_ident(id)
        );
        // `module.require(...)` / `globalThis.require(...)` always take at least
        // 1 argument; 0-arg `service.require()` methods cannot load a module.
        let is_member_require = matches!(
            callee,
            Expression::StaticMemberExpression(m)
                if m.property.name == "require" && !it.arguments.is_empty()
        );
        if is_global_require || is_member_require {
            let safe_lit = it.arguments.len() == 1
                && it.arguments[0]
                    .as_expression()
                    .is_some_and(Self::is_safe_dynamic_specifier);
            if !safe_lit {
                self.unsafe_found = true;
                return;
            }
        }
        walk::walk_call_expression(self, it);
    }
}

struct AlsThisPropAudit<'s> {
    sem: &'s Semantic<'s>,
    prop_name: &'s str,
    unsafe_found: bool,
}

impl<'a> Visit<'a> for AlsThisPropAudit<'_> {
    fn visit_static_member_expression(&mut self, it: &oxc_ast::ast::StaticMemberExpression<'a>) {
        if matches!(strip_parens(&it.object), Expression::ThisExpression(_))
            && it.property.name == self.prop_name
        {
            let ok = find_node_by_span(self.sem, it.span).is_some_and(|nid| {
                !is_member_written_or_deleted(self.sem, nid)
                    && is_safe_als_instance_member(self.sem, nid)
            });
            if !ok {
                self.unsafe_found = true;
                return;
            }
        }
        walk::walk_static_member_expression(self, it);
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

struct SafeAmbientClassRef {
    module_cls: Option<ClassSym>,
    factory_provider: Option<(Span, Vec<Span>)>,
}

/// Checks whether a NestJS `@Module({ providers: [...] })` custom factory
/// provider object `{ provide: APP_GUARD/APP_INTERCEPTOR/APP_FILTER/APP_PIPE,
/// useFactory: (..., p, ...) => new TrackedClass(..., p, ...), inject: [...] }`
/// is strictly inert: every tracked injected class flows exclusively as a direct
/// argument into a matching typed constructor parameter of `TrackedClass` (which
/// is already in `tracked.classes` and audited by `HolderClassAudit`), and the
/// single `new TrackedClass(...)` is returned directly to NestJS DI.
fn verified_nestjs_factory_provider<'p, 'a>(
    ex: &Extractor<'p, 'a>,
    file: FileId,
    provider_obj_node: NodeId,
    tracked: &TrackedHolders<'a>,
) -> Option<(ClassSym, Span, Vec<Span>)> {
    let sem = &ex.p.files[file].semantic;
    let nodes = sem.nodes();
    let AstKind::ObjectExpression(provider_obj) = nodes.kind(provider_obj_node) else {
        return None;
    };
    // Verify enclosing `@Module({ providers: [..., provider_obj, ...] })`.
    let providers_arr_node = nodes.parent_id(provider_obj_node);
    let AstKind::ArrayExpression(providers_arr) = nodes.kind(providers_arr_node) else {
        return None;
    };
    if !providers_arr.elements.iter().any(|el| {
        el.as_expression()
            .is_some_and(|e| e.span() == provider_obj.span)
    }) {
        return None;
    }
    let providers_prop_node = nodes.parent_id(providers_arr_node);
    let AstKind::ObjectProperty(providers_prop) = nodes.kind(providers_prop_node) else {
        return None;
    };
    if providers_prop.value.span() != providers_arr.span
        || !providers_prop.key.is_specific_static_name("providers")
    {
        return None;
    }
    let mod_obj_node = nodes.parent_id(providers_prop_node);
    let AstKind::ObjectExpression(mod_obj) = nodes.kind(mod_obj_node) else {
        return None;
    };
    let call_node = nodes.parent_id(mod_obj_node);
    let AstKind::CallExpression(c) = nodes.kind(call_node) else {
        return None;
    };
    if c.arguments.len() != 1
        || c.arguments[0]
            .as_expression()
            .is_none_or(|e| e.span() != mod_obj.span)
    {
        return None;
    }
    let dec_node = nodes.parent_id(call_node);
    if !matches!(nodes.kind(dec_node), AstKind::Decorator(_))
        || !ex.is_nestjs_common_import(file, &c.callee, "Module")
    {
        return None;
    }
    let cls_node = nodes.parent_id(dec_node);
    let AstKind::Class(mod_cls) = nodes.kind(cls_node) else {
        return None;
    };
    let mod_sym = mod_cls.id.as_ref()?.symbol_id.get()?;

    // Extract strictly `provide`, `useFactory`, `inject` (no spreads/computed/duplicates).
    let mut provide_expr: Option<&'a Expression<'a>> = None;
    let mut factory_expr: Option<&'a Expression<'a>> = None;
    let mut inject_arr: Option<&'a oxc_ast::ast::ArrayExpression<'a>> = None;
    for prop in &provider_obj.properties {
        let ObjectPropertyKind::ObjectProperty(p) = prop else {
            return None;
        };
        if !matches!(
            &p.key,
            oxc_ast::ast::PropertyKey::StaticIdentifier(_)
                | oxc_ast::ast::PropertyKey::StringLiteral(_)
        ) {
            return None;
        }
        let key = p.key.static_name()?;
        match key.as_str() {
            Some("provide") if provide_expr.is_none() => provide_expr = Some(&p.value),
            Some("useFactory") if factory_expr.is_none() => factory_expr = Some(&p.value),
            Some("inject") if inject_arr.is_none() => {
                let Expression::ArrayExpression(arr) = strip_parens(&p.value) else {
                    return None;
                };
                inject_arr = Some(arr);
            }
            _ => return None,
        }
    }
    let provide_expr = provide_expr?;
    let factory_expr = factory_expr?;
    let inject_arr = inject_arr?;

    // `provide` must be a NestJS global enhancer token (`APP_GUARD`, `APP_INTERCEPTOR`,
    // `APP_FILTER`, `APP_PIPE`) imported from `@nestjs/core` (cannot be injected via
    // `@Inject(...)` by another class).
    let provide_ok = ["APP_GUARD", "APP_INTERCEPTOR", "APP_FILTER", "APP_PIPE"]
        .iter()
        .any(|tok| ex.is_nestjs_core_import(file, provide_expr, tok));
    if !provide_ok {
        return None;
    }

    // `inject` must have no spreads or elisions.
    if inject_arr
        .elements
        .iter()
        .any(|el| el.as_expression().is_none())
    {
        return None;
    }

    // `useFactory` must be an inline non-async, non-generator arrow or function
    // returning strictly `new TrackedClass(...)`.
    let (params, ret_expr): (&oxc_ast::ast::FormalParameters<'a>, &'a Expression<'a>) =
        match strip_parens(factory_expr) {
            Expression::ArrowFunctionExpression(arrow) => {
                if arrow.r#async || arrow.params.rest.is_some() {
                    return None;
                }
                let ret = if let Some(e) = arrow.body.as_expression() {
                    e
                } else if let oxc_ast::ast::ArrowFunctionBody::FunctionBody(b) = &arrow.body {
                    match b.statements.as_slice() {
                        [Statement::ReturnStatement(r)] => r.argument.as_ref()?,
                        _ => return None,
                    }
                } else {
                    return None;
                };
                (&arrow.params, ret)
            }
            Expression::FunctionExpression(f) => {
                if f.r#async || f.generator || f.params.rest.is_some() {
                    return None;
                }
                let body = f.body.as_ref()?;
                let ret = match body.statements.as_slice() {
                    [Statement::ReturnStatement(r)] => r.argument.as_ref()?,
                    _ => return None,
                };
                (&f.params, ret)
            }
            _ => return None,
        };
    if params.items.iter().any(|p| p.initializer.is_some()) {
        return None;
    }

    let Expression::NewExpression(new_expr) = strip_parens(ret_expr) else {
        return None;
    };
    if new_expr
        .arguments
        .iter()
        .any(|a| matches!(a, Argument::SpreadElement(_)))
    {
        return None;
    }
    let Expression::Identifier(target_id) = strip_parens(&new_expr.callee) else {
        return None;
    };
    let target_cls = ex.declaration_through_barrels(file, target_id)?;
    if !tracked.classes.contains(&target_cls) {
        return None;
    }
    let target_cref = *tracked.class_refs.get(&target_cls)?;
    // `target_cls` must declare an explicit constructor without rest params or
    // `arguments` usage so we can match each positional parameter type exactly.
    let ctor = target_cref.class.body.body.iter().find_map(|el| match el {
        ClassElement::MethodDefinition(m)
            if m.kind == oxc_ast::ast::MethodDefinitionKind::Constructor =>
        {
            Some(&m.value)
        }
        _ => None,
    })?;
    if ctor.params.rest.is_some() {
        return None;
    }
    if let Some(ctor_body) = &ctor.body {
        struct ArgumentsCheck {
            found: bool,
        }
        impl<'a> Visit<'a> for ArgumentsCheck {
            fn visit_identifier_reference(&mut self, it: &IdentifierReference<'a>) {
                if it.name == "arguments" {
                    self.found = true;
                }
            }
        }
        let mut arg_chk = ArgumentsCheck { found: false };
        arg_chk.visit_function_body(ctor_body);
        if arg_chk.found {
            return None;
        }
    }

    // Verify every tracked class in `inject` maps to an unmutated `useFactory`
    // parameter whose ONLY references are direct arguments of `new_expr` at
    // constructor parameter positions typed as that exact tracked class.
    let mut allowed_arg_spans: Vec<Span> = Vec::new();
    for (idx, el) in inject_arr.elements.iter().enumerate() {
        let inj_expr = el.as_expression()?;
        let Some(inj_cls) = (match strip_parens(inj_expr) {
            Expression::Identifier(id) => ex
                .declaration_through_barrels(file, id)
                .filter(|decl| tracked.classes.contains(decl)),
            _ => None,
        }) else {
            continue;
        };
        let param = params.items.get(idx)?;
        let param_sym = param.pattern.get_binding_identifier()?.symbol_id.get()?;
        if sem.scoping().symbol_is_mutated(param_sym) {
            return None;
        }
        for r in sem.scoping().get_resolved_references(param_sym) {
            if !r.is_value() {
                continue;
            }
            let r_span = nodes.kind(r.node_id()).span();
            let mut matched_arg_idx: Option<usize> = None;
            for (arg_idx, arg) in new_expr.arguments.iter().enumerate() {
                if let Some(arg_expr) = arg.as_expression()
                    && strip_parens(arg_expr).span() == r_span
                {
                    matched_arg_idx = Some(arg_idx);
                    break;
                }
            }
            let arg_idx = matched_arg_idx?;
            let ctor_param = ctor.params.items.get(arg_idx)?;
            let ctor_param_cls = ex.field_matches_tracked(
                target_cls.0,
                ctor_param.type_annotation.as_deref(),
                &ctor_param.decorators,
                &tracked.classes,
            )?;
            if ctor_param_cls != Some(inj_cls) {
                return None;
            }
            allowed_arg_spans.push(r_span);
        }
    }

    Some(((file, mod_sym), new_expr.span, allowed_arg_spans))
}

/// Returns `true` iff the class referenced by `id_node` in `file` (or any
/// ancestor in its `extends` chain) declares a `static get name()`,
/// `static set name()`, `static accessor name`, or has an unresolved ancestor.
fn class_has_static_accessor_name<'p, 'a>(
    ex: &Extractor<'p, 'a>,
    file: FileId,
    id_node: NodeId,
) -> bool {
    let AstKind::IdentifierReference(id) = ex.p.files[file].semantic.nodes().kind(id_node) else {
        return true;
    };
    let Some((df, ds)) = ex.declaration_through_barrels(file, id) else {
        return true;
    };
    let AstKind::Class(c) = ex.p.files[df].semantic.symbol_declaration(ds).kind() else {
        return true;
    };
    let mut cur = ClassRef { file: df, class: c };
    let mut seen = HashSet::new();
    while seen.insert(cur.key()) {
        for elem in &cur.class.body.body {
            match elem {
                ClassElement::MethodDefinition(m)
                    if m.r#static
                        && matches!(
                            m.kind,
                            MethodDefinitionKind::Get | MethodDefinitionKind::Set
                        )
                        && m.key
                            .static_name()
                            .and_then(|n| n.as_str().map(|s| s == "name"))
                            .unwrap_or(true) =>
                {
                    return true;
                }
                ClassElement::AccessorProperty(a)
                    if a.r#static
                        && a.key
                            .static_name()
                            .and_then(|n| n.as_str().map(|s| s == "name"))
                            .unwrap_or(true) =>
                {
                    return true;
                }
                _ => {}
            }
        }
        if cur.class.heritage.is_some() {
            let Some(parent) = ex.resolve_static_super_class(cur) else {
                return true;
            };
            cur = parent;
        } else {
            break;
        }
    }
    false
}

/// Checks whether a runtime value reference `node` to a tracked class symbol is
/// in an inert position:
/// - direct element of `providers`/`exports` (and `controllers` for transitive
///   holders) array literal in `@Module({ ... })` imported from `@nestjs/common`
///   (returns `module_cls: Some(mod_class_sym)` so the module class itself is audited),
/// - direct element of `inject: [...]` inside a verified `@Module` global enhancer
///   `useFactory` provider (`provide: APP_GUARD/APP_INTERCEPTOR/APP_FILTER/APP_PIPE`),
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
    tracked: &TrackedHolders<'a>,
) -> Option<SafeAmbientClassRef> {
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
        .then_some(SafeAmbientClassRef {
            module_cls: None,
            factory_provider: None,
        });
    }
    // `new Class(...)`
    if new_expr_of_callee_node(sem, node).is_some() {
        return Some(SafeAmbientClassRef {
            module_cls: None,
            factory_provider: None,
        });
    }
    // Unwrap optional parentheses directly around `node`.
    let mut cur = node;
    while matches!(nodes.parent_kind(cur), AstKind::ParenthesizedExpression(_)) {
        cur = nodes.parent_id(cur);
    }
    // Unwrap `forwardRef(() => Mod)` from `@nestjs/common` (circular module imports).
    if let AstKind::ArrowFunctionExpression(arrow) = nodes.parent_kind(cur)
        && arrow
            .body
            .as_expression()
            .is_some_and(|e| e.span() == nodes.kind(cur).span())
        && arrow.params.items.is_empty()
        && arrow.params.rest.is_none()
    {
        let maybe_arrow = nodes.parent_id(cur);
        let maybe_call = nodes.parent_id(maybe_arrow);
        if let AstKind::CallExpression(c) = nodes.kind(maybe_call)
            && c.arguments.len() == 1
            && ex.is_nestjs_common_import(file, &c.callee, "forwardRef")
        {
            cur = maybe_call;
        }
    }
    let cur_span = nodes.kind(cur).span();
    let parent = nodes.parent_id(cur);
    match nodes.kind(parent) {
        // Read-only `Class.name` (e.g. `new Logger(OrdersService.name)`):
        // ECMAScript defines `name` as an own data property on every class
        // constructor, so an unrelated class's instance `get name()` cannot
        // intercept it; only reject if `Class` itself (or an ancestor) defines
        // a `static get/set/accessor name` or a static write targets `name`.
        AstKind::StaticMemberExpression(m)
            if m.object.span() == cur_span
                && m.property.name == "name"
                && !is_member_written_or_deleted(sem, parent)
                && !class_has_static_accessor_name(ex, file, node) =>
        {
            Some(SafeAmbientClassRef {
                module_cls: None,
                factory_provider: None,
            })
        }
        // `class Sub extends TrackedHolder` (for transitive holders only; the
        // primary ambient class may not be subclassed). `Sub` must be a named
        // class already in `tracked.classes` (audited by `HolderClassAudit`).
        AstKind::Class(sub_cls)
            if !is_primary_ambient
                && sub_cls
                    .heritage
                    .as_ref()
                    .is_some_and(|h| h.expression.span() == cur_span) =>
        {
            let sub_sym = sub_cls.id.as_ref()?.symbol_id.get()?;
            tracked
                .classes
                .contains(&(file, sub_sym))
                .then_some(SafeAmbientClassRef {
                    module_cls: None,
                    factory_provider: None,
                })
        }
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
            .then_some(SafeAmbientClassRef {
                module_cls: None,
                factory_provider: None,
            })
        }
        // `@Module({ providers: [..., Class, ...], exports: [..., Class, ...] })`
        // (and `controllers` for transitive holder classes), or
        // `@Module({ providers: [{ provide: APP_*, useFactory: ..., inject: [..., Class, ...] }] })`.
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
            if prop_name.as_ref().and_then(|n| n.as_str()) == Some("inject") {
                let provider_obj_node = nodes.parent_id(prop_node);
                let (mod_cls, new_span, arg_spans) =
                    verified_nestjs_factory_provider(ex, file, provider_obj_node, tracked)?;
                return Some(SafeAmbientClassRef {
                    module_cls: Some(mod_cls),
                    factory_provider: Some((new_span, arg_spans)),
                });
            }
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
            Some(SafeAmbientClassRef {
                module_cls: Some((file, mod_sym)),
                factory_provider: None,
            })
        }
        _ => None,
    }
}

/// Checks that a `@Module` class registering a tracked class is only referenced
/// inside another verified `@nestjs/common` `@Module({ imports/exports: [...] })`
/// (returning `Some(Some(parent_mod))` so the parent module is audited too) or
/// `NestFactory.create(Mod, ...)` imported from `@nestjs/core` (`Some(None)`).
fn is_safe_module_class_ref<'p, 'a>(
    ex: &Extractor<'p, 'a>,
    file: FileId,
    node: NodeId,
) -> Option<Option<ClassSym>> {
    let sem = &ex.p.files[file].semantic;
    let nodes = sem.nodes();
    let mut cur = node;
    while matches!(nodes.parent_kind(cur), AstKind::ParenthesizedExpression(_)) {
        cur = nodes.parent_id(cur);
    }
    // Unwrap `forwardRef(() => Mod)` from `@nestjs/common` (circular module imports).
    if let AstKind::ArrowFunctionExpression(arrow) = nodes.parent_kind(cur)
        && arrow
            .body
            .as_expression()
            .is_some_and(|e| e.span() == nodes.kind(cur).span())
        && arrow.params.items.is_empty()
        && arrow.params.rest.is_none()
    {
        let maybe_arrow = nodes.parent_id(cur);
        let maybe_call = nodes.parent_id(maybe_arrow);
        if let AstKind::CallExpression(c) = nodes.kind(maybe_call)
            && c.arguments.len() == 1
            && ex.is_nestjs_common_import(file, &c.callee, "forwardRef")
        {
            cur = maybe_call;
        }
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
                return None;
            };
            (matches!(
                m.property.name.as_str(),
                "create" | "createApplicationContext"
            ) && ex.is_nestjs_core_import(file, &m.object, "NestFactory"))
            .then_some(None)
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
                return None;
            };
            if prop.value.span() != arr.span {
                return None;
            }
            let prop_name = prop.key.static_name();
            let obj_node = nodes.parent_id(prop_node);
            let AstKind::ObjectExpression(obj) = nodes.kind(obj_node) else {
                return None;
            };
            let call_node = nodes.parent_id(obj_node);
            let AstKind::CallExpression(c) = nodes.kind(call_node) else {
                return None;
            };
            if prop_name.as_ref().and_then(|n| n.as_str()) == Some("include") {
                // `SwaggerModule.createDocument(app, config, { include: [Mod, ...] })`
                let Expression::StaticMemberExpression(m) = strip_parens(&c.callee) else {
                    return None;
                };
                return (m.property.name == "createDocument"
                    && ex.is_pkg_import_matching(file, &m.object, "@nestjs/swagger", |n| {
                        n == "SwaggerModule"
                    }))
                .then_some(None);
            }
            if !matches!(
                prop_name.as_ref().and_then(|n| n.as_str()),
                Some("imports" | "exports")
            ) {
                return None;
            }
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
            let cls_node = nodes.parent_id(dec_node);
            let AstKind::Class(parent_mod) = nodes.kind(cls_node) else {
                return None;
            };
            let parent_sym = parent_mod.id.as_ref()?.symbol_id.get()?;
            Some(Some((file, parent_sym)))
        }
        _ => None,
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

#[derive(Clone, Copy, PartialEq, Eq)]
enum HolderDecPos {
    Class,
    Method,
    Param,
    Prop,
}

/// Returns `true` iff `expr` is strictly side-effect-free (no calls, `new`,
/// assignments, updates, `delete`, `await`, `yield`, or computed member reads)
/// so it is safe as a `const` initializer inside a project decorator factory.
fn is_strictly_pure_decorator_init(expr: &Expression<'_>) -> bool {
    match strip_parens(expr) {
        Expression::BooleanLiteral(_)
        | Expression::NullLiteral(_)
        | Expression::NumericLiteral(_)
        | Expression::BigIntLiteral(_)
        | Expression::StringLiteral(_)
        | Expression::RegExpLiteral(_)
        | Expression::Identifier(_) => true,
        Expression::TemplateLiteral(t) => t.expressions.iter().all(is_strictly_pure_decorator_init),
        Expression::StaticMemberExpression(m) => {
            !is_object_prototype_prop(m.property.name.as_str())
                && m.property.name != "prototype"
                && is_strictly_pure_decorator_init(&m.object)
        }
        Expression::UnaryExpression(u) => {
            u.operator != UnaryOperator::Delete && is_strictly_pure_decorator_init(&u.argument)
        }
        Expression::BinaryExpression(b) => {
            is_strictly_pure_decorator_init(&b.left) && is_strictly_pure_decorator_init(&b.right)
        }
        Expression::LogicalExpression(l) => {
            is_strictly_pure_decorator_init(&l.left) && is_strictly_pure_decorator_init(&l.right)
        }
        Expression::ConditionalExpression(c) => {
            is_strictly_pure_decorator_init(&c.test)
                && is_strictly_pure_decorator_init(&c.consequent)
                && is_strictly_pure_decorator_init(&c.alternate)
        }
        Expression::ArrayExpression(a) => a.elements.iter().all(|el| match el {
            oxc_ast::ast::ArrayExpressionElement::SpreadElement(s) => {
                is_strictly_pure_decorator_init(&s.argument)
            }
            oxc_ast::ast::ArrayExpressionElement::Elision(_) => true,
            other => other
                .as_expression()
                .is_some_and(is_strictly_pure_decorator_init),
        }),
        Expression::ObjectExpression(o) => o.properties.iter().all(|p| match p {
            ObjectPropertyKind::ObjectProperty(prop) => {
                prop.key.static_name().is_some() && is_strictly_pure_decorator_init(&prop.value)
            }
            ObjectPropertyKind::SpreadProperty(sp) => is_strictly_pure_decorator_init(&sp.argument),
            ObjectPropertyKind::MethodProperty(_) => false,
        }),
        _ => false,
    }
}

fn extract_single_return_after_consts<'a>(
    stmts: &'a [Statement<'a>],
) -> Option<&'a Expression<'a>> {
    let (last, init) = stmts.split_last()?;
    for s in init {
        let Statement::VariableDeclaration(vd) = s else {
            return None;
        };
        if vd.kind != VariableDeclarationKind::Const {
            return None;
        }
        for decl in &vd.declarations {
            let init_expr = decl.init.as_ref()?;
            if !is_strictly_pure_decorator_init(init_expr) {
                return None;
            }
        }
    }
    let Statement::ReturnStatement(r) = last else {
        return None;
    };
    r.argument.as_ref()
}

/// Checks whether a computed lookup `{ A: v1, B: v2 }[key]` on a non-empty
/// plain object literal is safe (cannot leak `Object`/`Object.prototype` into a
/// reflection/call/index chain):
/// - `obj` is a non-empty plain `ObjectExpression` with only static non-proto
///   data properties (no spreads, methods, getters, or computed keys);
/// - `cm` is NOT immediately indexed, called, `new`-ed, or destructured; and
/// - EITHER `cm.expression` is proven `.toUpperCase()` (disjoint from every
///   lowercase `Object.prototype` key like `constructor`/`__proto__`),
/// - OR `cm` is assigned to an unmutated local `const` never called/`new`-ed/
///   indexed/destructured/returned,
/// - OR `cm` (optionally `?? lit`) is directly a static property value inside an
///   object literal `{ field: cm }` where `.field` is never called or
///   computed-indexed in this file.
fn is_safe_object_literal_lookup(
    sem: &Semantic<'_>,
    cm: &oxc_ast::ast::ComputedMemberExpression<'_>,
) -> bool {
    let Expression::ObjectExpression(obj) = strip_parens(&cm.object) else {
        return false;
    };
    let is_plain_static_obj = |o: &oxc_ast::ast::ObjectExpression<'_>,
                               allow_spread: bool|
     -> bool {
        if o.properties.is_empty() {
            return false;
        }
        for prop in &o.properties {
            match prop {
                ObjectPropertyKind::ObjectProperty(p) => {
                    let Some(name) = p.key.static_name() else {
                        return false;
                    };
                    if name
                        .as_str()
                        .is_none_or(|s| is_object_prototype_prop(s) || s == "prototype")
                    {
                        return false;
                    }
                }
                ObjectPropertyKind::SpreadProperty(sp) if allow_spread => {
                    let Expression::Identifier(id) = strip_parens(&sp.argument) else {
                        return false;
                    };
                    let ok = id
                        .reference_id
                        .get()
                        .and_then(|r| sem.scoping().get_reference(r).symbol_id())
                        .is_some_and(|sym| {
                            !sem.scoping().symbol_is_mutated(sym)
                                && sem.scoping().symbol_redeclarations(sym).len() <= 1
                                && matches!(
                                    sem.symbol_declaration(sym).kind(),
                                    AstKind::VariableDeclarator(d)
                                        if d.init.as_ref().is_some_and(|i| matches!(strip_parens(i), Expression::ObjectExpression(_)))
                                )
                        });
                    if !ok {
                        return false;
                    }
                }
                _ => return false,
            }
        }
        true
    };
    if !is_plain_static_obj(obj, true) {
        return false;
    }
    // Find the AST node for `cm`.
    let nodes = sem.nodes();
    let Some(cm_nid) = nodes.iter().find_map(|n| {
        matches!(n.kind(), AstKind::ComputedMemberExpression(m) if m.span == cm.span)
            .then(|| n.id())
    }) else {
        return false;
    };
    // Unwrap transparent wrappers (parens, `as`, `!`, `?? null/literal`).
    let mut cur = cm_nid;
    loop {
        let parent = nodes.parent_id(cur);
        if parent == cur {
            break;
        }
        match nodes.kind(parent) {
            AstKind::ParenthesizedExpression(_)
            | AstKind::TSAsExpression(_)
            | AstKind::TSSatisfiesExpression(_)
            | AstKind::TSNonNullExpression(_)
            | AstKind::TSTypeAssertion(_) => cur = parent,
            AstKind::LogicalExpression(l)
                if l.operator == LogicalOperator::Coalesce
                    && l.left.span() == nodes.kind(cur).span()
                    && matches!(
                        strip_parens(&l.right),
                        Expression::NullLiteral(_)
                            | Expression::StringLiteral(_)
                            | Expression::NumericLiteral(_)
                            | Expression::BooleanLiteral(_)
                    ) =>
            {
                cur = parent;
            }
            _ => break,
        }
    }
    let parent = nodes.parent_id(cur);
    let cur_span = nodes.kind(cur).span();
    // Never allow immediate call, `new`, member indexing, or destructuring.
    if matches!(
        nodes.kind(parent),
        AstKind::CallExpression(c) if strip_parens(&c.callee).span() == cur_span
    ) || matches!(
        nodes.kind(parent),
        AstKind::NewExpression(n) if strip_parens(&n.callee).span() == cur_span
    ) || matches!(
        nodes.kind(parent),
        AstKind::StaticMemberExpression(m) if m.object.span() == cur_span
    ) || matches!(
        nodes.kind(parent),
        AstKind::ComputedMemberExpression(m) if m.object.span() == cur_span
    ) {
        return false;
    }
    // Case 1: key is proven `.toUpperCase()` (cannot match `constructor`,
    // `__proto__`, `valueOf`, `toString`, etc.).
    let is_upper_call = |e: &Expression<'_>| -> bool {
        matches!(
            strip_parens(e),
            Expression::CallExpression(c)
                if c.arguments.is_empty()
                    && matches!(
                        strip_parens(&c.callee),
                        Expression::StaticMemberExpression(m) if m.property.name == "toUpperCase"
                    )
        )
    };
    let key_is_upper = is_upper_call(&cm.expression)
        || matches!(
            strip_parens(&cm.expression),
            Expression::Identifier(id) if id.reference_id.get()
                .and_then(|r| sem.scoping().get_reference(r).symbol_id())
                .is_some_and(|sym| {
                    !sem.scoping().symbol_is_mutated(sym)
                        && sem.scoping().symbol_redeclarations(sym).len() <= 1
                        && matches!(
                            sem.symbol_declaration(sym).kind(),
                            AstKind::VariableDeclarator(d)
                                if d.init.as_ref().is_some_and(is_upper_call)
                        )
                })
        );
    if key_is_upper {
        return true;
    }
    // Case 2: assigned to an unmutated local `const` whose references are never
    // called, `new`-ed, indexed, destructured, or returned.
    if let AstKind::VariableDeclarator(vd) = nodes.kind(parent)
        && vd.init.as_ref().is_some_and(|i| i.span() == cur_span)
        && let BindingPattern::BindingIdentifier(id) = &vd.id
        && let Some(sym) = id.symbol_id.get()
        && sem.scoping().symbol_scope_id(sym) != sem.scoping().root_scope_id()
        && !sem.scoping().symbol_is_mutated(sym)
        && sem.scoping().symbol_redeclarations(sym).len() <= 1
    {
        let refs_safe = sem.scoping().get_resolved_references(sym).all(|r| {
            if !r.is_value() {
                return true;
            }
            let mut rc = r.node_id();
            loop {
                let rp = nodes.parent_id(rc);
                if rp == rc {
                    return false;
                }
                if matches!(
                    nodes.kind(rp),
                    AstKind::ParenthesizedExpression(_)
                        | AstKind::TSAsExpression(_)
                        | AstKind::TSSatisfiesExpression(_)
                        | AstKind::TSNonNullExpression(_)
                        | AstKind::TSTypeAssertion(_)
                ) {
                    rc = rp;
                } else {
                    let rspan = nodes.kind(rc).span();
                    return !matches!(
                        nodes.kind(rp),
                        AstKind::CallExpression(c) if strip_parens(&c.callee).span() == rspan
                    ) && !matches!(
                        nodes.kind(rp),
                        AstKind::NewExpression(n) if strip_parens(&n.callee).span() == rspan
                    ) && !matches!(
                        nodes.kind(rp),
                        AstKind::StaticMemberExpression(m) if m.object.span() == rspan
                    ) && !matches!(
                        nodes.kind(rp),
                        AstKind::ComputedMemberExpression(m) if m.object.span() == rspan
                    ) && !matches!(nodes.kind(rp), AstKind::ReturnStatement(_));
                }
            }
        });
        if refs_safe {
            return true;
        }
    }
    // Case 3: direct static property value `{ field: cm }` where `.field` is
    // never called or computed-indexed anywhere in this file.
    if let AstKind::ObjectProperty(op) = nodes.kind(parent)
        && op.value.span() == cur_span
        && let Some(fname) = op.key.static_name()
        && let Some(fname) = fname.as_str()
    {
        let field_invoked_or_indexed = nodes.iter().any(|n| match n.kind() {
            AstKind::StaticMemberExpression(m) if m.property.name == fname => {
                let np = nodes.parent_id(n.id());
                matches!(
                    nodes.kind(np),
                    AstKind::CallExpression(c) if strip_parens(&c.callee).span() == m.span
                ) || matches!(
                    nodes.kind(np),
                    AstKind::NewExpression(ne) if strip_parens(&ne.callee).span() == m.span
                ) || matches!(
                    nodes.kind(np),
                    AstKind::ComputedMemberExpression(cm2) if cm2.object.span() == m.span
                )
            }
            _ => false,
        });
        if !field_invoked_or_indexed {
            return true;
        }
    }
    // Case 4: `return { A: v1, ... }[key]` inside a `private` class method
    // whose calls `this.<m>(...)` are never called/`new`-ed/indexed (and key is
    // not a string-concat/join construction).
    if matches!(nodes.kind(parent), AstKind::ReturnStatement(_))
        && matches!(
            strip_parens(&cm.expression),
            Expression::Identifier(_) | Expression::StaticMemberExpression(_)
        )
    {
        let mut up = parent;
        let mut method_name: Option<String> = None;
        loop {
            let p = nodes.parent_id(up);
            if p == up {
                break;
            }
            if let AstKind::MethodDefinition(md) = nodes.kind(p) {
                if md.accessibility == Some(oxc_ast::ast::TSAccessibility::Private)
                    && let Some(mn) = md.key.static_name()
                    && let Some(mn) = mn.as_str()
                {
                    method_name = Some(mn.to_owned());
                }
                break;
            }
            up = p;
        }
        if let Some(mn) = method_name {
            let mut non_call_ref = false;
            let mut bad_call = false;
            for n in nodes.iter() {
                if let AstKind::StaticMemberExpression(m) = n.kind()
                    && m.property.name.as_str() == mn.as_str()
                {
                    let parent_id = nodes.parent_id(n.id());
                    let is_this_direct_call = matches!(
                        strip_parens(&m.object),
                        Expression::ThisExpression(_)
                    ) && matches!(
                        nodes.kind(parent_id),
                        AstKind::CallExpression(c) if strip_parens(&c.callee).span() == m.span
                    );
                    if !is_this_direct_call {
                        non_call_ref = true;
                        break;
                    }
                    let cp = nodes.parent_id(parent_id);
                    let call_span = nodes.kind(parent_id).span();
                    if matches!(
                        nodes.kind(cp),
                        AstKind::CallExpression(c2) if strip_parens(&c2.callee).span() == call_span
                    ) || matches!(
                        nodes.kind(cp),
                        AstKind::NewExpression(ne) if strip_parens(&ne.callee).span() == call_span
                    ) || matches!(
                        nodes.kind(cp),
                        AstKind::ComputedMemberExpression(cm2) if cm2.object.span() == call_span
                    ) || matches!(
                        nodes.kind(cp),
                        AstKind::StaticMemberExpression(sm2) if sm2.object.span() == call_span
                    ) {
                        bad_call = true;
                        break;
                    }
                    // If bound to a local variable, verify that variable is
                    // never called, `new`-ed, or indexed either.
                    if let AstKind::VariableDeclarator(vd) = nodes.kind(cp)
                        && vd
                            .init
                            .as_ref()
                            .is_some_and(|i| strip_parens(i).span() == call_span)
                        && let BindingPattern::BindingIdentifier(bid) = &vd.id
                        && let Some(vsym) = bid.symbol_id.get()
                    {
                        let var_bad = sem.scoping().get_resolved_references(vsym).any(|r| {
                            if !r.is_value() {
                                return false;
                            }
                            let vp = nodes.parent_id(r.node_id());
                            let vspan = nodes.kind(r.node_id()).span();
                            matches!(
                                nodes.kind(vp),
                                AstKind::CallExpression(c2) if strip_parens(&c2.callee).span() == vspan
                            ) || matches!(
                                nodes.kind(vp),
                                AstKind::NewExpression(ne) if strip_parens(&ne.callee).span() == vspan
                            ) || matches!(
                                nodes.kind(vp),
                                AstKind::ComputedMemberExpression(cm2) if cm2.object.span() == vspan
                            ) || matches!(
                                nodes.kind(vp),
                                AstKind::StaticMemberExpression(sm2) if sm2.object.span() == vspan
                            )
                        });
                        if var_bad {
                            bad_call = true;
                            break;
                        }
                    }
                }
            }
            if !non_call_ref && !bad_call {
                return true;
            }
        }
    }
    false
}

/// Regime 2 (`no_dynamic_writes`) holder class field integrity audit:
/// verifies that no holder field on `this` is written/deleted (except plain
/// constructor `this.f = param` from a matching typed unmutated param), no
/// computed `this[k]` write/delete occurs, no nested `function` captures `this`,
/// and bare `this` is never passed out (allowing `this.<prop>` and
/// `this.constructor.name`).
struct HolderFieldIntegrityAudit<'x, 'p, 'a> {
    ex: &'x Extractor<'p, 'a>,
    file: FileId,
    cls_ref: ClassRef<'a>,
    primary_id: ClassSym,
    fields: &'x HolderFields,
    own_methods: &'x HashSet<String>,
    own_private_methods: &'x HashSet<String>,
    tracked: &'x TrackedHolders<'a>,
    in_constructor: bool,
    ctor_tracked_params: HashMap<SymbolId, Option<(FileId, SymbolId)>>,
    unsafe_found: bool,
}

impl<'a> HolderFieldIntegrityAudit<'_, '_, 'a> {
    /// Resolves `field_name` on `self.cls_ref` to its declared project class
    /// `(file, sym)`, if any.
    fn resolve_project_class_field(&self, field_name: &str) -> Option<ClassSym> {
        let check_ty = |ty: &TSType<'a>| -> Option<ClassSym> {
            let TSType::TSTypeReference(r) = ty else {
                return None;
            };
            let TSTypeName::IdentifierReference(id) = &r.type_name else {
                return None;
            };
            let (df, ds) = self.ex.declaration_through_barrels(self.file, id)?;
            matches!(
                self.ex.p.files[df].semantic.symbol_declaration(ds).kind(),
                AstKind::Class(_)
            )
            .then_some((df, ds))
        };
        for elem in &self.cls_ref.class.body.body {
            match elem {
                ClassElement::PropertyDefinition(p)
                    if p.key.is_specific_static_name(field_name) =>
                {
                    return p
                        .type_annotation
                        .as_deref()
                        .and_then(|t| check_ty(&t.type_annotation));
                }
                ClassElement::MethodDefinition(m)
                    if m.kind == MethodDefinitionKind::Constructor =>
                {
                    for param in &m.value.params.items {
                        if param.has_modifier()
                            && param
                                .pattern
                                .get_binding_identifier()
                                .is_some_and(|id| id.name == field_name)
                        {
                            return param
                                .type_annotation
                                .as_deref()
                                .and_then(|t| check_ty(&t.type_annotation));
                        }
                    }
                }
                _ => {}
            }
        }
        None
    }

    /// Verifies that `this.<field_name>.<method_name>(..., this, ...)` invokes
    /// a concrete method on a resolved non-overridden project class whose body
    /// only reads properties of that parameter or stores it in a collection on
    /// `this` (`this.<col>.set(..., param)` / `.add(param)` / `.push(param)`),
    /// with zero mutations or escapes (e.g. `Object.assign(param, ...)`).
    fn is_safe_self_registration_call(
        &self,
        field_name: &str,
        method_name: &str,
        arg_idx: usize,
    ) -> bool {
        let Some((rc_file, rc_sym)) = self.resolve_project_class_field(field_name) else {
            return false;
        };
        let rsem = &self.ex.p.files[rc_file].semantic;
        if rsem.scoping().symbol_is_mutated(rc_sym)
            || rsem.scoping().symbol_redeclarations(rc_sym).len() > 1
        {
            return false;
        }
        let AstKind::Class(rcls) = rsem.symbol_declaration(rc_sym).kind() else {
            return false;
        };
        if rcls.heritage.is_some() {
            return false;
        }
        let Some(meth) = rcls.body.body.iter().find_map(|el| match el {
            ClassElement::MethodDefinition(m)
                if !m.r#static
                    && m.kind == MethodDefinitionKind::Method
                    && m.key.is_specific_static_name(method_name) =>
            {
                Some(m)
            }
            _ => None,
        }) else {
            return false;
        };
        let Some(param) = meth.value.params.items.get(arg_idx) else {
            return false;
        };
        let Some(pid) = param.pattern.get_binding_identifier() else {
            return false;
        };
        let Some(psym) = pid.symbol_id.get() else {
            return false;
        };
        if rsem.scoping().symbol_is_mutated(psym) {
            return false;
        }
        let rnodes = rsem.nodes();
        for r in rsem.scoping().get_resolved_references(psym) {
            if !r.is_value() {
                continue;
            }
            let nid = r.node_id();
            let mut cur = nid;
            let mut parent = rnodes.parent_id(cur);
            while matches!(
                rnodes.kind(parent),
                AstKind::ParenthesizedExpression(_)
                    | AstKind::TSAsExpression(_)
                    | AstKind::TSSatisfiesExpression(_)
                    | AstKind::TSNonNullExpression(_)
                    | AstKind::TSTypeAssertion(_)
            ) {
                cur = parent;
                parent = rnodes.parent_id(cur);
            }
            let cspan = rnodes.kind(cur).span();
            let ok = match rnodes.kind(parent) {
                // Read-only static property read on `param` (e.g. `handler.origin`).
                AstKind::StaticMemberExpression(m)
                    if m.object.span() == cspan
                        && !is_object_prototype_prop(m.property.name.as_str())
                        && !is_member_written_or_deleted(rsem, parent) =>
                {
                    true
                }
                // `this.<collection>.set(..., param)` / `.add(param)` / `.push(param)`.
                AstKind::CallExpression(call)
                    if call
                        .arguments
                        .iter()
                        .any(|a| a.as_expression().is_some_and(|e| e.span() == cspan)) =>
                {
                    matches!(
                        strip_parens(&call.callee),
                        Expression::StaticMemberExpression(cm)
                            if matches!(cm.property.name.as_str(), "set" | "add" | "push")
                                && matches!(
                                    strip_parens(&cm.object),
                                    Expression::StaticMemberExpression(fm)
                                        if matches!(strip_parens(&fm.object), Expression::ThisExpression(_))
                                )
                    )
                }
                _ => false,
            };
            if !ok {
                return false;
            }
        }
        true
    }
}

impl<'a> Visit<'a> for HolderFieldIntegrityAudit<'_, '_, 'a> {
    fn visit_property_definition(&mut self, it: &oxc_ast::ast::PropertyDefinition<'a>) {
        if self.unsafe_found {
            return;
        }
        if it
            .key
            .static_name()
            .and_then(|n| n.as_str().map(|s| self.fields.contains_key(s)))
            .unwrap_or(false)
            && it.value.is_some()
        {
            // Reject field initializers on holder fields (e.g. `db: DbService = fake`).
            self.unsafe_found = true;
            return;
        }
        walk::walk_property_definition(self, it);
    }

    fn visit_accessor_property(&mut self, it: &oxc_ast::ast::AccessorProperty<'a>) {
        if self.unsafe_found {
            return;
        }
        if it
            .key
            .static_name()
            .and_then(|n| n.as_str().map(|s| self.fields.contains_key(s)))
            .unwrap_or(true)
        {
            self.unsafe_found = true;
            return;
        }
        walk::walk_accessor_property(self, it);
    }

    fn visit_method_definition(&mut self, it: &oxc_ast::ast::MethodDefinition<'a>) {
        if self.unsafe_found {
            return;
        }
        let saved_in_ctor = self.in_constructor;
        let saved_params = std::mem::take(&mut self.ctor_tracked_params);
        if it.kind == MethodDefinitionKind::Constructor {
            self.in_constructor = true;
            let sem = &self.ex.p.files[self.file].semantic;
            for p in &it.value.params.items {
                if let Some(target_cls) = self.ex.field_matches_tracked(
                    self.file,
                    p.type_annotation.as_deref(),
                    &p.decorators,
                    &self.tracked.classes,
                ) && let Some(id) = p.pattern.get_binding_identifier()
                    && let Some(sym) = id.symbol_id.get()
                    && !sem.scoping().symbol_is_mutated(sym)
                {
                    self.ctor_tracked_params.insert(sym, target_cls);
                }
            }
        }
        self.visit_property_key(&it.key);
        if !self.unsafe_found {
            self.visit_formal_parameters(&it.value.params);
        }
        if !self.unsafe_found
            && let Some(body) = &it.value.body
        {
            for stmt in &body.statements {
                self.visit_statement(stmt);
                if self.unsafe_found {
                    break;
                }
            }
        }
        self.in_constructor = saved_in_ctor;
        self.ctor_tracked_params = saved_params;
    }

    fn visit_assignment_expression(&mut self, it: &AssignmentExpression<'a>) {
        if let Some(simple) = it.left.as_simple_assignment_target()
            && let Some(m) = simple_target_member(simple)
            && matches!(strip_parens(m.object()), Expression::ThisExpression(_))
        {
            let Some(prop) = m.static_property_name().and_then(|n| n.as_str()) else {
                self.unsafe_found = true;
                return;
            };
            if let Some(&expected_cls) = self.fields.get(prop) {
                // Only allow `this.f = param` in constructor from a matching
                // unmutated constructor parameter.
                let safe_ctor_init = self.in_constructor
                    && it.operator == oxc_ast::ast::AssignmentOperator::Assign
                    && matches!(
                        strip_parens(&it.right),
                        Expression::Identifier(id) if id.reference_id.get()
                            .and_then(|r| self.ex.p.files[self.file].semantic.scoping().get_reference(r).symbol_id())
                            .and_then(|sym| self.ctor_tracked_params.get(&sym).copied())
                            .is_some_and(|param_cls| param_cls.is_some() && param_cls == expected_cls)
                    );
                if !safe_ctor_init {
                    self.unsafe_found = true;
                    return;
                }
                return;
            }
            // Non-holder static field write on `this` is safe; still visit RHS.
            self.visit_expression(&it.right);
            return;
        }
        walk::walk_assignment_expression(self, it);
    }

    fn visit_update_expression(&mut self, it: &UpdateExpression<'a>) {
        if let Some(m) = simple_target_member(&it.argument)
            && matches!(strip_parens(m.object()), Expression::ThisExpression(_))
        {
            let Some(prop) = m.static_property_name().and_then(|n| n.as_str()) else {
                self.unsafe_found = true;
                return;
            };
            if self.fields.contains_key(prop) {
                self.unsafe_found = true;
                return;
            }
            return;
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

    fn visit_static_member_expression(&mut self, it: &oxc_ast::ast::StaticMemberExpression<'a>) {
        if matches!(strip_parens(&it.object), Expression::ThisExpression(_)) {
            let prop = it.property.name.as_str();
            let sem = &self.ex.p.files[self.file].semantic;
            // Allow `this.constructor.name` read-only (e.g. `new Logger(this.constructor.name)`).
            if prop == "constructor" {
                let is_ctor_name = find_node_by_span(sem, it.span).is_some_and(|nid| {
                    let parent = sem.nodes().parent_id(nid);
                    matches!(
                        sem.nodes().kind(parent),
                        AstKind::StaticMemberExpression(pm)
                            if pm.object.span() == it.span
                                && pm.property.name == "name"
                                && !is_member_written_or_deleted(sem, parent)
                    )
                });
                if !is_ctor_name {
                    self.unsafe_found = true;
                }
                return;
            }
            if is_object_prototype_prop(prop) {
                self.unsafe_found = true;
                return;
            }
            if let Some(&target_cls) = self.fields.get(prop) {
                let Some(nid) = find_node_by_span(sem, it.span) else {
                    self.unsafe_found = true;
                    return;
                };
                if is_member_written_or_deleted(sem, nid) {
                    self.unsafe_found = true;
                    return;
                }
                if target_cls == Some(self.primary_id) {
                    if !is_safe_primary_instance_use_regime2(
                        self.ex,
                        self.file,
                        nid,
                        self.primary_id,
                        self.tracked,
                        None,
                        Some(self.cls_ref),
                        0,
                    ) {
                        self.unsafe_found = true;
                    }
                } else if !is_safe_transitive_holder_use_regime2(
                    self.ex,
                    self.file,
                    nid,
                    target_cls,
                    self.primary_id,
                    self.tracked,
                    Some(self.cls_ref),
                    0,
                ) {
                    self.unsafe_found = true;
                }
                return;
            }
            // Non-holder static member read/call on `this`: safe (does not escape `this`
            // except to `this`'s own/inherited methods).
            let _ = (&self.own_methods, &self.own_private_methods);
            return;
        }
        walk::walk_static_member_expression(self, it);
    }

    fn visit_private_field_expression(&mut self, it: &oxc_ast::ast::PrivateFieldExpression<'a>) {
        if matches!(strip_parens(&it.object), Expression::ThisExpression(_)) {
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

    fn visit_this_expression(&mut self, it: &oxc_ast::ast::ThisExpression) {
        // In Regime 2 (`no_dynamic_writes`), allow passing `this` directly into
        // `this.<projectClassField>.<method>(this)` ONLY when the target method
        // on the resolved project class is verified to only read properties of
        // that parameter or store it in a `this.<col>` collection (zero
        // mutations / `Object.assign` / escapes).
        let sem = &self.ex.p.files[self.file].semantic;
        let nodes = sem.nodes();
        let safe_project_self_reg = nodes
            .iter()
            .find_map(|n| {
                matches!(n.kind(), AstKind::ThisExpression(t) if t.span == it.span).then(|| n.id())
            })
            .is_some_and(|nid| {
                let parent = nodes.parent_id(nid);
                let AstKind::CallExpression(call) = nodes.kind(parent) else {
                    return false;
                };
                let Some(arg_idx) = call.arguments.iter().position(|a| {
                    a.as_expression()
                        .is_some_and(|e| strip_parens(e).span() == it.span)
                }) else {
                    return false;
                };
                if call
                    .arguments
                    .iter()
                    .take(arg_idx)
                    .any(|a| matches!(a, Argument::SpreadElement(_)))
                {
                    return false;
                }
                let Expression::StaticMemberExpression(meth_m) = strip_parens(&call.callee) else {
                    return false;
                };
                let Expression::StaticMemberExpression(field_m) = strip_parens(&meth_m.object)
                else {
                    return false;
                };
                matches!(strip_parens(&field_m.object), Expression::ThisExpression(_))
                    && self.is_safe_self_registration_call(
                        field_m.property.name.as_str(),
                        meth_m.property.name.as_str(),
                        arg_idx,
                    )
            });
        if !safe_project_self_reg {
            self.unsafe_found = true;
        }
    }

    fn visit_function(&mut self, _: &Function<'a>, _: oxc_semantic::ScopeFlags) {
        self.unsafe_found = true;
    }
}

/// Resolves an expression that is a string literal or an unmutated `const`
/// binding (same-file or imported) initialized to a string literal.
fn resolve_const_string_literal<'a>(
    p: &crate::project::Project<'a>,
    file: FileId,
    sem: &Semantic<'a>,
    expr: &Expression<'a>,
    depth: u32,
) -> Option<String> {
    if depth > 4 {
        return None;
    }
    match strip_parens(expr) {
        Expression::StringLiteral(s) => s.value.as_str().map(str::to_owned),
        Expression::Identifier(id) => {
            let sym = id
                .reference_id
                .get()
                .and_then(|r| sem.scoping().get_reference(r).symbol_id())?;
            if sem.scoping().symbol_is_mutated(sym)
                || sem.scoping().symbol_redeclarations(sym).len() > 1
            {
                return None;
            }
            if let Some(imp) = p.files[file].imports.get(&sym) {
                let target_file = p.resolve(file, &imp.specifier)?;
                let export_name = match &imp.name {
                    crate::project::ImportName::Named(n) => n.as_str(),
                    crate::project::ImportName::Default => "default",
                    crate::project::ImportName::Namespace => return None,
                };
                let (exp_file, exp_sym) =
                    resolve_exported_local_symbol(p, target_file, export_name, 0)?;
                let exp_sem = &p.files[exp_file].semantic;
                if exp_sem.scoping().symbol_is_mutated(exp_sym)
                    || exp_sem.scoping().symbol_redeclarations(exp_sym).len() > 1
                {
                    return None;
                }
                let AstKind::VariableDeclarator(d) = exp_sem.symbol_declaration(exp_sym).kind()
                else {
                    return None;
                };
                let init = d.init.as_ref()?;
                return resolve_const_string_literal(p, exp_file, exp_sem, init, depth + 1);
            }
            let AstKind::VariableDeclarator(d) = sem.symbol_declaration(sym).kind() else {
                return None;
            };
            let init = d.init.as_ref()?;
            resolve_const_string_literal(p, file, sem, init, depth + 1)
        }
        _ => None,
    }
}

fn resolve_exported_local_symbol(
    p: &crate::project::Project<'_>,
    file: FileId,
    name: &str,
    depth: u32,
) -> Option<(FileId, SymbolId)> {
    if depth > 6 {
        return None;
    }
    let src = &p.files[file];
    if let Some(exp) = src.exports.get(name) {
        return match exp {
            crate::project::Export::Local(sym) => Some((file, *sym)),
            crate::project::Export::From {
                specifier,
                name: imp_name,
            } => {
                let next = p.resolve(file, specifier)?;
                let next_name = match imp_name {
                    crate::project::ImportName::Named(n) => n.as_str(),
                    crate::project::ImportName::Default => "default",
                    crate::project::ImportName::Namespace => return None,
                };
                resolve_exported_local_symbol(p, next, next_name, depth + 1)
            }
        };
    }
    for star in &src.star_exports {
        if let Some(next) = p.resolve(file, star)
            && let Some(found) = resolve_exported_local_symbol(p, next, name, depth + 1)
        {
            return Some(found);
        }
    }
    None
}

/// Verifies a pure `isPlainObject`-style `Object.getPrototypeOf(x)` check where
/// the result is used ONLY in `===`/`!==` comparisons against `Object.prototype`
/// or `null` (directly or through an unmutated local `const`). Returns the
/// `(Object_ident_spans, Object_prototype_spans)` from those comparisons so they
/// can be exempted without leaking `Object.prototype` anywhere else.
fn collect_safe_is_plain_object_get_proto(
    sem: &Semantic<'_>,
    call_span: Span,
) -> Option<(Vec<Span>, Vec<Span>)> {
    let nodes = sem.nodes();
    let call_nid = nodes.iter().find_map(|n| {
        matches!(n.kind(), AstKind::CallExpression(c) if c.span == call_span).then(|| n.id())
    })?;
    let mut obj_spans = Vec::new();
    let mut proto_spans = Vec::new();
    let check_cmp_use =
        |nid: NodeId, obj_spans: &mut Vec<Span>, proto_spans: &mut Vec<Span>| -> bool {
            let mut cur = nid;
            loop {
                let par = nodes.parent_id(cur);
                if par == cur {
                    return false;
                }
                if matches!(nodes.kind(par), AstKind::ParenthesizedExpression(_)) {
                    cur = par;
                } else {
                    let cur_span = nodes.kind(cur).span();
                    let AstKind::BinaryExpression(b) = nodes.kind(par) else {
                        return false;
                    };
                    if !matches!(
                        b.operator,
                        oxc_ast::ast::BinaryOperator::StrictEquality
                            | oxc_ast::ast::BinaryOperator::StrictInequality
                    ) {
                        return false;
                    }
                    let other = if b.left.span() == cur_span {
                        strip_parens(&b.right)
                    } else if b.right.span() == cur_span {
                        strip_parens(&b.left)
                    } else {
                        return false;
                    };
                    match other {
                        Expression::NullLiteral(_) => return true,
                        Expression::StaticMemberExpression(m)
                            if m.property.name == "prototype"
                                && is_unshadowed_global(sem, &m.object, "Object") =>
                        {
                            obj_spans.push(strip_parens(&m.object).span());
                            proto_spans.push(m.span);
                            return true;
                        }
                        _ => return false,
                    }
                }
            }
        };
    // Direct comparison: `Object.getPrototypeOf(x) === Object.prototype`
    if check_cmp_use(call_nid, &mut obj_spans, &mut proto_spans) {
        return Some((obj_spans, proto_spans));
    }
    // Or `const proto = Object.getPrototypeOf(x);` with all refs strictly compared.
    let mut cur = call_nid;
    while matches!(nodes.parent_kind(cur), AstKind::ParenthesizedExpression(_)) {
        cur = nodes.parent_id(cur);
    }
    let parent = nodes.parent_id(cur);
    let AstKind::VariableDeclarator(vd) = nodes.kind(parent) else {
        return None;
    };
    if !vd
        .init
        .as_ref()
        .is_some_and(|i| i.span() == nodes.kind(cur).span())
    {
        return None;
    }
    if !matches!(
        nodes.parent_kind(parent),
        AstKind::VariableDeclaration(d) if d.kind == VariableDeclarationKind::Const
    ) {
        return None;
    }
    let BindingPattern::BindingIdentifier(id) = &vd.id else {
        return None;
    };
    let sym = id.symbol_id.get()?;
    if sem.scoping().symbol_scope_id(sym) == sem.scoping().root_scope_id()
        || sem.scoping().symbol_is_mutated(sym)
        || sem.scoping().symbol_redeclarations(sym).len() > 1
    {
        return None;
    }
    for r in sem.scoping().get_resolved_references(sym) {
        if !r.is_value() {
            continue;
        }
        if !check_cmp_use(r.node_id(), &mut obj_spans, &mut proto_spans) {
            return None;
        }
    }
    Some((obj_spans, proto_spans))
}

/// Whole-project AST scan checking for any concrete write/delete to `key`,
/// prototype tampering, global `eval`/`Function`/`globalThis`/`window`/`global`/
/// `self`/`Reflect` (outside `proxy_span`) hazards, aliased or mutating `Object`
/// calls, and unsafe `Object.assign`.
struct AmbientMethodWriteAudit<'p, 's, 'a> {
    p: &'p crate::project::Project<'a>,
    file: FileId,
    sem: &'s Semantic<'a>,
    imports: &'s HashMap<SymbolId, crate::project::Import>,
    key: &'s str,
    proxy_span: Option<Span>,
    proxy_helper_spans: &'s [Span],
    allow_benign_builtins: bool,
    allowed_callee_spans: HashSet<Span>,
    allowed_object_spans: HashSet<Span>,
    allowed_proto_spans: HashSet<Span>,
    allowed_reflect_spans: HashSet<Span>,
    allowed_eval_member_spans: HashSet<Span>,
    used_member_eval: bool,
    has_non_method_this: bool,
    class_depth: u32,
    next_fn_is_class_method: bool,
    non_class_fn_depth: u32,
    unsafe_found: bool,
}

impl<'p, 's, 'a> AmbientMethodWriteAudit<'p, 's, 'a> {
    fn in_proxy_or_helper(&self, span: Span) -> bool {
        self.proxy_span
            .is_some_and(|ps| ps.contains_inclusive(span))
            || self
                .proxy_helper_spans
                .iter()
                .any(|hs| hs.contains_inclusive(span))
    }

    fn is_safe_ambient_global_this_use(&self, nid: NodeId) -> bool {
        let nodes = self.sem.nodes();
        let mut cur = nid;
        loop {
            let parent = nodes.parent_id(cur);
            if parent == cur {
                return false;
            }
            if matches!(
                nodes.kind(parent),
                AstKind::ParenthesizedExpression(_)
                    | AstKind::TSAsExpression(_)
                    | AstKind::TSSatisfiesExpression(_)
                    | AstKind::TSNonNullExpression(_)
                    | AstKind::TSTypeAssertion(_)
            ) {
                cur = parent;
            } else {
                let cur_span = nodes.kind(cur).span();
                return match nodes.kind(parent) {
                    AstKind::UnaryExpression(u) => u.operator == UnaryOperator::Typeof,
                    AstKind::StaticMemberExpression(m) => {
                        m.object.span() == cur_span
                            && m.property.name == "fetch"
                            && m.property.name != self.key
                    }
                    _ => false,
                };
            }
        }
    }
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
                        oxc_ast::ast::AssignmentTargetProperty::AssignmentTargetPropertyIdentifier(p) => {
                            if p.binding.name == "Set"
                                && p.binding
                                    .reference_id
                                    .get()
                                    .and_then(|r| self.sem.scoping().get_reference(r).symbol_id())
                                    .is_none()
                            {
                                self.unsafe_found = true;
                            }
                        }
                    }
                }
                if let Some(rest) = &o.rest {
                    self.check_assignment_target(&rest.target);
                }
            }
            AssignmentTarget::AssignmentTargetIdentifier(id) => {
                if id.name == "Set"
                    && id
                        .reference_id
                        .get()
                        .and_then(|r| self.sem.scoping().get_reference(r).symbol_id())
                        .is_none()
                {
                    self.unsafe_found = true;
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

impl<'a> Visit<'a> for AmbientMethodWriteAudit<'_, '_, 'a> {
    fn visit_with_statement(&mut self, _: &WithStatement<'a>) {
        self.unsafe_found = true;
    }

    fn visit_class(&mut self, it: &oxc_ast::ast::Class<'a>) {
        self.class_depth += 1;
        walk::walk_class(self, it);
        self.class_depth -= 1;
    }

    fn visit_method_definition(&mut self, it: &oxc_ast::ast::MethodDefinition<'a>) {
        let saved = self.next_fn_is_class_method;
        self.next_fn_is_class_method = true;
        walk::walk_method_definition(self, it);
        self.next_fn_is_class_method = saved;
    }

    fn visit_function(&mut self, it: &Function<'a>, flags: oxc_semantic::ScopeFlags) {
        let is_class_method = self.next_fn_is_class_method;
        self.next_fn_is_class_method = false;
        if !is_class_method {
            self.non_class_fn_depth += 1;
        }
        walk::walk_function(self, it, flags);
        if !is_class_method {
            self.non_class_fn_depth -= 1;
        }
    }

    fn visit_this_expression(&mut self, _: &oxc_ast::ast::ThisExpression) {
        // Class bodies are always strict mode per ECMAScript spec (`this` can
        // never default to `globalThis`), whereas non-class `function` bodies
        // and top-level scripts could produce `globalThis` in sloppy mode.
        if self.class_depth == 0 || self.non_class_fn_depth > 0 {
            self.has_non_method_this = true;
        }
    }

    fn visit_identifier_reference(&mut self, it: &IdentifierReference<'a>) {
        // Skip type-only references (e.g. `Set<string>`, `RegExp`, `Object`,
        // `Function` in type positions) and shadowed bindings.
        if let Some(r) = it.reference_id.get() {
            let reference = self.sem.scoping().get_reference(r);
            if !reference.is_value() || reference.symbol_id().is_some() {
                return;
            }
        }
        match it.name.as_str() {
            "eval" | "Function" | "window" | "global" | "self" => {
                self.unsafe_found = true;
            }
            "globalThis" => {
                let ok = self.allow_benign_builtins
                    && it.reference_id.get().is_some_and(|r| {
                        let nid = self.sem.scoping().get_reference(r).node_id();
                        self.is_safe_ambient_global_this_use(nid)
                    });
                if !ok {
                    self.unsafe_found = true;
                }
            }
            "Reflect"
                if !self
                    .proxy_span
                    .is_some_and(|ps| ps.contains_inclusive(it.span))
                    && !self.allowed_reflect_spans.contains(&it.span) =>
            {
                self.unsafe_found = true;
            }
            "Object" if !self.allowed_object_spans.contains(&it.span) => {
                self.unsafe_found = true;
            }
            "Set" | "RegExp" => {
                let safe_use = it.reference_id.get().is_some_and(|r| {
                    let node = self.sem.scoping().get_reference(r).node_id();
                    if new_expr_of_callee_node(self.sem, node).is_some() {
                        return true;
                    }
                    if !self.allow_benign_builtins {
                        return false;
                    }
                    let nodes = self.sem.nodes();
                    let mut cur = node;
                    loop {
                        let parent = nodes.parent_id(cur);
                        if parent == cur {
                            return false;
                        }
                        match nodes.kind(parent) {
                            AstKind::ParenthesizedExpression(_) => cur = parent,
                            AstKind::BinaryExpression(b) => {
                                return b.operator == oxc_ast::ast::BinaryOperator::Instanceof
                                    && strip_parens(&b.right).span() == nodes.kind(cur).span();
                            }
                            _ => return false,
                        }
                    }
                });
                if !safe_use {
                    self.unsafe_found = true;
                }
            }
            _ => {}
        }
    }

    fn visit_object_pattern(&mut self, it: &ObjectPattern<'a>) {
        let is_dangerous_destructured = |name: &str| {
            matches!(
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
                    | "call"
                    | "apply"
                    | "bind"
            )
        };
        // Reject destructuring dangerous reflection/metaprogramming helpers.
        for prop in &it.properties {
            let static_name = prop.key.static_name();
            let resolved_const = if static_name.is_none() && self.allow_benign_builtins {
                prop.key
                    .as_expression()
                    .and_then(|e| resolve_const_string_literal(self.p, self.file, self.sem, e, 0))
            } else {
                None
            };
            let name_opt = static_name
                .as_ref()
                .and_then(|n| n.as_str())
                .or(resolved_const.as_deref());
            let Some(name) = name_opt else {
                let safe_sym = self.allow_benign_builtins
                    && prop.key.as_expression().is_some_and(|e| {
                        crate::extract::writes::is_safe_symbol_key_expr(
                            self.p, self.file, self.sem, e, false,
                        )
                    });
                if !safe_sym {
                    self.unsafe_found = true;
                    return;
                }
                continue;
            };
            if is_dangerous_destructured(name) {
                self.unsafe_found = true;
                return;
            }
        }
        walk::walk_object_pattern(self, it);
    }

    fn visit_member_expression(&mut self, it: &MemberExpression<'a>) {
        if let Some(name) = it.static_property_name().and_then(|n| n.as_str()) {
            match name {
                "Function" | "setPrototypeOf" | "defineProperties" | "deleteProperty"
                | "__defineGetter__" | "__defineSetter__" | "__proto__" => {
                    self.unsafe_found = true;
                    return;
                }
                "eval" if !self.allowed_eval_member_spans.contains(&it.span()) => {
                    self.unsafe_found = true;
                    return;
                }
                "defineProperty" if !self.allowed_callee_spans.contains(&it.span()) => {
                    self.unsafe_found = true;
                    return;
                }
                "prototype"
                    if !self
                        .proxy_span
                        .is_some_and(|ps| ps.contains_inclusive(it.span()))
                        && !self.allowed_proto_spans.contains(&it.span()) =>
                {
                    let is_readonly_prisma_proto =
                        matches!(it, MemberExpression::StaticMemberExpression(_))
                            && match strip_parens(it.object()) {
                                Expression::Identifier(id) => {
                                    id.reference_id.get().is_some_and(|r| {
                                        let reference = self.sem.scoping().get_reference(r);
                                        reference.symbol_id().is_some_and(|sym| {
                                            self.imports.get(&sym).is_some_and(|imp| {
                                                matches!(
                                                    &imp.name,
                                                    crate::project::ImportName::Named(n)
                                                        if n == "PrismaClient"
                                                ) && (imp.specifier == "@prisma/client"
                                                    || imp.specifier.contains("prisma/client"))
                                            })
                                        }) && is_safe_readonly_prisma_proto_member(
                                            self.sem,
                                            reference.node_id(),
                                        )
                                    })
                                }
                                _ => false,
                            };
                    if !is_readonly_prisma_proto {
                        // Only allow read-only `Class.prototype` inside `class`'s
                        // own verified constructor proxy or read-only
                        // `PrismaClient.prototype.<method>`.
                        self.unsafe_found = true;
                        return;
                    }
                }
                "constructor" if !is_safe_constructor_read(self.sem, self.imports, it) => {
                    self.unsafe_found = true;
                    return;
                }
                "assign" if !self.allowed_callee_spans.contains(&it.span()) => {
                    self.unsafe_found = true;
                    return;
                }
                "call" | "apply" | "bind"
                    if !self.in_proxy_or_helper(it.span())
                        && !self.allowed_callee_spans.contains(&it.span()) =>
                {
                    self.unsafe_found = true;
                    return;
                }
                _ => {}
            }
        }
        if let MemberExpression::ComputedMemberExpression(cm) = it
            && is_computed_key_blocked_receiver(self.sem, &cm.object)
            && !(matches!(strip_parens(&cm.object), Expression::ArrayExpression(_))
                && matches!(strip_parens(&cm.expression), Expression::NumericLiteral(_)))
            && !is_safe_object_literal_lookup(self.sem, cm)
        {
            self.unsafe_found = true;
            return;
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
        match strip_parens(&it.callee) {
            Expression::Identifier(id) if id.name == "Function" => {
                self.unsafe_found = true;
                return;
            }
            Expression::ComputedMemberExpression(cm) if cm.static_property_name().is_none() => {
                self.unsafe_found = true;
                return;
            }
            _ => {}
        }
        walk::walk_new_expression(self, it);
    }

    fn visit_call_expression(&mut self, it: &CallExpression<'a>) {
        match strip_parens(&it.callee) {
            Expression::Identifier(id) if matches!(id.name.as_str(), "eval" | "Function") => {
                self.unsafe_found = true;
                return;
            }
            Expression::Identifier(id)
                if self.allow_benign_builtins
                    && id.name == "Object"
                    && is_unshadowed_global(self.sem, &it.callee, "Object")
                    && it.arguments.len() == 1
                    && !matches!(it.arguments[0], Argument::SpreadElement(_)) =>
            {
                self.allowed_object_spans.insert(id.span);
            }
            other => {
                if let Some(m) = other.as_member_expression() {
                    let Some(name) = m.static_property_name().and_then(|n| n.as_str()) else {
                        // Reject dynamic computed method calls `fn[m](...)`
                        // (e.g. `Object['defineProperty'](...)` via reflection)
                        // unless `fn` is a proven unmutated `const` plain
                        // dispatch table `{ A: fnA, B: fnB }`.
                        let safe_dispatch = self.allow_benign_builtins
                            && matches!(
                                m,
                                MemberExpression::ComputedMemberExpression(cm)
                                    if is_safe_const_dispatch_table_call(self.p, self.file, self.sem, cm)
                            );
                        if !safe_dispatch {
                            self.unsafe_found = true;
                            return;
                        }
                        walk::walk_call_expression(self, it);
                        return;
                    };
                    match name {
                        "Function" | "setPrototypeOf" | "defineProperties" | "deleteProperty"
                        | "__defineGetter__" | "__defineSetter__" => {
                            self.unsafe_found = true;
                            return;
                        }
                        "eval" => {
                            let safe_member_eval = self.allow_benign_builtins
                                && matches!(m, MemberExpression::StaticMemberExpression(_))
                                && !matches!(
                                    strip_parens(m.object()),
                                    Expression::Identifier(id)
                                        if matches!(
                                            id.name.as_str(),
                                            "globalThis" | "window" | "global" | "self"
                                        )
                                );
                            if safe_member_eval {
                                self.allowed_eval_member_spans.insert(m.span());
                                self.used_member_eval = true;
                            } else {
                                self.unsafe_found = true;
                                return;
                            }
                        }
                        "getPrototypeOf"
                            if self.allow_benign_builtins
                                && matches!(m, MemberExpression::StaticMemberExpression(_))
                                && is_unshadowed_global(self.sem, m.object(), "Object")
                                && it.arguments.len() == 1
                                && !matches!(it.arguments[0], Argument::SpreadElement(_)) =>
                        {
                            if let Some((obj_spans, proto_spans)) =
                                collect_safe_is_plain_object_get_proto(self.sem, it.span)
                            {
                                self.allowed_object_spans
                                    .insert(strip_parens(m.object()).span());
                                self.allowed_object_spans.extend(obj_spans);
                                self.allowed_proto_spans.extend(proto_spans);
                            }
                        }
                        "defineProperty" => {
                            if self.allow_benign_builtins
                                && matches!(m, MemberExpression::StaticMemberExpression(_))
                                && is_unshadowed_global(self.sem, m.object(), "Object")
                                && crate::extract::writes::is_safe_symbol_data_define_property(
                                    self.p, self.file, self.sem, it, false,
                                )
                            {
                                self.allowed_object_spans
                                    .insert(strip_parens(m.object()).span());
                                self.allowed_callee_spans.insert(m.span());
                            } else {
                                self.unsafe_found = true;
                                return;
                            }
                        }
                        "getMetadata" | "hasMetadata" | "getMetadataKeys" | "getOwnMetadata"
                        | "hasOwnMetadata" | "getOwnMetadataKeys"
                            if self.allow_benign_builtins
                                && matches!(m, MemberExpression::StaticMemberExpression(_))
                                && is_unshadowed_global(self.sem, m.object(), "Reflect") =>
                        {
                            self.allowed_reflect_spans
                                .insert(strip_parens(m.object()).span());
                        }
                        "call" | "apply" | "bind" => {
                            if self.in_proxy_or_helper(m.span()) {
                                self.allowed_callee_spans.insert(m.span());
                            } else if matches!(m, MemberExpression::StaticMemberExpression(_)) {
                                let obj = strip_parens(m.object());
                                let ok = match name {
                                    "call" => {
                                        if self.allow_benign_builtins
                                            && let Expression::StaticMemberExpression(meth_m) = obj
                                            && matches!(
                                                meth_m.property.name.as_str(),
                                                "hasOwnProperty" | "toString"
                                            )
                                            && let Expression::StaticMemberExpression(proto_m) =
                                                strip_parens(&meth_m.object)
                                            && proto_m.property.name == "prototype"
                                            && is_unshadowed_global(
                                                self.sem,
                                                &proto_m.object,
                                                "Object",
                                            )
                                        {
                                            self.allowed_object_spans
                                                .insert(strip_parens(&proto_m.object).span());
                                            self.allowed_proto_spans.insert(proto_m.span);
                                            true
                                        } else {
                                            is_readonly_prisma_proto_expr(
                                                self.sem,
                                                self.imports,
                                                obj,
                                            ) || (self.allow_benign_builtins
                                                && self.class_depth > 0
                                                && self.non_class_fn_depth == 0
                                                && matches!(obj, Expression::ThisExpression(_)))
                                        }
                                    }
                                    "apply" => {
                                        self.allow_benign_builtins
                                            && ((self.class_depth > 0
                                                && self.non_class_fn_depth == 0
                                                && matches!(obj, Expression::ThisExpression(_)))
                                                || is_nestjs_middleware_consumer_ident(
                                                    self.sem,
                                                    self.imports,
                                                    obj,
                                                ))
                                    }
                                    "bind" => {
                                        let is_this_method_bind = self.class_depth > 0
                                            && self.non_class_fn_depth == 0
                                            && it.arguments.len() == 1
                                            && it.arguments[0].as_expression().is_some_and(|a| {
                                                matches!(
                                                    strip_parens(a),
                                                    Expression::ThisExpression(_)
                                                )
                                            })
                                            && matches!(
                                                obj,
                                                Expression::StaticMemberExpression(sm)
                                                    if matches!(
                                                        strip_parens(&sm.object),
                                                        Expression::ThisExpression(_)
                                                    ) && !matches!(
                                                        sm.property.name.as_str(),
                                                        "constructor"
                                                            | "prototype"
                                                            | "__proto__"
                                                            | "__defineGetter__"
                                                            | "__defineSetter__"
                                                    )
                                            );
                                        let is_process_stdio_bind = self.allow_benign_builtins
                                            && is_process_stdio_write_expr(
                                                self.sem,
                                                self.imports,
                                                obj,
                                            );
                                        is_this_method_bind || is_process_stdio_bind
                                    }
                                    _ => false,
                                };
                                if ok {
                                    self.allowed_callee_spans.insert(m.span());
                                } else {
                                    self.unsafe_found = true;
                                    return;
                                }
                            } else {
                                self.unsafe_found = true;
                                return;
                            }
                        }
                        "keys" | "values" | "entries" | "fromEntries" | "hasOwn" | "is"
                        | "freeze" | "seal" | "isFrozen" | "isSealed"
                            if matches!(m, MemberExpression::StaticMemberExpression(_))
                                && is_unshadowed_global(self.sem, m.object(), "Object") =>
                        {
                            self.allowed_object_spans
                                .insert(strip_parens(m.object()).span());
                        }
                        "getOwnPropertyNames"
                            if self.allow_benign_builtins
                                && matches!(m, MemberExpression::StaticMemberExpression(_))
                                && is_unshadowed_global(self.sem, m.object(), "Object") =>
                        {
                            self.allowed_object_spans
                                .insert(strip_parens(m.object()).span());
                        }
                        "getOwnPropertyDescriptor"
                            if self.allow_benign_builtins
                                && matches!(m, MemberExpression::StaticMemberExpression(_))
                                && is_unshadowed_global(self.sem, m.object(), "Object")
                                && it.arguments.len() == 2
                                && !it
                                    .arguments
                                    .iter()
                                    .any(|a| matches!(a, Argument::SpreadElement(_)))
                                && it.arguments[1].as_expression().is_some_and(|e| {
                                    crate::extract::writes::is_safe_symbol_key_expr(
                                        self.p, self.file, self.sem, e, false,
                                    )
                                }) =>
                        {
                            self.allowed_object_spans
                                .insert(strip_parens(m.object()).span());
                        }
                        "create"
                            if self.allow_benign_builtins
                                && matches!(m, MemberExpression::StaticMemberExpression(_))
                                && is_unshadowed_global(self.sem, m.object(), "Object")
                                && it.arguments.len() == 1
                                && it.arguments[0].as_expression().is_some_and(|e| {
                                    matches!(strip_parens(e), Expression::NullLiteral(_))
                                }) =>
                        {
                            self.allowed_object_spans
                                .insert(strip_parens(m.object()).span());
                        }
                        "assign" => {
                            if self.allow_benign_builtins
                                && matches!(m, MemberExpression::StaticMemberExpression(_))
                                && is_unshadowed_global(self.sem, m.object(), "Object")
                            {
                                // `no_dynamic_writes` already verified every
                                // `Object.assign` target is `FreshPlain` or writes
                                // only safe non-`key` static properties.
                                self.allowed_object_spans
                                    .insert(strip_parens(m.object()).span());
                                self.allowed_callee_spans.insert(m.span());
                            } else {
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
                                                    || prop
                                                        .key
                                                        .is_specific_static_name("constructor")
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
    factory_new_spans: Option<&HashSet<Span>>,
    factory_arg_spans: Option<&HashSet<Span>>,
) -> bool {
    let source = &ex.p.files[file];
    let sem = &source.semantic;
    let nodes = sem.nodes();
    // 1. Check every `new TrackedClass(...)` expression in this file.
    if let Some(spans) = new_spans {
        for node in nodes.iter() {
            if let AstKind::NewExpression(n) = node.kind()
                && let Some((_, target_cls)) = spans.iter().find(|(s, _)| *s == n.span)
                && !factory_new_spans.is_some_and(|fs| fs.contains(&n.span))
                && !is_safe_ambient_instance_use(
                    ex,
                    file,
                    node.id(),
                    Some(*target_cls),
                    tracked,
                    factory_arg_spans,
                    0,
                )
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
                let mut visited = HashSet::new();
                if let Some(ty) = &d.type_annotation
                    && let Some(target_cls) = ex.type_matches_tracked(
                        file,
                        &ty.type_annotation,
                        &tracked.classes,
                        0,
                        &mut visited,
                    )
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
                if !is_safe_ambient_instance_use(
                    ex,
                    ref_file,
                    ref_node,
                    target_cls,
                    tracked,
                    if ref_file == file {
                        factory_arg_spans
                    } else {
                        None
                    },
                    0,
                ) {
                    return false;
                }
            }
        } else {
            for r in sem.scoping().get_resolved_references(sym) {
                if !r.is_value() {
                    continue;
                }
                if !is_safe_ambient_instance_use(
                    ex,
                    file,
                    r.node_id(),
                    target_cls,
                    tracked,
                    factory_arg_spans,
                    0,
                ) {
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
/// truthiness/nullish checks, a direct argument of a verified `@Module`
/// `useFactory` `new TrackedClass(...)`, or binding to an unmutated `const`
/// whose own references (including cross-file exports) are all safe.
fn is_safe_ambient_instance_use<'p, 'a>(
    ex: &Extractor<'p, 'a>,
    file: FileId,
    node: NodeId,
    target_cls: Option<(FileId, SymbolId)>,
    tracked: &TrackedHolders<'a>,
    factory_arg_spans: Option<&HashSet<Span>>,
    depth: u32,
) -> bool {
    if depth > 4 {
        return false;
    }
    let sem = &ex.p.files[file].semantic;
    let nodes = sem.nodes();
    if factory_arg_spans.is_some_and(|as_| as_.contains(&nodes.kind(node).span())) {
        return true;
    }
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
                    factory_arg_spans,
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
        AstKind::LogicalExpression(l)
            if matches!(l.operator, LogicalOperator::Coalesce | LogicalOperator::Or) =>
        {
            is_safe_ambient_instance_use(
                ex,
                file,
                parent,
                target_cls,
                tracked,
                factory_arg_spans,
                depth + 1,
            )
        }
        // Allow `const db = new DbService();` (including module-level `export
        // const db = new DbService();`) or `const client = TxContext.tx ?? this.db;`
        // ONLY if the binding is `const`, unmutated, and EVERY reference across
        // all importing files is safe.
        AstKind::VariableDeclarator(d)
            if depth <= 2 && d.init.as_ref().is_some_and(|i| i.span() == span) =>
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
                        None,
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
                            None,
                            depth + 1,
                        )
                })
            }
        }
        _ => false,
    }
}

/// Whether `node` (an identifier reference to `PrismaClient`) is strictly a
/// read-only static property access `PrismaClient.prototype.<prop>` (e.g.
/// `const fn = PrismaClient.prototype.$transaction; fn.call(...)`), never
/// mutating/deleting or leaking `PrismaClient.prototype`.
fn is_safe_readonly_prisma_proto_member(sem: &Semantic<'_>, node: NodeId) -> bool {
    let nodes = sem.nodes();
    let id_span = nodes.kind(node).span();
    let proto_node = nodes.parent_id(node);
    let AstKind::StaticMemberExpression(m) = nodes.kind(proto_node) else {
        return false;
    };
    if m.object.span() != id_span
        || m.property.name != "prototype"
        || is_member_written_or_deleted(sem, proto_node)
    {
        return false;
    }
    let prop_node = nodes.parent_id(proto_node);
    let AstKind::StaticMemberExpression(m2) = nodes.kind(prop_node) else {
        return false;
    };
    m2.object.span() == m.span && !is_member_written_or_deleted(sem, prop_node)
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
                        None,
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

/// Returns `true` iff `cm` (`TABLE[key]`) is a dynamic call against a proven
/// unmutated single-declaration `const` plain dispatch object literal whose
/// property values are functions/arrows/non-reflection identifiers (no spreads,
/// no computed keys, no `__proto__`). Calling `TABLE[k](...)` binds `this` to
/// `TABLE` (never to `Object`, `Reflect`, or an ambient client instance).
fn is_safe_const_dispatch_table_call(
    p: &crate::project::Project<'_>,
    file: FileId,
    sem: &Semantic<'_>,
    cm: &oxc_ast::ast::ComputedMemberExpression<'_>,
) -> bool {
    let Expression::Identifier(id) = strip_parens(&cm.object) else {
        return false;
    };
    let Some(sym) = id
        .reference_id
        .get()
        .and_then(|r| sem.scoping().get_reference(r).symbol_id())
    else {
        return false;
    };
    if sem.scoping().symbol_is_mutated(sym) || sem.scoping().symbol_redeclarations(sym).len() > 1 {
        return false;
    }
    let decl_node = sem.symbol_declaration(sym);
    let AstKind::VariableDeclarator(vd) = decl_node.kind() else {
        return false;
    };
    if !matches!(
        sem.nodes().parent_kind(decl_node.id()),
        AstKind::VariableDeclaration(decl) if decl.kind == VariableDeclarationKind::Const
    ) {
        return false;
    }
    let Some(mut init) = vd.init.as_ref().map(strip_parens) else {
        return false;
    };
    if let Expression::CallExpression(c) = init
        && let Expression::StaticMemberExpression(m) = strip_parens(&c.callee)
        && is_unshadowed_global(sem, &m.object, "Object")
        && m.property.name == "freeze"
        && c.arguments.len() == 1
        && let Some(arg) = c.arguments[0].as_expression()
    {
        init = strip_parens(arg);
    }
    let Expression::ObjectExpression(obj) = init else {
        return false;
    };
    if obj.properties.is_empty() {
        return false;
    }
    for prop in &obj.properties {
        let ObjectPropertyKind::ObjectProperty(op) = prop else {
            return false;
        };
        let key_ok = if let Some(name) = op.key.static_name() {
            name.as_str()
                .is_some_and(|s| !is_object_prototype_prop(s) && s != "prototype")
        } else if let Some(ke) = op.key.as_expression() {
            if let Some(s) = resolve_const_string_literal(p, file, sem, ke, 0) {
                !is_object_prototype_prop(&s) && s != "prototype"
            } else if let Expression::StaticMemberExpression(em) = strip_parens(ke)
                && let Expression::Identifier(eid) = strip_parens(&em.object)
                && let Some((ef, es)) = resolve_symbol_through_barrels_static(p, file, eid)
                && let AstKind::TSEnumDeclaration(en) =
                    p.files[ef].semantic.symbol_declaration(es).kind()
            {
                en.body.members.iter().any(|mem| {
                    mem.id
                        .static_name()
                        .as_str()
                        .is_some_and(|n| n == em.property.name.as_str())
                        && matches!(
                            &mem.initializer,
                            Some(Expression::StringLiteral(sl))
                                if sl.value.as_str().is_some_and(|s| !is_object_prototype_prop(s) && s != "prototype")
                        )
                })
            } else {
                false
            }
        } else {
            false
        };
        if !key_ok {
            return false;
        }
        match strip_parens(&op.value) {
            Expression::ArrowFunctionExpression(_) | Expression::FunctionExpression(_) => {}
            Expression::Identifier(vid)
                if !matches!(
                    vid.name.as_str(),
                    "Object"
                        | "Reflect"
                        | "Function"
                        | "eval"
                        | "globalThis"
                        | "window"
                        | "global"
                        | "self"
                ) => {}
            _ => return false,
        }
    }
    true
}

/// Resolves an identifier through project imports/re-exports without `&Extractor`.
fn resolve_symbol_through_barrels_static(
    p: &crate::project::Project<'_>,
    file: FileId,
    id: &IdentifierReference<'_>,
) -> Option<(FileId, SymbolId)> {
    let mut cur_file = file;
    let mut sym = id.reference_id.get().and_then(|r| {
        p.files[cur_file]
            .semantic
            .scoping()
            .get_reference(r)
            .symbol_id()
    })?;
    for _ in 0..16 {
        let Some(imp) = p.files[cur_file].imports.get(&sym) else {
            return Some((cur_file, sym));
        };
        let target = p.resolve(cur_file, &imp.specifier)?;
        let name = match &imp.name {
            crate::project::ImportName::Named(n) => n.as_str(),
            crate::project::ImportName::Default => "default",
            crate::project::ImportName::Namespace => return None,
        };
        let (tf, ts) = resolve_export_static(p, target, name, 0)?;
        cur_file = tf;
        sym = ts;
    }
    None
}

fn resolve_export_static(
    p: &crate::project::Project<'_>,
    file: FileId,
    name: &str,
    depth: u32,
) -> Option<(FileId, SymbolId)> {
    if depth > 16 {
        return None;
    }
    match p.files[file].exports.get(name) {
        Some(crate::project::Export::Local(s)) => Some((file, *s)),
        Some(crate::project::Export::From { specifier, name: n }) => {
            let target = p.resolve(file, specifier)?;
            let next_name = match n {
                crate::project::ImportName::Named(s) => s.as_str(),
                crate::project::ImportName::Default => "default",
                crate::project::ImportName::Namespace => return None,
            };
            resolve_export_static(p, target, next_name, depth + 1)
        }
        None => {
            for star in &p.files[file].star_exports {
                if let Some(target) = p.resolve(file, star)
                    && let Some(hit) = resolve_export_static(p, target, name, depth + 1)
                {
                    return Some(hit);
                }
            }
            None
        }
    }
}

/// Returns `true` iff `ty` is explicitly typed as the primary ambient class,
/// `Pick<Primary, ...>`, `Omit<Primary, ...>`, or (when `include_prisma_client`
/// is true) a Prisma client / transaction client type.
fn is_primary_or_tx_client_type<'p, 'a>(
    ex: &Extractor<'p, 'a>,
    file: FileId,
    ty: &'a TSType<'a>,
    primary_id: ClassSym,
    include_prisma_client: bool,
    depth: u32,
) -> bool {
    if depth > 4 {
        return false;
    }
    match ty {
        TSType::TSParenthesizedType(p) => is_primary_or_tx_client_type(
            ex,
            file,
            &p.type_annotation,
            primary_id,
            include_prisma_client,
            depth + 1,
        ),
        TSType::TSUnionType(u) => {
            let mut saw_client = false;
            for t in &u.types {
                match t {
                    TSType::TSUndefinedKeyword(_) | TSType::TSNullKeyword(_) => {}
                    other => {
                        if !is_primary_or_tx_client_type(
                            ex,
                            file,
                            other,
                            primary_id,
                            include_prisma_client,
                            depth + 1,
                        ) {
                            return false;
                        }
                        saw_client = true;
                    }
                }
            }
            saw_client
        }
        TSType::TSTypeReference(r) => match &r.type_name {
            TSTypeName::IdentifierReference(id) => {
                if ex.declaration_through_barrels(file, id) == Some(primary_id) {
                    return true;
                }
                if matches!(id.name.as_str(), "Pick" | "Omit")
                    && let Some(params) = &r.type_arguments
                    && let Some(first) = params.params.first()
                {
                    return is_primary_or_tx_client_type(
                        ex,
                        file,
                        first,
                        primary_id,
                        include_prisma_client,
                        depth + 1,
                    );
                }
                if let Some((df, ds)) = ex.declaration_through_barrels(file, id) {
                    if let AstKind::TSTypeAliasDeclaration(ta) =
                        ex.p.files[df].semantic.symbol_declaration(ds).kind()
                    {
                        return is_primary_or_tx_client_type(
                            ex,
                            df,
                            &ta.type_annotation,
                            primary_id,
                            include_prisma_client,
                            depth + 1,
                        );
                    }
                    return false;
                }
                if !include_prisma_client {
                    return false;
                }
                // External `@prisma/client` client type import (direct or via local barrel).
                is_prisma_package_export(ex, file, id, "PrismaClient")
            }
            TSTypeName::QualifiedName(q) => {
                if !include_prisma_client {
                    return false;
                }
                // `Prisma.TransactionClient` or `Prisma.DefaultPrismaClient` (direct or via barrel).
                if let TSTypeName::IdentifierReference(id) = &q.left
                    && matches!(
                        q.right.name.as_str(),
                        "TransactionClient" | "DefaultPrismaClient"
                    )
                {
                    return is_prisma_package_export(ex, file, id, "Prisma");
                }
                false
            }
            _ => false,
        },
        _ => false,
    }
}

/// Returns `true` iff `id` in `file` imports `expected` from `@prisma/client`
/// (or a generated `prisma/client` path), directly or through local re-export
/// barrels (`export * from '@prisma/client'` / `export { Prisma } from ...`).
fn is_prisma_package_export<'p, 'a>(
    ex: &Extractor<'p, 'a>,
    file: FileId,
    id: &IdentifierReference<'a>,
    expected: &str,
) -> bool {
    let is_prisma_spec = |s: &str| s == "@prisma/client" || s.contains("prisma/client");
    fn trace_export(
        p: &crate::project::Project<'_>,
        file: FileId,
        name: &str,
        expected: &str,
        depth: u32,
    ) -> bool {
        if depth > 16 {
            return false;
        }
        let is_prisma_spec = |s: &str| s == "@prisma/client" || s.contains("prisma/client");
        match p.files[file].exports.get(name) {
            Some(crate::project::Export::From { specifier, name: n }) => {
                if is_prisma_spec(specifier) {
                    return matches!(n, crate::project::ImportName::Named(s) if s == expected);
                }
                let Some(target) = p.resolve(file, specifier) else {
                    return false;
                };
                let crate::project::ImportName::Named(next) = n else {
                    return false;
                };
                trace_export(p, target, next, expected, depth + 1)
            }
            Some(crate::project::Export::Local(_)) => false,
            None => {
                for star in &p.files[file].star_exports {
                    if is_prisma_spec(star) && name == expected {
                        return true;
                    }
                    if let Some(target) = p.resolve(file, star)
                        && trace_export(p, target, name, expected, depth + 1)
                    {
                        return true;
                    }
                }
                false
            }
        }
    }
    let Some(sym) = ex.symbol_of(file, id) else {
        return false;
    };
    let Some(imp) = ex.p.files[file].imports.get(&sym) else {
        return false;
    };
    let crate::project::ImportName::Named(n) = &imp.name else {
        return false;
    };
    if is_prisma_spec(&imp.specifier) {
        return n == expected;
    }
    let Some(target) = ex.p.resolve(file, &imp.specifier) else {
        return false;
    };
    trace_export(ex.p, target, n, expected, 0)
}

/// Resolves the enclosing `ClassRef` for AST node `nid` in `file`, if any.
fn enclosing_class_ref<'p, 'a>(
    ex: &Extractor<'p, 'a>,
    file: FileId,
    nid: NodeId,
) -> Option<ClassRef<'a>> {
    let nodes = ex.p.files[file].semantic.nodes();
    let mut cur = nid;
    loop {
        if let AstKind::Class(c) = nodes.kind(cur) {
            return Some(ClassRef { file, class: c });
        }
        let parent = nodes.parent_id(cur);
        if parent == cur {
            return None;
        }
        cur = parent;
    }
}

/// Resolves the `FormalParameters` of a project function or class method called
/// by `call` in `file`, returning `(decl_file, params)` if resolved.
fn resolve_project_call_params<'p, 'a>(
    ex: &Extractor<'p, 'a>,
    file: FileId,
    call: &'a CallExpression<'a>,
    enclosing_cls: Option<ClassRef<'a>>,
) -> Option<(FileId, &'a oxc_ast::ast::FormalParameters<'a>)> {
    let resolve_method_on_class = |mut cls: ClassRef<'a>, name: &str| {
        let mut seen = HashSet::new();
        while seen.insert(cls.key()) {
            for el in &cls.class.body.body {
                if let ClassElement::MethodDefinition(m) = el
                    && !m.r#static
                    && m.kind == MethodDefinitionKind::Method
                    && m.key.is_specific_static_name(name)
                {
                    return Some((cls.file, m.value.params.as_ref()));
                }
            }
            cls = ex.resolve_static_super_class(cls)?;
        }
        None
    };
    let resolve_field_class = |mut cls: ClassRef<'a>, field_name: &str| {
        let mut seen = HashSet::new();
        while seen.insert(cls.key()) {
            let check_ty = |f: FileId, ty: &'a TSType<'a>| -> Option<ClassRef<'a>> {
                let TSType::TSTypeReference(r) = ty else {
                    return None;
                };
                let TSTypeName::IdentifierReference(id) = &r.type_name else {
                    return None;
                };
                let (df, ds) = ex.declaration_through_barrels(f, id)?;
                let AstKind::Class(c) = ex.p.files[df].semantic.symbol_declaration(ds).kind()
                else {
                    return None;
                };
                Some(ClassRef { file: df, class: c })
            };
            for el in &cls.class.body.body {
                match el {
                    ClassElement::PropertyDefinition(p)
                        if !p.r#static && p.key.is_specific_static_name(field_name) =>
                    {
                        return p
                            .type_annotation
                            .as_deref()
                            .and_then(|t| check_ty(cls.file, &t.type_annotation));
                    }
                    ClassElement::MethodDefinition(m)
                        if m.kind == MethodDefinitionKind::Constructor =>
                    {
                        for param in &m.value.params.items {
                            if param.has_modifier()
                                && param
                                    .pattern
                                    .get_binding_identifier()
                                    .is_some_and(|id| id.name == field_name)
                            {
                                return param
                                    .type_annotation
                                    .as_deref()
                                    .and_then(|t| check_ty(cls.file, &t.type_annotation));
                            }
                        }
                    }
                    _ => {}
                }
            }
            cls = ex.resolve_static_super_class(cls)?;
        }
        None
    };
    match strip_parens(&call.callee) {
        Expression::Identifier(id) => {
            let (df, ds) = ex.declaration_through_barrels(file, id)?;
            let dsem = &ex.p.files[df].semantic;
            if dsem.scoping().symbol_is_mutated(ds)
                || dsem.scoping().symbol_redeclarations(ds).len() > 1
            {
                return None;
            }
            match dsem.symbol_declaration(ds).kind() {
                AstKind::Function(f) => Some((df, f.params.as_ref())),
                AstKind::VariableDeclarator(vd) => match vd.init.as_ref().map(strip_parens) {
                    Some(Expression::ArrowFunctionExpression(a)) => Some((df, a.params.as_ref())),
                    Some(Expression::FunctionExpression(f)) => Some((df, f.params.as_ref())),
                    _ => None,
                },
                _ => None,
            }
        }
        Expression::StaticMemberExpression(m) => {
            let method_name = m.property.name.as_str();
            match strip_parens(&m.object) {
                Expression::ThisExpression(_) => {
                    resolve_method_on_class(enclosing_cls?, method_name)
                }
                Expression::StaticMemberExpression(fm)
                    if matches!(strip_parens(&fm.object), Expression::ThisExpression(_)) =>
                {
                    let target = resolve_field_class(enclosing_cls?, fm.property.name.as_str())?;
                    resolve_method_on_class(target, method_name)
                }
                Expression::Identifier(cid) => {
                    let (df, ds) = ex.declaration_through_barrels(file, cid)?;
                    let dsem = &ex.p.files[df].semantic;
                    if let AstKind::Class(c) = dsem.symbol_declaration(ds).kind() {
                        for el in &c.body.body {
                            if let ClassElement::MethodDefinition(md) = el
                                && md.r#static
                                && md.kind == MethodDefinitionKind::Method
                                && md.key.is_specific_static_name(method_name)
                            {
                                return Some((df, md.value.params.as_ref()));
                            }
                        }
                    }
                    None
                }
                _ => None,
            }
        }
        _ => None,
    }
}

/// Regime 2 confinement audit for every primary ambient client instance in
/// `file` (`new Primary(...)` and every param/var explicitly typed as
/// `Primary`, `Pick<Primary, ...>`, or `Prisma.TransactionClient`).
fn audit_primary_instances_in_file_regime2<'p, 'a>(
    ex: &Extractor<'p, 'a>,
    file: FileId,
    primary_id: ClassSym,
    tracked: &TrackedHolders<'a>,
    new_spans: Option<&Vec<Span>>,
    factory_new_spans: Option<&HashSet<Span>>,
    factory_arg_spans: Option<&HashSet<Span>>,
) -> bool {
    let source = &ex.p.files[file];
    let sem = &source.semantic;
    let nodes = sem.nodes();
    if let Some(spans) = new_spans {
        for node in nodes.iter() {
            if let AstKind::NewExpression(n) = node.kind()
                && spans.contains(&n.span)
                && !factory_new_spans.is_some_and(|fs| fs.contains(&n.span))
                && !is_safe_primary_instance_use_regime2(
                    ex,
                    file,
                    node.id(),
                    primary_id,
                    tracked,
                    factory_arg_spans,
                    enclosing_class_ref(ex, file, node.id()),
                    0,
                )
            {
                return false;
            }
        }
    }
    let mut typed_syms: Vec<(SymbolId, Option<ClassRef<'a>>)> = Vec::new();
    for node in nodes.iter() {
        match node.kind() {
            AstKind::FormalParameter(p)
                if p.type_annotation.as_deref().is_some_and(|t| {
                    is_primary_or_tx_client_type(
                        ex,
                        file,
                        &t.type_annotation,
                        primary_id,
                        file != primary_id.0,
                        0,
                    )
                }) =>
            {
                let Some(id) = p.pattern.get_binding_identifier() else {
                    return false;
                };
                if let Some(sym) = id.symbol_id.get() {
                    typed_syms.push((sym, enclosing_class_ref(ex, file, node.id())));
                }
            }
            AstKind::VariableDeclarator(d)
                if d.type_annotation.as_deref().is_some_and(|t| {
                    is_primary_or_tx_client_type(
                        ex,
                        file,
                        &t.type_annotation,
                        primary_id,
                        file != primary_id.0,
                        0,
                    )
                }) =>
            {
                let Some(id) = d.id.get_binding_identifier() else {
                    return false;
                };
                if let Some(sym) = id.symbol_id.get() {
                    typed_syms.push((sym, enclosing_class_ref(ex, file, node.id())));
                }
            }
            _ => {}
        }
    }
    for (sym, enc_cls) in typed_syms {
        if sem.scoping().symbol_is_mutated(sym) {
            return false;
        }
        let is_root = sem.scoping().symbol_scope_id(sym) == sem.scoping().root_scope_id();
        if is_root {
            let Some(refs) = ex.module_references(file, sym) else {
                return false;
            };
            for (ref_file, ref_node) in refs {
                if !is_safe_primary_instance_use_regime2(
                    ex,
                    ref_file,
                    ref_node,
                    primary_id,
                    tracked,
                    if ref_file == file {
                        factory_arg_spans
                    } else {
                        None
                    },
                    enclosing_class_ref(ex, ref_file, ref_node),
                    0,
                ) {
                    return false;
                }
            }
        } else {
            for r in sem.scoping().get_resolved_references(sym) {
                if !r.is_value() {
                    continue;
                }
                if !is_safe_primary_instance_use_regime2(
                    ex,
                    file,
                    r.node_id(),
                    primary_id,
                    tracked,
                    factory_arg_spans,
                    enc_cls,
                    0,
                ) {
                    return false;
                }
            }
        }
    }
    true
}

/// Whether an expression producing the primary ambient client (or a
/// `Prisma.TransactionClient` alias) at `(file, node)` is confined so it can
/// never escape into untyped/`any`/`unknown` reflection helpers (like
/// `apply(fn, m, this.db, ...)` or `Object.defineProperty(this.db, ...)`).
#[allow(clippy::too_many_arguments)]
fn is_safe_primary_instance_use_regime2<'p, 'a>(
    ex: &Extractor<'p, 'a>,
    file: FileId,
    node: NodeId,
    primary_id: ClassSym,
    tracked: &TrackedHolders<'a>,
    factory_arg_spans: Option<&HashSet<Span>>,
    enclosing_cls: Option<ClassRef<'a>>,
    depth: u32,
) -> bool {
    if depth > 4 {
        return false;
    }
    let sem = &ex.p.files[file].semantic;
    let nodes = sem.nodes();
    if factory_arg_spans.is_some_and(|as_| as_.contains(&nodes.kind(node).span())) {
        return true;
    }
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
            ex.p.data.model_accessor(&ex.p.schema, prop).is_some()
                || ex.p.data.client_member(&ex.p.schema, prop)
                || matches!(prop, "$connect" | "$disconnect" | "$transaction")
                || tracked
                    .methods
                    .get(&primary_id)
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
        AstKind::LogicalExpression(l) => {
            if l.operator == LogicalOperator::And && l.left.span() == span {
                true
            } else {
                is_safe_primary_instance_use_regime2(
                    ex,
                    file,
                    parent,
                    primary_id,
                    tracked,
                    factory_arg_spans,
                    enclosing_cls,
                    depth + 1,
                )
            }
        }
        AstKind::ConditionalExpression(c) => {
            if c.test.span() == span {
                true
            } else {
                is_safe_primary_instance_use_regime2(
                    ex,
                    file,
                    parent,
                    primary_id,
                    tracked,
                    factory_arg_spans,
                    enclosing_cls,
                    depth + 1,
                )
            }
        }
        // `const client = tx ?? this.prisma;` (unmutated const; all uses audited).
        AstKind::VariableDeclarator(d)
            if depth <= 2 && d.init.as_ref().is_some_and(|i| i.span() == span) =>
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
            if sem.scoping().symbol_scope_id(sym) == sem.scoping().root_scope_id() {
                let Some(refs) = ex.module_references(file, sym) else {
                    return false;
                };
                refs.into_iter().all(|(ref_file, ref_node)| {
                    is_safe_primary_instance_use_regime2(
                        ex,
                        ref_file,
                        ref_node,
                        primary_id,
                        tracked,
                        if ref_file == file {
                            factory_arg_spans
                        } else {
                            None
                        },
                        enclosing_class_ref(ex, ref_file, ref_node),
                        depth + 1,
                    )
                })
            } else {
                sem.scoping().get_resolved_references(sym).all(|r| {
                    !r.is_value()
                        || is_safe_primary_instance_use_regime2(
                            ex,
                            file,
                            r.node_id(),
                            primary_id,
                            tracked,
                            factory_arg_spans,
                            enclosing_cls,
                            depth + 1,
                        )
                })
            }
        }
        // Default parameter initializer `client: Prisma.TransactionClient = this.prisma`:
        // safe because `client` is itself audited in `audit_primary_instances_in_file_regime2`.
        AstKind::FormalParameter(p) if p.initializer.as_ref().is_some_and(|i| i.span() == span) => {
            p.type_annotation.as_deref().is_some_and(|t| {
                is_primary_or_tx_client_type(ex, file, &t.type_annotation, primary_id, true, 0)
            })
        }
        // `storage.run({ tx, afterCommit: [] }, cb)` in an `AsyncLocalStorage`
        // store helper file (already verified by `audit_runtime_base_imports`).
        AstKind::ObjectProperty(prop) if prop.value.span() == span => {
            let obj_node = nodes.parent_id(parent);
            let call_node = nodes.parent_id(obj_node);
            let imports_als = ex.p.files[file].imports.values().any(|imp| {
                matches!(imp.specifier.as_str(), "node:async_hooks" | "async_hooks")
                    && matches!(
                        &imp.name,
                        crate::project::ImportName::Named(n) if n == "AsyncLocalStorage"
                    )
            });
            imports_als
                && matches!(nodes.kind(obj_node), AstKind::ObjectExpression(_))
                && matches!(
                    nodes.kind(call_node),
                    AstKind::CallExpression(c)
                        if c.arguments
                            .first()
                            .and_then(Argument::as_expression)
                            .is_some_and(|e| e.span() == nodes.kind(obj_node).span())
                            && matches!(
                                strip_parens(&c.callee),
                                Expression::StaticMemberExpression(m) if m.property.name == "run"
                            )
                )
        }
        // `private get db() { return this.prisma; }` on a tracked holder class:
        // safe if the getter is private and every `this.<getter>` in that class
        // is itself used safely.
        AstKind::ReturnStatement(ret)
            if ret.argument.as_ref().is_some_and(|a| a.span() == span) =>
        {
            let Some(cls) = enclosing_cls else {
                return false;
            };
            // Walk up to the enclosing `MethodDefinition`.
            let mut mnode = parent;
            let getter_name: Option<String> = loop {
                match nodes.kind(mnode) {
                    AstKind::MethodDefinition(m)
                        if m.kind == MethodDefinitionKind::Get
                            && m.accessibility == Some(oxc_ast::ast::TSAccessibility::Private) =>
                    {
                        break m
                            .key
                            .static_name()
                            .and_then(|n| n.as_str().map(str::to_owned));
                    }
                    AstKind::Function(_) | AstKind::ArrowFunctionExpression(_) => {
                        let p = nodes.parent_id(mnode);
                        if matches!(nodes.kind(p), AstKind::MethodDefinition(_)) {
                            mnode = p;
                            continue;
                        }
                        break None;
                    }
                    AstKind::Class(_) => break None,
                    _ => {
                        let p = nodes.parent_id(mnode);
                        if p == mnode {
                            break None;
                        }
                        mnode = p;
                    }
                }
            };
            let Some(gname) = getter_name else {
                return false;
            };
            // Verify every `this.<gname>` inside `cls` is used safely.
            let cls_span = cls.class.span;
            for n in nodes.iter() {
                if let AstKind::StaticMemberExpression(sm) = n.kind()
                    && cls_span.contains_inclusive(sm.span)
                    && matches!(strip_parens(&sm.object), Expression::ThisExpression(_))
                    && sm.property.name == gname.as_str()
                    && !is_safe_primary_instance_use_regime2(
                        ex,
                        file,
                        n.id(),
                        primary_id,
                        tracked,
                        factory_arg_spans,
                        Some(cls),
                        depth + 1,
                    )
                {
                    return false;
                }
            }
            true
        }
        // Constructor `this.db = db` inside a tracked holder's constructor.
        AstKind::AssignmentExpression(a) if a.right.span() == span => {
            matches!(
                a.left.as_simple_assignment_target().and_then(simple_target_member),
                Some(m) if matches!(strip_parens(m.object()), Expression::ThisExpression(_))
            )
        }
        // Passing `this.prisma` / `tx` to `Boolean(x)` (pure truthiness check)
        // or as a positional argument to a resolved project function/method
        // whose corresponding parameter is explicitly typed as `Primary`,
        // `Pick<Primary, ...>`, or `Prisma.TransactionClient` (and thus itself
        // transitively audited by `audit_primary_instances_in_file_regime2`).
        AstKind::CallExpression(call) => {
            if call.arguments.len() == 1
                && is_unshadowed_global(sem, &call.callee, "Boolean")
                && !ex.writes.writes_prop_or_accessor_static("Boolean")
            {
                return true;
            }
            let Some(arg_idx) = call
                .arguments
                .iter()
                .position(|a| a.as_expression().is_some_and(|e| e.span() == span))
            else {
                return false;
            };
            if call
                .arguments
                .iter()
                .take(arg_idx)
                .any(|a| matches!(a, Argument::SpreadElement(_)))
            {
                return false;
            }
            // Inside `primary_id.0` (the ambient client's own file, already
            // verified by `audit_ambient_class_body`), allow
            // `PrismaClient.prototype.$transaction.call(service, ...)` via a
            // local `const` binding.
            if file == primary_id.0
                && arg_idx == 0
                && let Expression::StaticMemberExpression(cm) = strip_parens(&call.callee)
                && cm.property.name == "call"
                && let Expression::Identifier(fn_id) = strip_parens(&cm.object)
                && let Some(fn_sym) = fn_id
                    .reference_id
                    .get()
                    .and_then(|r| sem.scoping().get_reference(r).symbol_id())
                && !sem.scoping().symbol_is_mutated(fn_sym)
                && let AstKind::VariableDeclarator(vd) = sem.symbol_declaration(fn_sym).kind()
                && vd.init.as_ref().is_some_and(|init| {
                    matches!(
                        strip_parens(init),
                        Expression::StaticMemberExpression(tm)
                            if tm.property.name == "$transaction"
                                && matches!(
                                    strip_parens(&tm.object),
                                    Expression::StaticMemberExpression(pm)
                                        if pm.property.name == "prototype"
                                            && matches!(
                                                strip_parens(&pm.object),
                                                Expression::Identifier(pid)
                                                    if is_prisma_package_export(ex, file, pid, "PrismaClient")
                                            )
                                )
                    )
                })
            {
                return true;
            }
            // `super(prismaService)` inside a subclass constructor: verify the
            // superclass constructor's corresponding parameter is typed as
            // `Primary` / `Prisma.TransactionClient`.
            if matches!(strip_parens(&call.callee), Expression::Super(_)) {
                let Some(enc) = enclosing_cls else {
                    return false;
                };
                let Some(parent_cls) = ex.resolve_static_super_class(enc) else {
                    return false;
                };
                let Some(ctor) = constructor(parent_cls) else {
                    return false;
                };
                let Some(param) = ctor.params.items.get(arg_idx) else {
                    return false;
                };
                return param.type_annotation.as_deref().is_some_and(|t| {
                    is_primary_or_tx_client_type(
                        ex,
                        parent_cls.file,
                        &t.type_annotation,
                        primary_id,
                        true,
                        0,
                    )
                });
            }
            let Some((param_file, params)) =
                resolve_project_call_params(ex, file, call, enclosing_cls)
            else {
                return false;
            };
            let Some(param) = params.items.get(arg_idx) else {
                return false;
            };
            param.type_annotation.as_deref().is_some_and(|t| {
                is_primary_or_tx_client_type(
                    ex,
                    param_file,
                    &t.type_annotation,
                    primary_id,
                    true,
                    0,
                )
            })
        }
        _ => false,
    }
}

/// Confines a transitive holder field reference (`this.<holder>`) in Regime 2
/// so a transitive holder instance (e.g. `this.orders: OrdersService`) can
/// never be passed to untyped/`any`/`unknown` reflection helpers like
/// `hijack(this.orders)` or cast via `this.orders as any` into a mutator.
#[allow(clippy::too_many_arguments)]
fn is_safe_transitive_holder_use_regime2<'p, 'a>(
    ex: &Extractor<'p, 'a>,
    file: FileId,
    node: NodeId,
    target_cls: Option<ClassSym>,
    primary_id: ClassSym,
    tracked: &TrackedHolders<'a>,
    enclosing_cls: Option<ClassRef<'a>>,
    depth: u32,
) -> bool {
    if depth > 4 {
        return false;
    }
    let sem = &ex.p.files[file].semantic;
    let nodes = sem.nodes();
    let mut cur = node;
    let mut parent = nodes.parent_id(cur);
    let mut saw_type_cast = false;
    while matches!(
        nodes.kind(parent),
        AstKind::ParenthesizedExpression(_)
            | AstKind::TSNonNullExpression(_)
            | AstKind::TSAsExpression(_)
            | AstKind::TSSatisfiesExpression(_)
            | AstKind::TSTypeAssertion(_)
            | AstKind::ChainExpression(_)
    ) {
        if matches!(
            nodes.kind(parent),
            AstKind::TSAsExpression(_) | AstKind::TSTypeAssertion(_)
        ) {
            saw_type_cast = true;
        }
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
            if let Some(cls_id) = target_cls
                && let Some(&next_cls) = tracked.fields.get(&cls_id).and_then(|fm| fm.get(prop))
            {
                if next_cls == Some(primary_id) {
                    return is_safe_primary_instance_use_regime2(
                        ex,
                        file,
                        parent,
                        primary_id,
                        tracked,
                        None,
                        enclosing_cls,
                        depth + 1,
                    );
                }
                return is_safe_transitive_holder_use_regime2(
                    ex,
                    file,
                    parent,
                    next_cls,
                    primary_id,
                    tracked,
                    enclosing_cls,
                    depth + 1,
                );
            }
            // Non-holder static member read/call on the transitive holder
            // (must be a non-proto member and never written/deleted).
            true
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
        AstKind::LogicalExpression(l) => {
            if l.operator == LogicalOperator::And && l.left.span() == span {
                true
            } else {
                is_safe_transitive_holder_use_regime2(
                    ex,
                    file,
                    parent,
                    target_cls,
                    primary_id,
                    tracked,
                    enclosing_cls,
                    depth + 1,
                )
            }
        }
        AstKind::ConditionalExpression(c) => {
            if c.test.span() == span {
                true
            } else {
                is_safe_transitive_holder_use_regime2(
                    ex,
                    file,
                    parent,
                    target_cls,
                    primary_id,
                    tracked,
                    enclosing_cls,
                    depth + 1,
                )
            }
        }
        AstKind::VariableDeclarator(d)
            if !saw_type_cast
                && depth <= 2
                && d.init.as_ref().is_some_and(|i| i.span() == span) =>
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
            if !is_const
                || sem.scoping().symbol_is_mutated(sym)
                || sem.scoping().symbol_scope_id(sym) == sem.scoping().root_scope_id()
            {
                return false;
            }
            sem.scoping().get_resolved_references(sym).all(|r| {
                !r.is_value()
                    || is_safe_transitive_holder_use_regime2(
                        ex,
                        file,
                        r.node_id(),
                        target_cls,
                        primary_id,
                        tracked,
                        enclosing_cls,
                        depth + 1,
                    )
            })
        }
        // Storing `this.<holder>` in a `private` array field on `this` inside
        // the constructor (`this.items = [..., this.<holder>, ...]`) where
        // every use of `this.items` in the class only iterates/maps/forEach-es
        // and invokes static non-proto methods or reads `.constructor.name` on
        // each element (never escaping the element as an argument).
        AstKind::ArrayExpression(arr) if !saw_type_cast => {
            let Some(cls) = enclosing_cls else {
                return false;
            };
            let assign_node = nodes.parent_id(parent);
            let AstKind::AssignmentExpression(a) = nodes.kind(assign_node) else {
                return false;
            };
            if a.right.span() != arr.span {
                return false;
            }
            let Some(m) = a
                .left
                .as_simple_assignment_target()
                .and_then(simple_target_member)
            else {
                return false;
            };
            if !matches!(strip_parens(m.object()), Expression::ThisExpression(_)) {
                return false;
            }
            let Some(arr_field) = m.static_property_name().and_then(|n| n.as_str()) else {
                return false;
            };
            let is_private_field = cls.class.body.body.iter().any(|el| {
                matches!(
                    el,
                    ClassElement::PropertyDefinition(p)
                        if !p.r#static
                            && p.accessibility == Some(oxc_ast::ast::TSAccessibility::Private)
                            && p.key.is_specific_static_name(arr_field)
                )
            });
            if !is_private_field || ex.writes.writes_prop_or_accessor_static(arr_field) {
                return false;
            }
            // Verify every `this.<arr_field>` access inside `cls` is either
            // this assignment or `.map/.forEach` / `for..of` with safe element uses.
            let cls_span = cls.class.span;
            for n in nodes.iter() {
                let AstKind::StaticMemberExpression(sm) = n.kind() else {
                    continue;
                };
                if !cls_span.contains_inclusive(sm.span)
                    || !matches!(strip_parens(&sm.object), Expression::ThisExpression(_))
                    || sm.property.name != arr_field
                {
                    continue;
                }
                let nid = n.id();
                let p = nodes.parent_id(nid);
                if p == assign_node {
                    continue;
                }
                let safe_iter = match nodes.kind(p) {
                    AstKind::StaticMemberExpression(cm)
                        if cm.object.span() == sm.span
                            && matches!(cm.property.name.as_str(), "map" | "forEach") =>
                    {
                        let call_id = nodes.parent_id(p);
                        matches!(
                            nodes.kind(call_id),
                            AstKind::CallExpression(call)
                                if call.arguments.len() == 1
                                    && call.arguments[0].as_expression().is_some_and(|e| {
                                        is_safe_holder_iter_callback(sem, strip_parens(e))
                                    })
                        )
                    }
                    AstKind::ForOfStatement(fo) if fo.right.span() == sm.span => match &fo.left {
                        ForStatementLeft::VariableDeclaration(vd) if vd.declarations.len() == 1 => {
                            vd.declarations[0]
                                .id
                                .get_binding_identifier()
                                .and_then(|id| id.symbol_id.get())
                                .is_some_and(|sym| is_safe_holder_iter_sym(sem, sym))
                        }
                        _ => false,
                    },
                    _ => false,
                };
                if !safe_iter {
                    return false;
                }
            }
            true
        }
        AstKind::CallExpression(call) => {
            if call.arguments.len() == 1
                && is_unshadowed_global(sem, &call.callee, "Boolean")
                && !ex.writes.writes_prop_or_accessor_static("Boolean")
            {
                return true;
            }
            // Reject passing a transitive holder instance to any function/method
            // via a type cast (`evil(this.orders as any)`) or into an untyped/
            // `any`/`unknown` parameter. Only allow `super(this.<holder>)` or
            // calls where the target parameter is explicitly typed as the exact
            // tracked class `target_cls`.
            if saw_type_cast {
                return false;
            }
            let Some(cls_id) = target_cls else {
                return false;
            };
            let Some(arg_idx) = call
                .arguments
                .iter()
                .position(|a| a.as_expression().is_some_and(|e| e.span() == span))
            else {
                return false;
            };
            if call
                .arguments
                .iter()
                .take(arg_idx)
                .any(|a| matches!(a, Argument::SpreadElement(_)))
            {
                return false;
            }
            let check_param = |pf: FileId, params: &'a oxc_ast::ast::FormalParameters<'a>| {
                let Some(param) = params.items.get(arg_idx) else {
                    return false;
                };
                param.type_annotation.as_deref().is_some_and(|t| {
                    matches!(
                        &t.type_annotation,
                        TSType::TSTypeReference(r)
                            if matches!(
                                &r.type_name,
                                TSTypeName::IdentifierReference(id)
                                    if ex.declaration_through_barrels(pf, id) == Some(cls_id)
                            )
                    )
                })
            };
            if matches!(strip_parens(&call.callee), Expression::Super(_)) {
                let Some(enc) = enclosing_cls else {
                    return false;
                };
                let Some(parent_cls) = ex.resolve_static_super_class(enc) else {
                    return false;
                };
                let Some(ctor) = constructor(parent_cls) else {
                    return false;
                };
                return check_param(parent_cls.file, ctor.params.as_ref());
            }
            let Some((param_file, params)) =
                resolve_project_call_params(ex, file, call, enclosing_cls)
            else {
                return false;
            };
            check_param(param_file, params)
        }
        _ => false,
    }
}

fn is_safe_holder_iter_callback(sem: &Semantic<'_>, expr: &Expression<'_>) -> bool {
    let params = match expr {
        Expression::ArrowFunctionExpression(a) => &a.params,
        Expression::FunctionExpression(f) => &f.params,
        _ => return false,
    };
    if params.items.len() != 1 || params.rest.is_some() {
        return false;
    }
    params.items[0]
        .pattern
        .get_binding_identifier()
        .and_then(|id| id.symbol_id.get())
        .is_some_and(|sym| is_safe_holder_iter_sym(sem, sym))
}

fn is_safe_holder_iter_sym(sem: &Semantic<'_>, sym: SymbolId) -> bool {
    if sem.scoping().symbol_is_mutated(sym) {
        return false;
    }
    let nodes = sem.nodes();
    for r in sem.scoping().get_resolved_references(sym) {
        if !r.is_value() {
            continue;
        }
        let nid = r.node_id();
        let parent = nodes.parent_id(nid);
        let span = nodes.kind(nid).span();
        let AstKind::StaticMemberExpression(m) = nodes.kind(parent) else {
            return false;
        };
        if m.object.span() != span || is_member_written_or_deleted(sem, parent) {
            return false;
        }
        let prop = m.property.name.as_str();
        if prop == "constructor" {
            let gp = nodes.parent_id(parent);
            let ok = matches!(
                nodes.kind(gp),
                AstKind::StaticMemberExpression(pm)
                    if pm.object.span() == m.span
                        && pm.property.name == "name"
                        && !is_member_written_or_deleted(sem, gp)
            );
            if !ok {
                return false;
            }
        } else if is_object_prototype_prop(prop) || prop == "prototype" {
            return false;
        }
    }
    true
}

/// Whether `expr` is a plain object literal with only static non-method data
/// properties, no spreads, no `__proto__`, and no Prisma delegate method keys
/// (so assigning it to `<target>.<delegate>` cannot forge a Prisma model
/// delegate).
fn is_non_delegate_plain_object_lit(expr: &Expression<'_>) -> bool {
    const DELEGATE_METHODS: [&str; 19] = [
        "create",
        "createMany",
        "createManyAndReturn",
        "update",
        "updateMany",
        "updateManyAndReturn",
        "delete",
        "deleteMany",
        "upsert",
        "findUnique",
        "findUniqueOrThrow",
        "findFirst",
        "findFirstOrThrow",
        "findMany",
        "count",
        "aggregate",
        "groupBy",
        "findRaw",
        "aggregateRaw",
    ];
    let Expression::ObjectExpression(obj) = strip_parens(expr) else {
        return false;
    };
    obj.properties.iter().all(|prop| match prop {
        ObjectPropertyKind::ObjectProperty(p) => {
            !matches!(
                strip_parens(&p.value),
                Expression::FunctionExpression(_) | Expression::ArrowFunctionExpression(_)
            ) && p
                .key
                .static_name()
                .and_then(|n| n.as_str().map(str::to_owned))
                .is_some_and(|k| k != "__proto__" && !DELEGATE_METHODS.contains(&k.as_str()))
        }
        _ => false,
    })
}

/// Whether an assignment target (including nested array/object destructuring
/// patterns) writes to a member property named `field_name`.
fn assignment_target_writes_member(target: &AssignmentTarget<'_>, field_name: &str) -> bool {
    match target {
        AssignmentTarget::ArrayAssignmentTarget(a) => {
            a.elements.iter().flatten().any(|el| match el {
                oxc_ast::ast::AssignmentTargetMaybeDefault::AssignmentTargetWithDefault(d) => {
                    assignment_target_writes_member(&d.binding, field_name)
                }
                other => other
                    .as_assignment_target()
                    .is_some_and(|t| assignment_target_writes_member(t, field_name)),
            }) || a
                .rest
                .as_ref()
                .is_some_and(|r| assignment_target_writes_member(&r.target, field_name))
        }
        AssignmentTarget::ObjectAssignmentTarget(o) => {
            o.properties.iter().any(|prop| match prop {
                oxc_ast::ast::AssignmentTargetProperty::AssignmentTargetPropertyProperty(p) => {
                    match &p.binding {
                        oxc_ast::ast::AssignmentTargetMaybeDefault::AssignmentTargetWithDefault(
                            d,
                        ) => assignment_target_writes_member(&d.binding, field_name),
                        other => other
                            .as_assignment_target()
                            .is_some_and(|t| assignment_target_writes_member(t, field_name)),
                    }
                }
                oxc_ast::ast::AssignmentTargetProperty::AssignmentTargetPropertyIdentifier(_) => {
                    false
                }
            }) || o
                .rest
                .as_ref()
                .is_some_and(|r| assignment_target_writes_member(&r.target, field_name))
        }
        other => other
            .as_simple_assignment_target()
            .and_then(simple_target_member)
            .and_then(|m| m.static_property_name())
            .and_then(|n| n.as_str())
            .is_some_and(|s| s == field_name),
    }
}

/// Whether the result of `call_id` is discarded at statement level (optionally
/// wrapped only in parentheses, `await`, or `void`, never bound to a variable,
/// cast, chained, passed as an argument, or returned).
fn is_discarded_call_result(nodes: &oxc_semantic::AstNodes<'_>, call_id: NodeId) -> bool {
    let mut cur = call_id;
    loop {
        let p = nodes.parent_id(cur);
        if p == cur {
            return false;
        }
        match nodes.kind(p) {
            AstKind::ParenthesizedExpression(_) | AstKind::AwaitExpression(_) => cur = p,
            AstKind::UnaryExpression(u) if u.operator == UnaryOperator::Void => cur = p,
            AstKind::ExpressionStatement(_) => return true,
            _ => return false,
        }
    }
}

/// Collects the spans of unexported top-level functions in `source` whose ONLY
/// value references live inside `proxy_span` (e.g. `rawFromTransaction` and
/// `rawOutsideTransaction`, which `is_safe_ambient_proxy_new` already verifies
/// statement-by-statement).
fn collect_exclusive_proxy_helper_spans(
    source: &crate::project::SourceFile<'_>,
    proxy_span: Span,
) -> Vec<Span> {
    let sem = &source.semantic;
    let nodes = sem.nodes();
    let mut out = Vec::new();
    for stmt in &source.program.body {
        let Statement::FunctionDeclaration(f) = stmt else {
            continue;
        };
        let Some(sym) = f.id.as_ref().and_then(|id| id.symbol_id.get()) else {
            continue;
        };
        if sem.scoping().symbol_is_mutated(sym)
            || sem.scoping().symbol_redeclarations(sym).len() > 1
            || source
                .exports
                .values()
                .any(|e| matches!(e, crate::project::Export::Local(s) if *s == sym))
        {
            continue;
        }
        let mut saw_ref = false;
        let mut all_in_proxy = true;
        for r in sem.scoping().get_resolved_references(sym) {
            if !r.is_value() {
                continue;
            }
            saw_ref = true;
            if !proxy_span.contains_inclusive(nodes.kind(r.node_id()).span()) {
                all_in_proxy = false;
                break;
            }
        }
        if saw_ref && all_in_proxy {
            out.push(f.span);
        }
    }
    out
}

/// Whether `expr` is `PrismaClient.prototype.<method>` (or a local unmutated
/// single-declaration `const` initialized from it), where `PrismaClient` is a
/// verified Prisma import.
fn is_readonly_prisma_proto_expr(
    sem: &Semantic<'_>,
    imports: &HashMap<SymbolId, crate::project::Import>,
    expr: &Expression<'_>,
) -> bool {
    let is_direct = |e: &Expression<'_>| -> bool {
        let Expression::StaticMemberExpression(meth_m) = strip_parens(e) else {
            return false;
        };
        let Expression::StaticMemberExpression(proto_m) = strip_parens(&meth_m.object) else {
            return false;
        };
        if proto_m.property.name != "prototype" {
            return false;
        }
        let Expression::Identifier(id) = strip_parens(&proto_m.object) else {
            return false;
        };
        id.reference_id.get().is_some_and(|r| {
            let reference = sem.scoping().get_reference(r);
            reference.symbol_id().is_some_and(|sym| {
                imports.get(&sym).is_some_and(|imp| {
                    matches!(&imp.name, crate::project::ImportName::Named(n) if n == "PrismaClient")
                        && (imp.specifier == "@prisma/client"
                            || imp.specifier.contains("prisma/client"))
                })
            })
        })
    };
    if is_direct(expr) {
        return true;
    }
    let Expression::Identifier(id) = strip_parens(expr) else {
        return false;
    };
    let Some(sym) = id
        .reference_id
        .get()
        .and_then(|r| sem.scoping().get_reference(r).symbol_id())
    else {
        return false;
    };
    if sem.scoping().symbol_is_mutated(sym) || sem.scoping().symbol_redeclarations(sym).len() > 1 {
        return false;
    }
    let decl_node = sem.symbol_declaration(sym);
    let AstKind::VariableDeclarator(vd) = decl_node.kind() else {
        return false;
    };
    if !matches!(
        sem.nodes().parent_kind(decl_node.id()),
        AstKind::VariableDeclaration(decl) if decl.kind == VariableDeclarationKind::Const
    ) {
        return false;
    }
    vd.init.as_ref().is_some_and(is_direct)
}

/// Whether `expr` is an identifier declared as a `FormalParameter` typed as
/// NestJS's `MiddlewareConsumer` imported from `@nestjs/common` (for
/// `consumer.apply(SomeMiddleware).forRoutes(...)`).
fn is_nestjs_middleware_consumer_ident(
    sem: &Semantic<'_>,
    imports: &HashMap<SymbolId, crate::project::Import>,
    expr: &Expression<'_>,
) -> bool {
    let Expression::Identifier(id) = strip_parens(expr) else {
        return false;
    };
    let Some(sym) = id
        .reference_id
        .get()
        .and_then(|r| sem.scoping().get_reference(r).symbol_id())
    else {
        return false;
    };
    if sem.scoping().symbol_is_mutated(sym) {
        return false;
    }
    let decl = sem.symbol_declaration(sym);
    let AstKind::FormalParameter(param) = decl.kind() else {
        return false;
    };
    let Some(TSType::TSTypeReference(tr)) =
        param.type_annotation.as_deref().map(|t| &t.type_annotation)
    else {
        return false;
    };
    let TSTypeName::IdentifierReference(ty_id) = &tr.type_name else {
        return false;
    };
    ty_id
        .reference_id
        .get()
        .and_then(|r| sem.scoping().get_reference(r).symbol_id())
        .and_then(|ty_sym| imports.get(&ty_sym))
        .is_some_and(|imp| {
            imp.specifier == "@nestjs/common"
                && matches!(
                    &imp.name,
                    crate::project::ImportName::Named(n) if n == "MiddlewareConsumer"
                )
        })
}

/// Whether `expr` is `process.stdout.write` or `process.stderr.write` (with
/// unshadowed global `process` or named import `stdout`/`stderr` from
/// `node:process` / `process`).
fn is_process_stdio_write_expr(
    sem: &Semantic<'_>,
    imports: &HashMap<SymbolId, crate::project::Import>,
    expr: &Expression<'_>,
) -> bool {
    let Expression::StaticMemberExpression(write_m) = strip_parens(expr) else {
        return false;
    };
    if write_m.property.name != "write" {
        return false;
    }
    match strip_parens(&write_m.object) {
        Expression::StaticMemberExpression(stream_m)
            if matches!(stream_m.property.name.as_str(), "stdout" | "stderr") =>
        {
            is_unshadowed_global(sem, &stream_m.object, "process")
        }
        Expression::Identifier(id) => id
            .reference_id
            .get()
            .and_then(|r| sem.scoping().get_reference(r).symbol_id())
            .and_then(|sym| imports.get(&sym))
            .is_some_and(|imp| {
                matches!(imp.specifier.as_str(), "node:process" | "process")
                    && matches!(
                        &imp.name,
                        crate::project::ImportName::Named(n) if matches!(n.as_str(), "stdout" | "stderr")
                    )
            }),
        _ => false,
    }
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
    /// Combines a container-injected value `iv` with the declared-type value
    /// `tv` when `field_written` reports the field may also be assigned. Never
    /// discards an explicit `@Inject(...)` override, a `Value::Reaching`
    /// fallback, or `container: true` on a same-class instance.
    fn merge_written_injected(&mut self, iv: Value<'a>, tv: Value<'a>) -> Value<'a> {
        if matches!(iv, Value::Reaching(_)) {
            return iv;
        }
        if iv.same(&tv) {
            return iv;
        }
        if let (Value::Instance(a), Value::Instance(b)) = (&iv, &tv)
            && a.class.key() == b.class.key()
            && a.fields.is_none()
            && b.fields.is_none()
        {
            return if a.container { iv } else { tv };
        }
        if matches!(tv, Value::Unknown) {
            return iv;
        }
        if matches!(iv, Value::Unknown) {
            return tv;
        }
        match callee_set(&[iv.clone(), tv.clone()]) {
            Some(set) => set,
            None => Value::Reaching(Rc::new(vec![iv, tv])),
        }
    }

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
