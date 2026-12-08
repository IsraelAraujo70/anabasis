//! Member access, class instances, static fields, getters, inheritance, and
//! type-driven dependency resolution.

use std::rc::Rc;

use oxc_ast::AstKind;
use oxc_ast::ast::{
    Argument, ClassElement, Expression, Function, MemberExpression, MethodDefinitionKind,
    Statement, TSType, TSTypeAnnotation, TSTypeName,
};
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
                let mut res = self.member(&object, prop);
                if Self::value_has_abstract_taint(&res)
                    && !self.has_concrete_db_handle(&object)
                    && (self.static_member_is_strict_primitive(s, prop)
                        || self.expr_is_strict_primitive_ts(&s.object))
                {
                    res = self.sanitize_primitive_value(res);
                }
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
        let mut res = res;
        if Self::value_has_abstract_taint(&res)
            && !self.has_concrete_db_handle(&object)
            && self.expr_element_is_strict_primitive_ts(&c.object)
        {
            res = self.sanitize_primitive_value(res);
        }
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
                if matches!(v, Value::Unknown) && self.instance_field_is_trusted(inst, key) {
                    return Value::Unknown;
                }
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
            Value::Row(r) => {
                if let Some(k) = key
                    && self.row_field_is_primitive_scalar(r.bind, k)
                {
                    return Value::Unknown;
                }
                let hit = match key {
                    Some(k) => self.prop_db_written(k),
                    None => self.any_prop_db_written(),
                };
                if hit {
                    Value::Reaching(Rc::new(Vec::new()))
                } else {
                    Value::Unknown
                }
            }
            Value::Unknown | Value::SummaryArg | Value::Name(_) => {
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
    /// Whether `inst.<key>` is declared with a type or `new Ctor(...)`
    /// initializer imported from a package listed in `[trust].packages` and is
    /// not directly written via `this.<key>` in `inst.class`'s hierarchy.
    fn instance_field_is_trusted(&mut self, inst: &Rc<Instance<'a>>, key: &str) -> bool {
        if self.p.config.trust.packages.is_empty() {
            return false;
        }
        let mut declared_trusted = false;
        let mut class = Some(inst.class);
        for _ in 0..32 {
            let Some(c) = class else { break };
            for element in &c.class.body.body {
                if let ClassElement::PropertyDefinition(prop) = element
                    && !prop.r#static
                    && prop.key.is_specific_static_name(key)
                {
                    if prop
                        .type_annotation
                        .as_deref()
                        .and_then(|t| self.trusted_external_type_package(c.file, t))
                        .is_some()
                        || prop
                            .value
                            .as_ref()
                            .and_then(|init| self.trusted_external_new_package(c.file, init))
                            .is_some()
                    {
                        declared_trusted = true;
                    }
                    class = None;
                    break;
                }
            }
            if class.is_none() {
                break;
            }
            if let Some(ctor) = constructor(c) {
                for param in &ctor.params.items {
                    let is_property = param.accessibility.is_some() || param.readonly;
                    let named = param
                        .pattern
                        .get_binding_identifier()
                        .is_some_and(|id| id.name == key);
                    if is_property && named {
                        declared_trusted = param
                            .type_annotation
                            .as_deref()
                            .and_then(|t| self.trusted_external_type_package(c.file, t))
                            .is_some();
                        class = None;
                        break;
                    }
                }
            }
            if class.is_none() {
                break;
            }
            class = self.super_class(c);
        }
        if !declared_trusted {
            return false;
        }
        for i in 0..self.writes.this_any.len() {
            let m = self.writes.this_any[i];
            if self.descends(inst.class, m) || self.descends(m, inst.class) {
                return false;
            }
        }
        for i in 0..self.writes.this_fields.len() {
            let (m, field) = (
                self.writes.this_fields[i].0,
                self.writes.this_fields[i].1.as_str(),
            );
            if field == key && (self.descends(inst.class, m) || self.descends(m, inst.class)) {
                return false;
            }
        }
        true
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
                            let actually_written = if prop.readonly {
                                self.writes.writes_prop_or_field_static(key)
                                    || self.this_field_written_in_hierarchy(key, inst.class)
                            } else {
                                self.field_written(key, inst.class)
                            };
                            let v = if actually_written {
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
                        let trusted_new = prop.value.as_ref().and_then(|init| {
                            self.trusted_external_new_package(c.file, init)
                                .map(|(pkg, ty_name)| (pkg, ty_name, init.span().start))
                        });
                        if (prop.readonly
                            && prop.decorators.is_empty()
                            && matches!(v, Value::Bool(_) | Value::Num(_) | Value::Str(_))
                            && !self.writes.writes_prop_or_field_static(key))
                            || trusted_new.is_some()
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
                                if let Some((pkg, ty_name, pos)) = trusted_new {
                                    let at = self.p.loc(c.file, pos);
                                    self.record_trust_assumption(&pkg, &ty_name, at);
                                    return Value::Unknown;
                                }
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
                        let actually_written = if param.readonly {
                            self.writes.writes_prop_or_field_static(key)
                                || self.this_field_written_in_hierarchy(key, inst.class)
                        } else {
                            self.field_written(key, inst.class)
                        };
                        let v = if actually_written {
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
    /// Whether `this.<key>` (or a dynamic `this[...]` write) is directly
    /// written inside `class` or its inheritance hierarchy.
    fn this_field_written_in_hierarchy(&mut self, key: &str, class: ClassRef<'a>) -> bool {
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

    /// Whether the field `key` of an instance of `class` (or of `class`
    /// itself, for a static field) may be written somewhere: by name, or by
    /// code that may write any field of a class in its line.
    pub(crate) fn field_written(&mut self, key: &str, class: ClassRef<'a>) -> bool {
        if self.writes.writes_field(key) {
            return true;
        }
        self.this_field_written_in_hierarchy(key, class)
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

    /// Obeys `[transactions]` under contract assumption H2 (no adversarial
    /// runtime prototype/proxy/reflection tampering): trusts method `key` on a
    /// `PrismaClient` subclass `class` declared in `[transactions].ambient`
    /// unless `class` itself mutates `this.<key>` or is reassigned, and records
    /// the declared assumption in the report.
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
        if self.is_mutated(class.file, class_sym)
            || self
                .writes
                .this_fields
                .iter()
                .any(|(c, f)| c.key() == class.key() && f == key)
        {
            return false;
        }
        let at = self.p.loc(class.file, class.class.span.start);
        self.assumptions.insert(crate::ir::Assumption {
            origin: "anabasis.toml [transactions]".into(),
            package: class_name.to_owned(),
            at,
            why: format!(
                "trusts declared ambient transaction client `{class_name}.{key}` under H2 (no runtime prototype/proxy tampering)"
            ),
        });
        true
    }
}

fn is_dynamic_property_key(key: &oxc_ast::ast::PropertyKey<'_>) -> bool {
    !matches!(key, oxc_ast::ast::PropertyKey::PrivateIdentifier(_)) && key.static_name().is_none()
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
