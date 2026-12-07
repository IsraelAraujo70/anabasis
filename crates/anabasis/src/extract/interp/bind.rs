//! Pattern destructuring, local bindings, mutation and dirtiness tracking.

use std::collections::{HashMap, HashSet};
use std::rc::Rc;

use oxc_ast::ast::{
    Argument, AssignmentTarget, AssignmentTargetMaybeDefault, AssignmentTargetProperty,
    BindingPattern, ChainElement, Expression, Function, IdentifierReference, LogicalOperator,
    ObjectPropertyKind, SimpleAssignmentTarget,
};
use oxc_semantic::SymbolId;
use oxc_span::{GetSpan, Span};

use super::super::Extractor;
use super::super::ops::{self, ICond, IOp, Name};
use super::super::value::{ClassRef, CondLeaf, CondObj, Func, FuncKind, Instance, Obj, Value};
use super::call::callee_set;
use super::{key_name, strip_parens};
use crate::project::FileId;

impl<'p, 'a> Extractor<'p, 'a> {
    pub(crate) fn bind_pattern(&mut self, pattern: &'a BindingPattern<'a>, value: Value<'a>) {
        // A random id kept in a variable or a parameter may be used before
        // the create that writes it: it is generated only written straight
        // into the create's `data`.
        let value = forget_random(value);
        match pattern {
            BindingPattern::BindingIdentifier(id) => {
                if let Some(symbol) = id.symbol_id.get() {
                    let value = self.binding_value(self.file(), symbol, value);
                    self.frame_mut().locals.insert(symbol, value);
                }
            }
            BindingPattern::ObjectPattern(p) => {
                self.missing_may_throw(&value, p.span);
                for prop in &p.properties {
                    let (key_str, sub) = match key_name(&prop.key) {
                        Some(key) => {
                            let v = self.member(&value, &key);
                            (Some(key), v)
                        }
                        None => {
                            let key_val = prop
                                .key
                                .as_expression()
                                .map_or(Value::Unknown, |e| self.eval(e));
                            match key_val {
                                Value::Str(k) => {
                                    let v = self.member(&value, &k);
                                    (Some(k), v)
                                }
                                Value::Num(n) if n.is_finite() => {
                                    let k = js_num_key(n);
                                    let v = self.member(&value, &k);
                                    (Some(k), v)
                                }
                                _ => {
                                    let key_has_arg = self.has_summary_arg(&key_val);
                                    let v = match &value {
                                        Value::Mutable(id) => {
                                            let m = self.mutable_member(*id, None);
                                            if key_has_arg && let Value::Mutable(mid) = m {
                                                self.taint_summary_arg_mutable(mid);
                                            }
                                            m
                                        }
                                        other if self.value_reaches_db_in_ctx(other) => {
                                            Value::Reaching(Rc::new(vec![other.clone()]))
                                        }
                                        other => {
                                            let fallback = self.dynamic_prop_fallback(other);
                                            if key_has_arg && matches!(fallback, Value::Unknown) {
                                                Value::SummaryArg
                                            } else {
                                                fallback
                                            }
                                        }
                                    };
                                    (None, v)
                                }
                            }
                        }
                    };
                    self.maybe_getter_havoc(&value, key_str.as_deref(), &sub, prop.span);
                    self.bind_pattern(&prop.value, sub);
                }
                if let Some(rest) = &p.rest {
                    // The rest lacks every key the pattern took, whatever
                    // else its source holds (`undefined` and `null` throw).
                    let taken: Option<Vec<String>> = p
                        .properties
                        .iter()
                        .map(|prop| key_name(&prop.key))
                        .collect();
                    let rest_value = match (&value, taken) {
                        (Value::Undefined | Value::Null, _) => Value::Unknown,
                        (Value::SummaryArg, _) => Value::SummaryArg,
                        (Value::Object(o), Some(taken)) => {
                            Value::Object(Rc::new(o.without(&taken)))
                        }
                        (_, _) if self.value_reaches_db_in_ctx(&value) => {
                            Value::Reaching(Rc::new(vec![value.clone()]))
                        }
                        (Value::Mutable(id), _) => Value::Mutable(*id),
                        (_, _) if self.has_summary_arg(&value) => Value::SummaryArg,
                        (_, Some(taken)) => Value::Object(Rc::new(Obj {
                            opaque: true,
                            absent: taken,
                            ..Obj::default()
                        })),
                        (other, None) => self.dynamic_prop_fallback(other),
                    };
                    self.maybe_getter_havoc(&value, None, &rest_value, rest.span);
                    self.bind_pattern(&rest.argument, rest_value);
                }
            }
            BindingPattern::ArrayPattern(p) => {
                for (i, element) in p.elements.iter().enumerate() {
                    let Some(element) = element else { continue };
                    let sub = match &value {
                        Value::Array(items) => items.get(i).cloned().unwrap_or(Value::Undefined),
                        Value::SummaryArg => Value::SummaryArg,
                        reaching @ Value::Reaching(_) => reaching.clone(),
                        Value::Mutable(id) => self.mutable_member(*id, Some(&i.to_string())),
                        Value::OneOf(alts)
                            if !alts.is_empty()
                                && alts.iter().all(|a| matches!(a, Value::Array(_))) =>
                        {
                            let elems: Vec<Value<'a>> = alts
                                .iter()
                                .map(|a| match a {
                                    Value::Array(items) => {
                                        items.get(i).cloned().unwrap_or(Value::Undefined)
                                    }
                                    _ => unreachable!(),
                                })
                                .collect();
                            super::call::one_of(elems)
                        }
                        Value::OneOf(alts) => self.unsure(alts),
                        other if self.value_reaches_db_in_ctx(other) => {
                            Value::Reaching(Rc::new(vec![other.clone()]))
                        }
                        other if self.has_summary_arg(other) => Value::SummaryArg,
                        _ => Value::Unknown,
                    };
                    self.bind_pattern(element, sub);
                }
                if let Some(rest) = &p.rest {
                    let rest_val = match &value {
                        Value::Array(items) => {
                            let tail: Vec<_> =
                                items.iter().skip(p.elements.len()).cloned().collect();
                            Value::Array(Rc::new(tail))
                        }
                        Value::SummaryArg => Value::SummaryArg,
                        Value::Mutable(id) => self.mutable_member(*id, None),
                        other if self.value_reaches_db_in_ctx(other) => {
                            Value::Reaching(Rc::new(vec![other.clone()]))
                        }
                        other if self.has_summary_arg(other) => Value::SummaryArg,
                        _ => Value::Unknown,
                    };
                    self.bind_pattern(&rest.argument, rest_val);
                }
            }
            BindingPattern::AssignmentPattern(p) => {
                let value = self.with_default(value, &p.right);
                self.bind_pattern(&p.left, value);
            }
        }
    }
    /// A parameter or binding with a default: `undefined` takes it; a key
    /// missing from a table may be `undefined` or not, so it is either, and
    /// whatever evaluating the default runs may not run.
    pub(crate) fn with_default(
        &mut self,
        value: Value<'a>,
        default: &'a Expression<'a>,
    ) -> Value<'a> {
        match value {
            Value::Undefined => self.eval(default),
            // Surely not `undefined`: the default does not run.
            Value::Null
            | Value::Bool(_)
            | Value::Num(_)
            | Value::Str(_)
            | Value::Template(_)
            | Value::Array(_)
            | Value::Object(_)
            | Value::Func(_)
            | Value::Class(_)
            | Value::Enum(_)
            | Value::Db(_)
            | Value::Delegate(..)
            | Value::Row(_)
            | Value::Rows { .. }
            | Value::Status(_)
            | Value::Count(_)
            | Value::WriteResult(_)
            | Value::Cond(_)
            | Value::Sql(_)
            | Value::Namespace => value,
            Value::Instance(ref i) if i.fields.is_some() || i.container => value,
            Value::CondObj(ref c) if c.all_objs_present() => value,
            // Maybe `undefined`: the default may run, and what it runs may not.
            maybe => {
                let mut taken = Value::Unknown;
                let ops = self.capture(|x| taken = x.eval(default));
                let site = self.site(default.span());
                self.emit_branch(ICond::Opaque, site, ops);
                // A missing key is either the default or not `undefined`, and
                // so is a value that may be a database handle; an input or an
                // unknown value already stands for any other value.
                match maybe {
                    Value::Missing if matches!(taken, Value::Array(_)) => {
                        Value::OneOf(Rc::new(vec![taken, Value::Missing]))
                    }
                    Value::Missing => self.merge(taken, Value::Missing),
                    Value::CondObj(_) => self.merge(taken, maybe),
                    // Each `undefined` among several values takes the default.
                    Value::OneOf(alts) => {
                        let alts: Vec<Value<'a>> = alts
                            .iter()
                            .map(|a| match a {
                                Value::Undefined => taken.clone(),
                                other => other.clone(),
                            })
                            .collect();
                        match callee_set(&alts) {
                            Some(set) => set,
                            // Some alternative may be anything, `undefined`
                            // too (#66 review round 2): the default may run.
                            None => {
                                let mut alts = alts;
                                alts.push(taken);
                                if alts.iter().any(|a| self.value_reaches_db_in_ctx(a)) {
                                    Value::Reaching(Rc::new(alts))
                                } else if alts.iter().any(|a| self.has_summary_arg(a)) {
                                    Value::SummaryArg
                                } else {
                                    Value::Unknown
                                }
                            }
                        }
                    }
                    other if self.value_reaches_db_in_ctx(&taken) => self.merge(taken, other),
                    other => {
                        let has_arg = self.has_summary_arg(&taken) || self.has_summary_arg(&other);
                        if let Some(m) = self.merge_mutables(&taken, &other) {
                            if has_arg && let Value::Mutable(id) = m {
                                self.taint_summary_arg_mutable(id);
                            }
                            m
                        } else if has_arg {
                            Value::SummaryArg
                        } else {
                            other
                        }
                    }
                }
            }
        }
    }
    /// Reading a property of a lookup by a missing key throws when it is
    /// `undefined` (and not when it is an `Object.prototype` member).
    pub(super) fn missing_may_throw(&mut self, object: &Value<'a>, span: Span) {
        if matches!(object, Value::Missing) {
            let site = self.site(span);
            self.emit_branch(ICond::Opaque, site.clone(), vec![IOp::Throw { site }]);
        }
    }
    /// Masks `value` as unknown, keeping it as `Reaching` if it may reach the database.
    pub(super) fn reaching_or_unknown(&mut self, value: Value<'a>) -> Value<'a> {
        if self.value_reaches_db_in_ctx(&value) {
            Value::Reaching(Rc::new(vec![value]))
        } else {
            Value::Unknown
        }
    }
    /// What a binding may be trusted to hold: a reassigned binding is opaque
    /// (or `Reaching` if any value it gets reaches the database), and so is
    /// an object or array that something may change.
    pub(crate) fn binding_value(
        &mut self,
        file: FileId,
        symbol: SymbolId,
        value: Value<'a>,
    ) -> Value<'a> {
        if self.is_mutated(file, symbol) && !self.is_straight_line_local(file, symbol) {
            self.make_dirty(&value);
            if self.value_reaches_db_in_ctx(&value) || self.assigned_values_reach_db(file, symbol) {
                return Value::Reaching(Rc::new(vec![value]));
            }
            if self.has_summary_arg(&value) {
                return Value::SummaryArg;
            }
            return Value::Unknown;
        }
        // An object or array (or a `OneOf` holding one) that something may change.
        // For local / parameter bindings that do not escape and when no
        // dynamic/prototype/symbol tampering exists, unrelated static property
        // writes in other files cannot alias or mutate this non-escaping value.
        let is_top_level = self.p.files[file]
            .semantic
            .scoping()
            .symbol_scope_id(symbol)
            == self.p.files[file].semantic.scoping().root_scope_id();
        let proto_tampered = self.writes.symbol_tampered || self.writes.writes_builtin("Object");
        let readonly_const_decl = is_top_level
            && !proto_tampered
            && !self.value_reaches_db_in_ctx(&value)
            && self.is_plain_value(&value)
            && self.is_readonly_const_decl(file, symbol);
        let readonly_const_table = readonly_const_decl
            || (is_top_level
                && !proto_tampered
                && matches!(&value, Value::Object(o) if !o.opaque && o.props.iter().all(|(_, v)| {
                    matches!(v, Value::Str(_))
                        || matches!(v, Value::Array(items) if items.iter().all(|i| matches!(i, Value::Str(_))))
                }))
                && self.is_readonly_const_table(file, symbol));
        let may_alias_external_write = |this: &Self, v: &Value<'a>| -> bool {
            !readonly_const_table && (is_top_level || proto_tampered) && this.object_may_change(v)
        };
        let single_use_linear = !is_top_level
            && self.is_plain_value_allow_opaque(&value)
            && nesting(&value) <= 1
            && self.is_single_use_linear(file, symbol);
        let array_safe = matches!(&value, Value::Array(_))
            || matches!(&value, Value::OneOf(alts) if !alts.is_empty()
                && alts.iter().any(|a| matches!(a, Value::Array(_)))
                && alts.iter().all(|a| matches!(a, Value::Array(_) | Value::Missing)));
        let push_or_ro_array = array_safe
            && !is_top_level
            && !proto_tampered
            && self.is_plain_value(&value)
            && self.is_local_push_or_readonly_array(file, symbol);
        let unstable = match &value {
            Value::OneOf(alts) => alts.iter().any(|a| {
                matches!(a, Value::Object(_) | Value::CondObj(_) | Value::Array(_))
                    && ((!single_use_linear
                        && !push_or_ro_array
                        && self.escapes(file, symbol, nesting(a)))
                        || (!push_or_ro_array && may_alias_external_write(self, a)))
            }),
            Value::Object(o) => {
                let safe_methods = self.this_free_object_methods(o);
                !readonly_const_table
                    && ((!single_use_linear
                        && self.escapes_with_safe_methods(
                            file,
                            symbol,
                            nesting(&value),
                            &safe_methods,
                        ))
                        || may_alias_external_write(self, &value))
            }
            Value::CondObj(_) => {
                (!single_use_linear && self.escapes(file, symbol, nesting(&value)))
                    || may_alias_external_write(self, &value)
            }
            Value::Array(_) => {
                !readonly_const_decl
                    && !single_use_linear
                    && !push_or_ro_array
                    && self.escapes(file, symbol, nesting(&value))
            }
            _ => false,
        };
        if unstable {
            // If an object's own top-level properties do not escape (`nest == 1`),
            // only its nested sub-containers (`nesting >= 1`) can be mutated:
            // preserve scalar properties and downgrade only nested sub-containers.
            if let Value::Object(ref o) = value
                && !may_alias_external_write(self, &value)
                && !self.value_reaches_db_in_ctx(&value)
                && !self.has_summary_arg(&value)
                && nesting(&value) >= 2
                && o.props.iter().any(|(_, v)| nesting(v) == 0)
                && !self.escapes_with_safe_methods(
                    file,
                    symbol,
                    1,
                    &self.this_free_object_methods(o),
                )
            {
                let mut props = Vec::with_capacity(o.props.len());
                for (k, v) in &o.props {
                    if nesting(v) == 0 {
                        props.push((k.clone(), v.clone()));
                    } else {
                        self.make_dirty(v);
                        let sub_id = self.fresh_mutable(file, symbol);
                        if self.value_has_sql(v) {
                            self.process_db.sql_containers.insert(sub_id);
                        }
                        if self.value_reaches_db_or_class(v) {
                            self.taint_class_mutable(sub_id);
                        }
                        self.link_nested_mutables(sub_id, v);
                        props.push((k.clone(), Value::Mutable(sub_id)));
                    }
                }
                return Value::Object(Rc::new(Obj {
                    props,
                    opaque: true,
                    absent: o.absent.clone(),
                }));
            }
            self.make_dirty(&value);
            if self.value_reaches_db_in_ctx(&value) {
                return Value::Reaching(Rc::new(vec![value]));
            }
            let id = self.fresh_mutable(file, symbol);
            if !is_top_level
                && let Value::Array(ref items) = value
                && items.len() <= 24
                && items.iter().all(|it| matches!(it, Value::Object(_)))
            {
                let mut dedup: Vec<Value<'a>> = Vec::new();
                for it in items.iter() {
                    if !dedup.iter().any(|e| e.same(it)) {
                        dedup.push(it.clone());
                    }
                }
                self.process_db.pushed_arrays.insert(id, Some(dedup));
            }
            if self.value_has_sql(&value) {
                self.process_db.sql_containers.insert(id);
            }
            let has_class = self.value_reaches_db_or_class(&value);
            if has_class {
                self.taint_class_mutable(id);
            }
            let has_arg = self.has_summary_arg(&value);
            if has_arg {
                self.taint_summary_arg_mutable(id);
            }
            self.link_nested_mutables(id, &value);
            if !is_top_level
                && !proto_tampered
                && !self.writes.builtin_proto_written
                && !has_class
                && !has_arg
                && let Value::Object(ref o) = value
            {
                let scalar_props: Vec<(String, Value<'a>)> = o
                    .props
                    .iter()
                    .filter(|(_, v)| is_tracked_scalar(v))
                    .cloned()
                    .collect();
                let closed_keys =
                    (!o.opaque).then(|| o.props.iter().map(|(k, _)| k.clone()).collect::<Vec<_>>());
                if !scalar_props.is_empty() || closed_keys.is_some() {
                    self.process_db.tracked_objs.insert(
                        id,
                        Some((
                            self.current_loop,
                            Rc::new(Obj {
                                props: scalar_props,
                                opaque: true,
                                absent: Vec::new(),
                            }),
                            closed_keys,
                        )),
                    );
                }
            }
            return Value::Mutable(id);
        }
        match &value {
            Value::Name(_) | Value::Row(_) if self.written_through(file, symbol) => {
                self.make_dirty(&value);
                Value::Unknown
            }
            Value::Instance(inst)
                if inst.fields.is_some()
                    && (self.written_through(file, symbol) || self.escapes(file, symbol, 1)) =>
            {
                let class = inst.class;
                let container = inst.container;
                let fields_plain = inst
                    .fields
                    .as_ref()
                    .is_some_and(|fs| fs.values().all(|fv| self.is_plain_value(fv)));
                if fields_plain
                    && self.is_plain_data_class(class)
                    && !self.is_single_use_linear(file, symbol)
                {
                    self.make_dirty(&value);
                    Value::Instance(Rc::new(Instance {
                        class,
                        fields: None,
                        container,
                    }))
                } else {
                    value
                }
            }
            _ => value,
        }
    }
    fn fresh_mutable(&mut self, file: FileId, symbol: SymbolId) -> u32 {
        let id = self.fresh_id();
        let scoping = self.p.files[file].semantic.scoping();
        if scoping.symbol_scope_id(symbol) == scoping.root_scope_id() {
            self.mutable_globals
                .entry(id)
                .or_default()
                .push((file, symbol));
        }
        id
    }
    pub(crate) fn invalidate_tracked_obj(&mut self, id: u32) {
        if let Some(slot) = self.process_db.tracked_objs.get_mut(&id) {
            *slot = None;
        }
    }
    pub(crate) fn invalidate_tracked_objs_in(&mut self, v: &Value<'a>) {
        if self.process_db.tracked_objs.is_empty() {
            return;
        }
        let mut ids = Vec::new();
        let mut visited = HashSet::new();
        self.collect_tracked_obj_ids(v, &mut ids, &mut visited);
        for id in ids {
            self.invalidate_tracked_obj(id);
        }
    }
    fn collect_tracked_obj_ids(
        &self,
        v: &Value<'a>,
        out: &mut Vec<u32>,
        visited: &mut HashSet<(u8, usize)>,
    ) {
        fn walk_cond<'a>(
            ex: &Extractor<'_, 'a>,
            c: &CondObj<'a>,
            out: &mut Vec<u32>,
            visited: &mut HashSet<(u8, usize)>,
        ) {
            if !visited.insert((1, std::ptr::from_ref(c) as usize)) {
                return;
            }
            match c {
                CondObj::Leaf(CondLeaf::Obj(o)) => {
                    if visited.insert((0, Rc::as_ptr(o) as usize)) {
                        for (_, val) in &o.props {
                            ex.collect_tracked_obj_ids(val, out, visited);
                        }
                    }
                }
                CondObj::Leaf(_) => {}
                CondObj::Branch {
                    then, otherwise, ..
                } => {
                    walk_cond(ex, then, out, visited);
                    walk_cond(ex, otherwise, out, visited);
                }
            }
        }
        match v {
            Value::Mutable(id) => {
                if self.process_db.tracked_objs.contains_key(id) {
                    out.push(*id);
                }
            }
            Value::Object(o) => {
                if visited.insert((0, Rc::as_ptr(o) as usize)) {
                    for (_, val) in &o.props {
                        self.collect_tracked_obj_ids(val, out, visited);
                    }
                }
            }
            Value::CondObj(c) => walk_cond(self, c, out, visited),
            Value::Array(items) => {
                if visited.insert((2, Rc::as_ptr(items) as usize)) {
                    for item in items.iter() {
                        self.collect_tracked_obj_ids(item, out, visited);
                    }
                }
            }
            Value::OneOf(items) => {
                if visited.insert((3, Rc::as_ptr(items) as usize)) {
                    for item in items.iter() {
                        self.collect_tracked_obj_ids(item, out, visited);
                    }
                }
            }
            Value::Reaching(items) => {
                if visited.insert((4, Rc::as_ptr(items) as usize)) {
                    for item in items.iter() {
                        self.collect_tracked_obj_ids(item, out, visited);
                    }
                }
            }
            Value::Func(f) => {
                if visited.insert((5, Rc::as_ptr(f) as usize)) {
                    for b in &f.bound {
                        self.collect_tracked_obj_ids(b, out, visited);
                    }
                    self.collect_tracked_obj_ids(&f.this, out, visited);
                    if let Some(env) = &f.env {
                        let referenced = func_referenced_symbols(self.p, f);
                        for (sym, val) in env.iter() {
                            if referenced.as_ref().is_none_or(|syms| syms.contains(sym)) {
                                self.collect_tracked_obj_ids(val, out, visited);
                            }
                        }
                    }
                }
            }
            Value::Instance(inst) => {
                if visited.insert((6, Rc::as_ptr(inst) as usize))
                    && let Some(fields) = &inst.fields
                {
                    for val in fields.values() {
                        self.collect_tracked_obj_ids(val, out, visited);
                    }
                }
            }
            _ => {}
        }
    }
    pub(crate) fn invalidate_pushed_array(&mut self, id: u32) {
        if let Some(slot) = self.process_db.pushed_arrays.get_mut(&id) {
            *slot = None;
        }
    }
    pub(crate) fn invalidate_pushed_arrays_in(&mut self, v: &Value<'a>) {
        if self.process_db.pushed_arrays.is_empty() {
            return;
        }
        let mut ids = Vec::new();
        let mut visited = HashSet::new();
        self.collect_pushed_array_ids(v, &mut ids, &mut visited);
        for id in ids {
            self.invalidate_pushed_array(id);
        }
    }
    fn collect_pushed_array_ids(
        &self,
        v: &Value<'a>,
        out: &mut Vec<u32>,
        visited: &mut HashSet<(u8, usize)>,
    ) {
        fn walk_cond<'a>(
            ex: &Extractor<'_, 'a>,
            c: &CondObj<'a>,
            out: &mut Vec<u32>,
            visited: &mut HashSet<(u8, usize)>,
        ) {
            if !visited.insert((1, std::ptr::from_ref(c) as usize)) {
                return;
            }
            match c {
                CondObj::Leaf(CondLeaf::Obj(o)) => {
                    if visited.insert((0, Rc::as_ptr(o) as usize)) {
                        for (_, val) in &o.props {
                            ex.collect_pushed_array_ids(val, out, visited);
                        }
                    }
                }
                CondObj::Leaf(_) => {}
                CondObj::Branch {
                    then, otherwise, ..
                } => {
                    walk_cond(ex, then, out, visited);
                    walk_cond(ex, otherwise, out, visited);
                }
            }
        }
        match v {
            Value::Mutable(id) => {
                if self.process_db.pushed_arrays.contains_key(id) {
                    out.push(*id);
                }
            }
            Value::Object(o) => {
                if visited.insert((0, Rc::as_ptr(o) as usize)) {
                    for (_, val) in &o.props {
                        self.collect_pushed_array_ids(val, out, visited);
                    }
                }
            }
            Value::CondObj(c) => walk_cond(self, c, out, visited),
            Value::Array(items) => {
                if visited.insert((2, Rc::as_ptr(items) as usize)) {
                    for item in items.iter() {
                        self.collect_pushed_array_ids(item, out, visited);
                    }
                }
            }
            Value::OneOf(items) => {
                if visited.insert((3, Rc::as_ptr(items) as usize)) {
                    for item in items.iter() {
                        self.collect_pushed_array_ids(item, out, visited);
                    }
                }
            }
            Value::Reaching(items) => {
                if visited.insert((4, Rc::as_ptr(items) as usize)) {
                    for item in items.iter() {
                        self.collect_pushed_array_ids(item, out, visited);
                    }
                }
            }
            Value::Func(f) => {
                if visited.insert((5, Rc::as_ptr(f) as usize)) {
                    for b in &f.bound {
                        self.collect_pushed_array_ids(b, out, visited);
                    }
                    self.collect_pushed_array_ids(&f.this, out, visited);
                    if let Some(env) = &f.env {
                        let referenced = func_referenced_symbols(self.p, f);
                        for (sym, val) in env.iter() {
                            if referenced.as_ref().is_none_or(|syms| syms.contains(sym)) {
                                self.collect_pushed_array_ids(val, out, visited);
                            }
                        }
                    }
                }
            }
            Value::Instance(inst) => {
                if visited.insert((6, Rc::as_ptr(inst) as usize))
                    && let Some(fields) = &inst.fields
                {
                    for val in fields.values() {
                        self.collect_pushed_array_ids(val, out, visited);
                    }
                }
            }
            _ => {}
        }
    }
    pub(super) fn link_mutable_pair(&mut self, a: u32, b: u32) {
        if a == b {
            return;
        }
        self.invalidate_pushed_array(a);
        self.invalidate_pushed_array(b);
        self.process_db
            .container_links
            .entry(a)
            .or_default()
            .push(b);
        self.process_db
            .container_links
            .entry(b)
            .or_default()
            .push(a);
        if self.process_db.class_containers.contains(&a) {
            self.taint_class_mutable(b);
        } else if self.process_db.class_containers.contains(&b) {
            self.taint_class_mutable(a);
        }
        if !self.summarizing.is_empty() {
            if self.summary_arg_containers.contains(&a) {
                self.taint_summary_arg_mutable(b);
            } else if self.summary_arg_containers.contains(&b) {
                self.taint_summary_arg_mutable(a);
            }
            if self.summary_escaped_mutables.contains(&a) {
                self.taint_summary_escaped_mutable(b);
            } else if self.summary_escaped_mutables.contains(&b) {
                self.taint_summary_escaped_mutable(a);
            }
        }
    }
    fn invalidate_local_mutable(&mut self, id: u32) {
        self.invalidate_pushed_array(id);
        self.invalidate_tracked_obj(id);
    }
    /// Marks `id` and every linked process-local mutable container as holding
    /// a DB-reaching class constructor without touching `shared_db` (#205).
    pub(crate) fn taint_class_mutable(&mut self, id: u32) {
        let mut stack = vec![id];
        while let Some(cur) = stack.pop() {
            if !self.process_db.class_containers.insert(cur) {
                continue;
            }
            self.invalidate_local_mutable(cur);
            if let Some(peers) = self.process_db.container_links.get(&cur) {
                stack.extend(peers.iter().copied());
            }
        }
    }
    fn link_nested_mutables(&mut self, parent: u32, value: &Value<'a>) {
        let children = collect_mutable_ids_dedup(std::slice::from_ref(value));
        for child in children {
            self.link_mutable_pair(parent, child);
        }
    }
    /// Preserves untainted `Value::Mutable` identities across merges/conditionals
    /// so mutating the merged value still taints every origin container (#73 R1 #1).
    pub(super) fn merge_mutables(&mut self, a: &Value<'a>, b: &Value<'a>) -> Option<Value<'a>> {
        self.merge_mutables_slice(std::slice::from_ref(a), std::slice::from_ref(b))
    }
    /// Same as [`Self::merge_mutables`] over two slices of values (#73 R2 #9b).
    pub(super) fn merge_mutables_slice(
        &mut self,
        a: &[Value<'a>],
        b: &[Value<'a>],
    ) -> Option<Value<'a>> {
        let mut ids = Vec::new();
        let mut visited = HashSet::new();
        for v in a.iter().chain(b.iter()) {
            collect_mutable_ids(v, &mut ids, &mut visited);
        }
        ids.sort_unstable();
        ids.dedup();
        match ids.as_slice() {
            [] => None,
            [single] => Some(Value::Mutable(*single)),
            many => {
                let merged = self.fresh_id();
                let mut any_sql = false;
                let mut any_class = false;
                let mut any_summary_arg = false;
                let mut any_summary_escaped = false;
                for &child in many {
                    if self.process_db.sql_containers.contains(&child) {
                        any_sql = true;
                    }
                    if self.process_db.class_containers.contains(&child) {
                        any_class = true;
                    }
                    if self.summary_arg_containers.contains(&child) {
                        any_summary_arg = true;
                    }
                    if self.summary_escaped_mutables.contains(&child) {
                        any_summary_escaped = true;
                    }
                    self.link_mutable_pair(merged, child);
                }
                if any_sql {
                    self.process_db.sql_containers.insert(merged);
                }
                if any_class {
                    self.taint_class_mutable(merged);
                }
                if any_summary_arg {
                    self.taint_summary_arg_mutable(merged);
                }
                if any_summary_escaped {
                    self.taint_summary_escaped_mutable(merged);
                }
                Some(Value::Mutable(merged))
            }
        }
    }
    /// Whether `v` holds a SQL fragment or a SQL-tainted mutable container (#100 R2 #1/#2).
    pub(super) fn value_has_sql(&self, v: &Value<'a>) -> bool {
        value_contains(v, &|x| {
            matches!(x, Value::Sql(_))
                || matches!(x, Value::Mutable(id) if self.process_db.sql_containers.contains(id))
        })
    }
    /// Marks `id` (and every linked nested container) as holding database access.
    pub(crate) fn taint_mutable(&mut self, id: u32, rhs: &Value<'a>) {
        let mut stack = vec![id];
        let mut visited = HashSet::new();
        while let Some(cur) = stack.pop() {
            if !visited.insert(cur) {
                continue;
            }
            self.process_db
                .container_sites
                .entry(cur)
                .or_default()
                .push(rhs.clone());
            self.process_db.containers.insert(cur);
            self.invalidate_pushed_array(cur);
            self.invalidate_local_mutable(cur);
            if let Some(globals) = self.mutable_globals.get(&cur).cloned() {
                for (file, sym) in globals {
                    self.shared_db.globals.insert((file, sym));
                }
            }
            if let Some(fields) = self.process_db.mutable_fields.get(&cur).cloned() {
                for (ckey, field, is_static) in fields {
                    match (field, is_static) {
                        (Some(k), false) => {
                            self.shared_db.fields.insert((ckey, k));
                        }
                        (None, false) => {
                            self.shared_db.any_field.insert(ckey);
                        }
                        (Some(k), true) => {
                            self.shared_db.static_fields.insert((ckey, k));
                        }
                        (None, true) => {
                            self.shared_db.any_static_field.insert(ckey);
                        }
                    }
                }
            }
            if let Some(props) = self.process_db.mutable_props.get(&cur).cloned() {
                for prop in props {
                    match prop {
                        Some(k) => {
                            self.process_db.written_props.insert(k.clone());
                            self.process_db.written_epoch += 1;
                            self.shared_db.props.insert(k);
                        }
                        None => {
                            self.process_db.written_any_prop = true;
                            self.process_db.written_epoch += 1;
                            self.shared_db.any_prop = true;
                        }
                    }
                }
            }
            if let Some(neighbors) = self.process_db.container_links.get(&cur).cloned() {
                stack.extend(neighbors);
            }
        }
    }
    /// Taints any `Value::Mutable` embedded inside `v` (used when an unknown
    /// call like `Object.assign(box, { d })` or `arr.push(d)` receives DB access).
    pub(crate) fn taint_mutables_in(&mut self, v: &Value<'a>, rhs: &Value<'a>) {
        let ids = collect_mutable_ids_dedup(std::slice::from_ref(v));
        for id in ids {
            self.taint_mutable(id, rhs);
        }
    }
    /// Propagates DB taint from an unknown call (`Object.assign`,
    /// `Object.defineProperty`, `Reflect.set`, `map.set`, `arr.push`, or an
    /// external mutator) into any target container, class instance, or unknown
    /// object passed alongside DB-reaching arguments (#73 R1 #9, R2 #2).
    pub(super) fn taint_unknown_call_targets(
        &mut self,
        member: Option<(&'a Expression<'a>, &str)>,
        arg_nodes: &'a [Argument<'a>],
        args: &[Value<'a>],
        receiver: Option<&Value<'a>>,
        db_arg: &Value<'a>,
        span: Span,
    ) {
        // Snapshot before `taint_mutables_in` marks argument containers in
        // `process_db.containers`, so receiver-only calls like
        // `this.cache.delete(opts)` do not self-report `args_reach_db = true`.
        let args_reach_db = args.iter().any(|a| self.value_reaches_db_in_ctx(a));
        for arg in args {
            self.taint_mutables_in(arg, db_arg);
        }
        if let Some(recv) = receiver {
            self.taint_mutables_in(recv, db_arg);
        }
        let is_builtin = |obj_expr: &'a Expression<'a>, name: &str| {
            self.is_global(obj_expr, name)
                || strip_parens(obj_expr)
                    .as_member_expression()
                    .and_then(|m| m.static_property_name())
                    .and_then(|n| n.as_str())
                    == Some(name)
        };
        let is_object_call = member.is_some_and(|(o, _)| is_builtin(o, "Object"));
        let is_reflect_call = member.is_some_and(|(o, _)| is_builtin(o, "Reflect"));
        let prop = member.map(|(_, p)| p);
        let has_spread = arg_nodes
            .iter()
            .any(|a| matches!(a, Argument::SpreadElement(_)));
        match prop {
            Some("assign")
                if is_object_call && (args.len() >= 2 || (has_spread && !args.is_empty())) =>
            {
                let mut named_keys: Vec<String> = Vec::new();
                let mut dynamic_source = args.len() < 2;
                for src in args.get(1..).unwrap_or(&[]) {
                    if !self.value_reaches_db_in_ctx(src) {
                        continue;
                    }
                    match src {
                        Value::Object(o) if !o.opaque => {
                            let props = o.props.clone();
                            for (k, v) in props {
                                if self.value_reaches_db_in_ctx(&v) {
                                    named_keys.push(k);
                                }
                            }
                        }
                        _ => {
                            dynamic_source = true;
                        }
                    }
                }
                if dynamic_source || !named_keys.is_empty() {
                    let keys = (!dynamic_source).then_some(named_keys.as_slice());
                    self.taint_builtin_target_arg(arg_nodes, args, 0, keys, db_arg, span);
                }
            }
            Some("defineProperty")
                if (is_object_call || is_reflect_call)
                    && (args.len() >= 2 || (has_spread && !args.is_empty())) =>
            {
                let writes_db =
                    has_spread || args.get(2).is_some_and(|d| self.value_reaches_db_in_ctx(d));
                if writes_db {
                    let key = match args.get(1) {
                        Some(Value::Str(s)) => Some(s.clone()),
                        Some(Value::Num(n)) if n.is_finite() => Some(js_num_key(*n)),
                        _ => None,
                    };
                    let keys_arr;
                    let keys = match key {
                        Some(k) => {
                            keys_arr = [k];
                            Some(keys_arr.as_slice())
                        }
                        None => None,
                    };
                    self.taint_builtin_target_arg(arg_nodes, args, 0, keys, db_arg, span);
                }
            }
            Some("set")
                if is_reflect_call && (args.len() >= 2 || (has_spread && !args.is_empty())) =>
            {
                let writes_db =
                    has_spread || args.get(2).is_some_and(|v| self.value_reaches_db_in_ctx(v));
                if writes_db {
                    let key = match args.get(1) {
                        Some(Value::Str(s)) => Some(s.clone()),
                        Some(Value::Num(n)) if n.is_finite() => Some(js_num_key(*n)),
                        _ => None,
                    };
                    let keys_arr;
                    let keys = match key {
                        Some(k) => {
                            keys_arr = [k];
                            Some(keys_arr.as_slice())
                        }
                        None => None,
                    };
                    self.taint_builtin_target_arg(arg_nodes, args, 0, keys, db_arg, span);
                    if args.len() > 3 || has_spread {
                        self.taint_builtin_target_arg(arg_nodes, args, 3, keys, db_arg, span);
                    }
                }
            }
            Some("defineProperties" | "setPrototypeOf")
                if (is_object_call || is_reflect_call) && !args.is_empty() =>
            {
                self.taint_builtin_target_arg(arg_nodes, args, 0, None, db_arg, span);
            }
            _ => {
                // Collection mutator on a receiver (`registry.set('order', d)`,
                // `this.map.set(...)`, `set.add(d)`, `list.push(d)`): taint the
                // receiver binding or `this.<field>` (#73 R2 #2a). Avoid tainting
                // framework routers (`router.post`, `app.use`) whose subsequent
                // unrelated calls (`app.listen`) do not read stored delegates.
                if let Some((obj_expr, method)) = member
                    && matches!(
                        method,
                        "set" | "add" | "push" | "unshift" | "splice" | "fill" | "copyWithin"
                    )
                    && let Some(recv) = receiver
                    && !matches!(recv, Value::Instance(_) | Value::Class(_))
                {
                    self.taint_expr_target(obj_expr, recv, args_reach_db, db_arg, span);
                    if !self.summarizing.is_empty() && args_reach_db {
                        self.taint_target_object(recv, None);
                    }
                }
                // Unknown function or aliased writer (`assign(this, { hidden: d })`,
                // `stash(globalMap, d)`): taint passed instances, classes, and
                // non-DB container bindings (#73 R2 #2b, #209).
                let mut any_needs_expr_target = false;
                for (i, arg) in args.iter().enumerate() {
                    let arg_expr = if has_spread {
                        None
                    } else {
                        arg_nodes.get(i).and_then(Argument::as_expression)
                    };
                    if self.taint_unknown_call_arg(arg, arg_expr, args_reach_db, db_arg, span) {
                        any_needs_expr_target = true;
                    }
                }
                if has_spread && any_needs_expr_target {
                    for arg_node in arg_nodes {
                        let expr = match arg_node {
                            Argument::SpreadElement(s) => &s.argument,
                            other => match other.as_expression() {
                                Some(e) => e,
                                None => continue,
                            },
                        };
                        self.taint_expr_target(expr, &Value::Unknown, args_reach_db, db_arg, span);
                    }
                }
            }
        }
    }
    /// Taints the target argument at evaluated index `idx` for explicit
    /// property-mutating built-ins (`Object.assign`, `Object.defineProperty`,
    /// `Reflect.set`, `Object.defineProperties`, `Object.setPrototypeOf`),
    /// accounting for spread index shifts and `Value::Mutable` merged with
    /// `Value::Unknown` / `Instance` / `Class` (#209).
    fn taint_builtin_target_arg(
        &mut self,
        arg_nodes: &'a [Argument<'a>],
        args: &[Value<'a>],
        idx: usize,
        keys: Option<&[String]>,
        db_arg: &Value<'a>,
        span: Span,
    ) {
        if let Some(target_val) = args.get(idx) {
            self.taint_target_object(target_val, keys);
        }
        let this_target = current_this_target(&self.frame().this);
        let mut visited_syms = HashSet::new();
        match expr_for_arg_index(arg_nodes, idx) {
            ArgExprLookup::Exact(expr) => {
                self.taint_expr_target_inner(
                    expr,
                    this_target,
                    TargetExprMode::Builtin {
                        keys,
                        spread_tuple: false,
                    },
                    true,
                    db_arg,
                    span,
                    &mut visited_syms,
                    0,
                );
            }
            ArgExprLookup::SpreadFallback(exprs) => {
                for expr in exprs {
                    self.taint_expr_target_inner(
                        expr,
                        this_target,
                        TargetExprMode::Builtin {
                            keys,
                            spread_tuple: true,
                        },
                        true,
                        db_arg,
                        span,
                        &mut visited_syms,
                        0,
                    );
                }
            }
            ArgExprLookup::None => {}
        }
    }
    /// Whether a `Value::Reaching(alts)` argument inside a detached summary can
    /// represent a mutable caller/escaped container rather than a pure DB
    /// function/delegate/nullish union (`cond ? () => prisma... : null`, #209).
    fn reaching_may_be_detached_target(
        &self,
        alts: &[Value<'a>],
        arg_expr: Option<&'a Expression<'a>>,
    ) -> bool {
        if alts.is_empty() {
            return true;
        }
        if let Some(expr) = arg_expr
            && let Some(root_id) = root_identifier(strip_parens(expr))
            && let Some(sym) = self.symbol_of(self.file(), root_id)
            && self
                .process_db
                .assigned_locals
                .contains_key(&(self.file(), sym))
        {
            return true;
        }
        alts.iter().any(|a| {
            value_contains(a, &|v| {
                matches!(
                    v,
                    Value::Unknown
                        | Value::SummaryArg
                        | Value::Name(_)
                        | Value::Row(_)
                        | Value::Cond(_)
                        | Value::Object(_)
                        | Value::CondObj(_)
                        | Value::Array(_)
                        | Value::Instance(_)
                        | Value::Class(_)
                ) || matches!(
                    v,
                    Value::Mutable(id)
                        if self.summary_arg_containers.contains(id)
                            || self.summary_escaped_mutables.contains(id)
                )
            })
        })
    }
    /// Taints one argument passed to a generic unknown call alongside DB access:
    /// - `Value::Instance(_)` / `Value::Class(_)` alternatives taint only that
    ///   class's fields / static fields via `taint_target_object(alt, None)`.
    /// - `Value::Mutable(id)` is already tainted by `taint_mutables_in` at the
    ///   top of `taint_unknown_call_targets`; inside a detached summary, if `id`
    ///   aliases a caller argument (`summary_arg_containers`) or escaped mutable
    ///   alongside a DB-reaching argument (`args_reach_db`), also promote via
    ///   `taint_target_object`, and still walk `arg_expr` so a `Mutable` merged
    ///   with `Unknown` (`flag ? localMut : globalMapB`) taints the unknown arm.
    /// - `Value::Reaching(alts)` recurses through its alternatives, walks
    ///   `arg_expr` (so reassigned/mixed targets taint their underlying globals),
    ///   and promotes via `taint_target_object` inside detached summaries only
    ///   when it can represent a caller/escaped target container (not a pure DB
    ///   `Func|Null` union).
    /// - `Value::SummaryArg` promotes inside detached summaries only when an
    ///   argument reaches DB (`args_reach_db`), keeping receiver-only calls
    ///   like `this.cache.delete(id)` clean.
    /// - `Value::Unknown | Value::Name(_) | Value::Row(_) | Value::Cond(_)`
    ///   alternatives do NOT call `taint_target_object` (which would flip global
    ///   `shared_db.any_prop = true`); instead they taint the argument
    ///   expression target via `taint_expr_target` (#209).
    fn taint_unknown_call_arg(
        &mut self,
        arg: &Value<'a>,
        arg_expr: Option<&'a Expression<'a>>,
        args_reach_db: bool,
        db_arg: &Value<'a>,
        span: Span,
    ) -> bool {
        let mut needs_expr_target = false;
        let mut stack = vec![arg.clone()];
        let mut seen: HashSet<(u8, usize)> = HashSet::new();
        while let Some(cur) = stack.pop() {
            match cur {
                Value::OneOf(alts) => {
                    if seen.insert((0, Rc::as_ptr(&alts) as usize)) {
                        for alt in alts.iter() {
                            stack.push(alt.clone());
                        }
                    }
                }
                Value::Reaching(alts) => {
                    if !self.summarizing.is_empty()
                        && self.reaching_may_be_detached_target(&alts, arg_expr)
                    {
                        self.taint_target_object(&Value::Reaching(alts.clone()), None);
                    }
                    needs_expr_target = true;
                    if seen.insert((1, Rc::as_ptr(&alts) as usize)) {
                        for alt in alts.iter() {
                            stack.push(alt.clone());
                        }
                    }
                }
                Value::Object(o) => {
                    if o.opaque {
                        needs_expr_target = true;
                    }
                    if seen.insert((2, Rc::as_ptr(&o) as usize)) {
                        for (_, v) in &o.props {
                            stack.push(v.clone());
                        }
                    }
                }
                Value::CondObj(c) => {
                    collect_cond_obj_values(&c, &mut stack, &mut seen);
                }
                Value::Array(items) => {
                    if seen.insert((4, Rc::as_ptr(&items) as usize)) {
                        for item in items.iter() {
                            stack.push(item.clone());
                        }
                    }
                }
                Value::Instance(_) | Value::Class(_) => {
                    self.taint_target_object(&cur, None);
                }
                Value::Mutable(id) => {
                    if !self.summarizing.is_empty()
                        && (self.summary_arg_containers.contains(&id)
                            || (args_reach_db && self.summary_escaped_mutables.contains(&id)))
                    {
                        self.taint_target_object(&cur, None);
                    }
                    needs_expr_target = true;
                }
                Value::SummaryArg => {
                    if !self.summarizing.is_empty() && args_reach_db {
                        self.taint_target_object(&cur, None);
                    }
                    needs_expr_target = true;
                }
                Value::Unknown | Value::Name(_) | Value::Row(_) | Value::Cond(_) => {
                    needs_expr_target = true;
                }
                _ => {}
            }
        }
        if needs_expr_target && let Some(expr) = arg_expr {
            self.taint_expr_target(expr, arg, args_reach_db, db_arg, span);
        }
        needs_expr_target
    }
    /// Taints a receiver/argument expression (`registry`, `this.map`, `ns.box`,
    /// compound conditionals/logicals/sequences, or local aliases thereof)
    /// mutated by an unknown call such as `registry.set('k', d)` or
    /// `stash(cond ? globalA : globalB, d)` (#209).
    fn taint_expr_target(
        &mut self,
        expr: &'a Expression<'a>,
        val: &Value<'a>,
        args_reach_db: bool,
        db_arg: &Value<'a>,
        span: Span,
    ) {
        if matches!(val, Value::Instance(_) | Value::Class(_)) {
            return;
        }
        let this_target = current_this_target(&self.frame().this);
        let mut visited_syms = HashSet::new();
        self.taint_expr_target_inner(
            expr,
            this_target,
            TargetExprMode::Generic,
            args_reach_db,
            db_arg,
            span,
            &mut visited_syms,
            0,
        );
    }
    /// Purely evaluates an identifier / `this` / member chain (including
    /// namespace import exports `ns.export`) without emitting IR ops or
    /// invoking calls, so `taint_expr_target_inner` can skip DB handles and
    /// primitives and accurately taint `Value::Instance` / `Value::Class`
    /// leaves merged with `Value::Unknown` (#209).
    fn eval_member_chain_pure(
        &mut self,
        expr: &'a Expression<'a>,
        this_target: Option<(ClassRef<'a>, bool)>,
    ) -> Value<'a> {
        self.pure += 1;
        let v = self.eval_member_chain_pure_inner(expr, this_target, 0);
        self.pure -= 1;
        v
    }
    fn eval_namespace_export_pure(
        &mut self,
        obj_expr: &'a Expression<'a>,
        key: &str,
    ) -> Option<Value<'a>> {
        let Expression::Identifier(id) = strip_parens(obj_expr) else {
            return None;
        };
        let file = self.file();
        let sym = self.symbol_of(file, id)?;
        let import = self.p.files[file].imports.get(&sym)?;
        if !matches!(import.name, crate::project::ImportName::Namespace) {
            return None;
        }
        let target = self.p.resolve(file, &import.specifier)?;
        Some(self.export_value_of(target, key))
    }
    fn eval_member_chain_pure_inner(
        &mut self,
        expr: &'a Expression<'a>,
        this_target: Option<(ClassRef<'a>, bool)>,
        depth: u8,
    ) -> Value<'a> {
        if depth > 12 {
            return Value::Unknown;
        }
        match strip_parens(expr) {
            Expression::ThisExpression(_) => {
                let frame_this = &self.frame().this;
                if current_this_target(frame_this).map(|(c, s)| (c.key(), s))
                    == this_target.map(|(c, s)| (c.key(), s))
                {
                    frame_this.clone()
                } else {
                    match this_target {
                        Some((class, false)) => Value::Instance(Rc::new(Instance {
                            class,
                            fields: None,
                            container: true,
                        })),
                        Some((class, true)) => Value::Class(class),
                        None => Value::Unknown,
                    }
                }
            }
            Expression::Identifier(id) => self.lookup(id),
            Expression::StaticMemberExpression(m) => {
                if let Some(v) =
                    self.eval_namespace_export_pure(&m.object, m.property.name.as_str())
                {
                    return v;
                }
                let obj = self.eval_member_chain_pure_inner(&m.object, this_target, depth + 1);
                self.member(&obj, m.property.name.as_str())
            }
            Expression::PrivateFieldExpression(m) => {
                let obj = self.eval_member_chain_pure_inner(&m.object, this_target, depth + 1);
                let key = format!("#{}", m.field.name);
                self.member(&obj, &key)
            }
            Expression::ComputedMemberExpression(m) => {
                if let Expression::StringLiteral(s) = strip_parens(&m.expression)
                    && let Some(k) = s.value.as_str()
                    && let Some(v) = self.eval_namespace_export_pure(&m.object, k)
                {
                    return v;
                }
                let obj = self.eval_member_chain_pure_inner(&m.object, this_target, depth + 1);
                match strip_parens(&m.expression) {
                    Expression::StringLiteral(s) => s
                        .value
                        .as_str()
                        .map_or(Value::Unknown, |k| self.member(&obj, k)),
                    _ => Value::Unknown,
                }
            }
            Expression::ChainExpression(c) => match &c.expression {
                ChainElement::StaticMemberExpression(m) => {
                    if let Some(v) =
                        self.eval_namespace_export_pure(&m.object, m.property.name.as_str())
                    {
                        return v;
                    }
                    let obj = self.eval_member_chain_pure_inner(&m.object, this_target, depth + 1);
                    self.member(&obj, m.property.name.as_str())
                }
                ChainElement::PrivateFieldExpression(m) => {
                    let obj = self.eval_member_chain_pure_inner(&m.object, this_target, depth + 1);
                    let key = format!("#{}", m.field.name);
                    self.member(&obj, &key)
                }
                ChainElement::ComputedMemberExpression(m) => {
                    if let Expression::StringLiteral(s) = strip_parens(&m.expression)
                        && let Some(k) = s.value.as_str()
                        && let Some(v) = self.eval_namespace_export_pure(&m.object, k)
                    {
                        return v;
                    }
                    let obj = self.eval_member_chain_pure_inner(&m.object, this_target, depth + 1);
                    match strip_parens(&m.expression) {
                        Expression::StringLiteral(s) => s
                            .value
                            .as_str()
                            .map_or(Value::Unknown, |k| self.member(&obj, k)),
                        _ => Value::Unknown,
                    }
                }
                ChainElement::TSNonNullExpression(t) => {
                    self.eval_member_chain_pure_inner(&t.expression, this_target, depth + 1)
                }
                ChainElement::CallExpression(_) => Value::Unknown,
            },
            _ => Value::Unknown,
        }
    }
    /// Whether the root of a member chain (`this.prisma.order` -> `this.prisma`,
    /// `prisma.order` -> `prisma`, `ns.modulePrisma.order` -> `ns.modulePrisma`)
    /// is a DB handle, model delegate, or data-access namespace that must never
    /// be tainted as a mutated container target (#209).
    fn member_chain_root_is_db(
        &mut self,
        expr: &'a Expression<'a>,
        this_target: Option<(ClassRef<'a>, bool)>,
    ) -> bool {
        let is_db_handle = |v: &Value<'a>| match v {
            Value::Db(_) | Value::Delegate(..) | Value::Namespace => true,
            Value::Reaching(alts) => {
                !alts.is_empty()
                    && alts
                        .iter()
                        .all(|a| matches!(a, Value::Db(_) | Value::Delegate(..) | Value::Namespace))
            }
            _ => false,
        };
        let mut cur = strip_parens(expr);
        let mut last_member: Option<&'a Expression<'a>> = None;
        loop {
            match cur {
                Expression::Identifier(id) => {
                    let v = self.eval_member_chain_pure(cur, this_target);
                    if is_db_handle(&v) {
                        return true;
                    }
                    if let Some(m) = last_member
                        && let Some(sym) = self.symbol_of(self.file(), id)
                        && self.p.files[self.file()]
                            .imports
                            .get(&sym)
                            .is_some_and(|imp| {
                                matches!(imp.name, crate::project::ImportName::Namespace)
                            })
                    {
                        let mv = self.eval_member_chain_pure(m, this_target);
                        return is_db_handle(&mv);
                    }
                    return false;
                }
                Expression::ThisExpression(_) => {
                    let Some(m) = last_member else {
                        return false;
                    };
                    let v = self.eval_member_chain_pure(m, this_target);
                    return is_db_handle(&v);
                }
                Expression::StaticMemberExpression(m) => {
                    last_member = Some(cur);
                    cur = strip_parens(&m.object);
                }
                Expression::PrivateFieldExpression(m) => {
                    last_member = Some(cur);
                    cur = strip_parens(&m.object);
                }
                Expression::ComputedMemberExpression(m) => {
                    last_member = Some(cur);
                    cur = strip_parens(&m.object);
                }
                Expression::ChainExpression(c) => match &c.expression {
                    ChainElement::StaticMemberExpression(m) => {
                        last_member = Some(cur);
                        cur = strip_parens(&m.object);
                    }
                    ChainElement::PrivateFieldExpression(m) => {
                        last_member = Some(cur);
                        cur = strip_parens(&m.object);
                    }
                    ChainElement::ComputedMemberExpression(m) => {
                        last_member = Some(cur);
                        cur = strip_parens(&m.object);
                    }
                    ChainElement::TSNonNullExpression(t) => {
                        cur = strip_parens(&t.expression);
                    }
                    ChainElement::CallExpression(_) => return false,
                },
                _ => return false,
            }
        }
    }
    /// Taints any `Value::Instance` or `Value::Class` directly in `v` (or inside
    /// a `Value::OneOf`). Returns `true` when every alternative of `v` was an
    /// `Instance`, `Class`, `Null`, or `Undefined` (so no holder field/binding
    /// needs to be over-tainted).
    fn taint_leaf_instances_and_classes(&mut self, v: &Value<'a>, keys: Option<&[String]>) -> bool {
        match v {
            Value::Instance(_) | Value::Class(_) => {
                self.taint_target_object(v, keys);
                true
            }
            Value::OneOf(alts) => {
                let alts = alts.clone();
                let mut all_handled = true;
                let mut saw_target = false;
                for alt in alts.iter() {
                    if matches!(alt, Value::Null | Value::Undefined) {
                        continue;
                    }
                    if self.taint_leaf_instances_and_classes(alt, keys) {
                        saw_target = true;
                    } else {
                        all_handled = false;
                    }
                }
                saw_target && all_handled
            }
            _ => false,
        }
    }
    /// Propagates mutation of an inlined helper's `FormalParameter` back to any
    /// live caller frame local or captured closure `env` binding holding an
    /// aliasing `Name`/`Row`, or falls back to process-local `written_any_prop`
    /// for opaque unknown targets (#209).
    fn taint_caller_frames_for_param(
        &mut self,
        leaf_val: &Value<'a>,
        args_reach_db: bool,
        db_arg: &Value<'a>,
    ) {
        if self.frames.len() <= 1 {
            return;
        }
        let caller_end = self.frames.len() - 1;
        let reaching = Value::Reaching(Rc::new(vec![db_arg.clone()]));
        let mut to_record: Vec<(FileId, SymbolId)> = Vec::new();
        for frame in &mut self.frames[..caller_end] {
            for (&sym, val) in &mut frame.locals {
                if !matches!(val, Value::Reaching(_)) && value_aliases_name_or_row(val, leaf_val) {
                    *val = reaching.clone();
                    to_record.push((frame.file, sym));
                }
            }
            if let Some(env) = &frame.env {
                for (&sym, val) in env.iter() {
                    if !matches!(val, Value::Reaching(_))
                        && value_aliases_name_or_row(val, leaf_val)
                    {
                        to_record.push((frame.file, sym));
                    }
                }
            }
        }
        for key in to_record {
            self.process_db
                .assigned_locals
                .entry(key)
                .or_default()
                .push(db_arg.clone());
        }
        // Any pre-read sub-property or alias in the caller frame may have
        // collapsed to `Value::Unknown` (e.g. under `writes.writes(...)` /
        // dynamic writes); mark process-local `written_any_prop` without
        // touching global `shared_db.any_prop`.
        if args_reach_db {
            self.process_db.written_any_prop = true;
            self.process_db.written_epoch += 1;
        }
    }
    #[allow(clippy::too_many_arguments)]
    fn taint_expr_target_inner(
        &mut self,
        expr: &'a Expression<'a>,
        this_target: Option<(ClassRef<'a>, bool)>,
        mode: TargetExprMode<'_>,
        args_reach_db: bool,
        db_arg: &Value<'a>,
        span: Span,
        visited_syms: &mut HashSet<(FileId, SymbolId)>,
        depth: u8,
    ) {
        if depth > 8 {
            return;
        }
        let expr = strip_parens(expr);
        if matches!(expr, Expression::ThisExpression(_)) {
            if let Some((class, is_static)) = this_target {
                let target = if is_static {
                    Value::Class(class)
                } else {
                    Value::Instance(Rc::new(Instance {
                        class,
                        fields: None,
                        container: true,
                    }))
                };
                self.taint_target_object(&target, mode.keys());
            }
            return;
        }
        let is_ident_root = root_identifier(expr)
            .is_some_and(|root_id| self.symbol_of(self.file(), root_id).is_some());
        let this_field = (!is_ident_root)
            .then(|| root_this_field_for_target(expr, this_target))
            .flatten();
        if is_ident_root || this_field.is_some() {
            if self.member_chain_root_is_db(expr, this_target) {
                return;
            }
            let leaf_val = self.eval_member_chain_pure(expr, this_target);
            if is_non_target_leaf_value(&leaf_val, mode.is_builtin()) {
                return;
            }
            if self.taint_leaf_instances_and_classes(&leaf_val, mode.keys()) {
                return;
            }
            if let TargetExprMode::Builtin { keys, .. } = mode
                && matches!(
                    leaf_val,
                    Value::Unknown
                        | Value::SummaryArg
                        | Value::Name(_)
                        | Value::Row(_)
                        | Value::Cond(_)
                )
            {
                self.taint_target_object(&leaf_val, keys);
            }
            // Walk enclosing member prefixes (`this.holder.nested.map`,
            // `@Optional()` `this.holder?.map`) so any `Instance` / `Class` /
            // `OneOf` DI holder has its accessed field tainted across
            // controllers without over-tainting the enclosing controller's field
            // holding the service (#209).
            let mut tainted_holder_field = false;
            let mut cur_member = expr;
            while let Some((parent_expr, prop_key)) = immediate_member_parent(cur_member) {
                if matches!(strip_parens(parent_expr), Expression::ThisExpression(_)) {
                    break;
                }
                let parent_val = self.eval_member_chain_pure(parent_expr, this_target);
                let key_arr;
                let parent_keys = match prop_key {
                    Some(k) => {
                        key_arr = [k];
                        Some(key_arr.as_slice())
                    }
                    None => None,
                };
                if self.taint_leaf_instances_and_classes(&parent_val, parent_keys) {
                    tainted_holder_field = true;
                    break;
                }
                cur_member = parent_expr;
            }
            if let Some(root_id) = root_identifier(expr)
                && let Some(sym) = self.symbol_of(self.file(), root_id)
            {
                let file = self.file();
                let scoping = self.p.files[file].semantic.scoping();
                if scoping.symbol_scope_id(sym) == scoping.root_scope_id() {
                    let is_ns = self.p.files[file].imports.get(&sym).is_some_and(|imp| {
                        matches!(imp.name, crate::project::ImportName::Namespace)
                    });
                    if is_ns {
                        if !self.record_namespace_member_write(file, sym, expr) {
                            self.record_binding_db_write(root_id, db_arg, span);
                        }
                    } else if mode.is_builtin() || !self.is_readonly_const_global(file, root_id) {
                        self.record_binding_db_write(root_id, db_arg, span);
                    }
                } else {
                    self.record_binding_db_write(root_id, db_arg, span);
                    if matches!(
                        self.p.files[file].semantic.symbol_declaration(sym).kind(),
                        oxc_ast::AstKind::FormalParameter(_)
                    ) {
                        self.taint_caller_frames_for_param(&leaf_val, args_reach_db, db_arg);
                    }
                    if visited_syms.insert((file, sym)) {
                        self.taint_local_alias_origins(
                            file,
                            sym,
                            mode,
                            args_reach_db,
                            db_arg,
                            span,
                            visited_syms,
                            depth + 1,
                        );
                    }
                }
                return;
            }
            if !tainted_holder_field && let Some((class, is_static, field)) = this_field {
                match (field, is_static) {
                    (Some(f), false) => {
                        self.shared_db.fields.insert((class.key(), f));
                    }
                    (None, false) => {
                        self.shared_db.any_field.insert(class.key());
                    }
                    (Some(f), true) => {
                        self.shared_db.static_fields.insert((class.key(), f));
                    }
                    (None, true) => {
                        self.shared_db.any_static_field.insert(class.key());
                    }
                }
                return;
            }
            return;
        }
        match expr {
            Expression::ConditionalExpression(c) => {
                self.taint_expr_target_inner(
                    &c.consequent,
                    this_target,
                    mode,
                    args_reach_db,
                    db_arg,
                    span,
                    visited_syms,
                    depth + 1,
                );
                self.taint_expr_target_inner(
                    &c.alternate,
                    this_target,
                    mode,
                    args_reach_db,
                    db_arg,
                    span,
                    visited_syms,
                    depth + 1,
                );
            }
            Expression::LogicalExpression(l) => {
                // In JS, `a && b` only yields `a` when `a` is falsy (never an
                // object), so only `b` can be a mutable target for `&&`.
                if !matches!(l.operator, LogicalOperator::And) {
                    self.taint_expr_target_inner(
                        &l.left,
                        this_target,
                        mode,
                        args_reach_db,
                        db_arg,
                        span,
                        visited_syms,
                        depth + 1,
                    );
                }
                self.taint_expr_target_inner(
                    &l.right,
                    this_target,
                    mode,
                    args_reach_db,
                    db_arg,
                    span,
                    visited_syms,
                    depth + 1,
                );
            }
            Expression::SequenceExpression(s) => {
                if let Some(last) = s.expressions.last() {
                    self.taint_expr_target_inner(
                        last,
                        this_target,
                        mode,
                        args_reach_db,
                        db_arg,
                        span,
                        visited_syms,
                        depth + 1,
                    );
                }
            }
            Expression::AwaitExpression(a) => {
                self.taint_expr_target_inner(
                    &a.argument,
                    this_target,
                    mode,
                    args_reach_db,
                    db_arg,
                    span,
                    visited_syms,
                    depth + 1,
                );
            }
            Expression::AssignmentExpression(a) => {
                self.taint_assignment_target_expr(
                    &a.left,
                    this_target,
                    mode,
                    args_reach_db,
                    db_arg,
                    span,
                    visited_syms,
                    depth + 1,
                );
                self.taint_expr_target_inner(
                    &a.right,
                    this_target,
                    mode,
                    args_reach_db,
                    db_arg,
                    span,
                    visited_syms,
                    depth + 1,
                );
            }
            Expression::ArrayExpression(arr) if mode.walks_array() => {
                let elem_mode = mode.for_array_element();
                for elem in &arr.elements {
                    match elem {
                        oxc_ast::ast::ArrayExpressionElement::SpreadElement(s) => {
                            self.taint_expr_target_inner(
                                &s.argument,
                                this_target,
                                mode,
                                args_reach_db,
                                db_arg,
                                span,
                                visited_syms,
                                depth + 1,
                            );
                        }
                        other => {
                            if let Some(e) = other.as_expression() {
                                self.taint_expr_target_inner(
                                    e,
                                    this_target,
                                    elem_mode,
                                    args_reach_db,
                                    db_arg,
                                    span,
                                    visited_syms,
                                    depth + 1,
                                );
                            }
                        }
                    }
                }
            }
            Expression::ObjectExpression(obj) if !mode.is_builtin() => {
                for prop in &obj.properties {
                    match prop {
                        ObjectPropertyKind::ObjectProperty(p) => {
                            self.taint_expr_target_inner(
                                &p.value,
                                this_target,
                                mode,
                                args_reach_db,
                                db_arg,
                                span,
                                visited_syms,
                                depth + 1,
                            );
                        }
                        ObjectPropertyKind::SpreadProperty(s) => {
                            self.taint_expr_target_inner(
                                &s.argument,
                                this_target,
                                mode,
                                args_reach_db,
                                db_arg,
                                span,
                                visited_syms,
                                depth + 1,
                            );
                        }
                        ObjectPropertyKind::MethodProperty(_) => {}
                    }
                }
            }
            Expression::StaticMemberExpression(m) => {
                self.taint_expr_target_inner(
                    &m.object,
                    this_target,
                    mode,
                    args_reach_db,
                    db_arg,
                    span,
                    visited_syms,
                    depth + 1,
                );
            }
            Expression::ComputedMemberExpression(m) => {
                self.taint_expr_target_inner(
                    &m.object,
                    this_target,
                    mode,
                    args_reach_db,
                    db_arg,
                    span,
                    visited_syms,
                    depth + 1,
                );
            }
            Expression::PrivateFieldExpression(m) => {
                self.taint_expr_target_inner(
                    &m.object,
                    this_target,
                    mode,
                    args_reach_db,
                    db_arg,
                    span,
                    visited_syms,
                    depth + 1,
                );
            }
            Expression::ChainExpression(c) => match &c.expression {
                ChainElement::StaticMemberExpression(m) => {
                    self.taint_expr_target_inner(
                        &m.object,
                        this_target,
                        mode,
                        args_reach_db,
                        db_arg,
                        span,
                        visited_syms,
                        depth + 1,
                    );
                }
                ChainElement::ComputedMemberExpression(m) => {
                    self.taint_expr_target_inner(
                        &m.object,
                        this_target,
                        mode,
                        args_reach_db,
                        db_arg,
                        span,
                        visited_syms,
                        depth + 1,
                    );
                }
                ChainElement::PrivateFieldExpression(m) => {
                    self.taint_expr_target_inner(
                        &m.object,
                        this_target,
                        mode,
                        args_reach_db,
                        db_arg,
                        span,
                        visited_syms,
                        depth + 1,
                    );
                }
                ChainElement::TSNonNullExpression(t) => {
                    self.taint_expr_target_inner(
                        &t.expression,
                        this_target,
                        mode,
                        args_reach_db,
                        db_arg,
                        span,
                        visited_syms,
                        depth + 1,
                    );
                }
                ChainElement::CallExpression(_) => {}
            },
            _ => {}
        }
    }
    /// Follows a local alias (`const target = cond ? globalA : globalB;`,
    /// `let target; target = this.cacheA;`, `for (const c of globalCaches)`,
    /// destructuring/parameter defaults, or closure-captured `this.<field>`) so
    /// passing the alias to an unknown mutator alongside DB access still taints
    /// its underlying global or `this.<field>` targets without flipping global
    /// `shared_db.any_prop` (#209).
    #[allow(clippy::too_many_arguments)]
    fn taint_local_alias_origins(
        &mut self,
        file: FileId,
        sym: SymbolId,
        mode: TargetExprMode<'_>,
        args_reach_db: bool,
        db_arg: &Value<'a>,
        span: Span,
        visited_syms: &mut HashSet<(FileId, SymbolId)>,
        depth: u8,
    ) {
        if depth > 8 {
            return;
        }
        let semantic = &self.p.files[file].semantic;
        let decl = semantic.symbol_declaration(sym);
        let owner_this = self
            .frames
            .iter()
            .rev()
            .find_map(|f| {
                (f.file == file && f.locals.contains_key(&sym))
                    .then(|| current_this_target(&f.this))
            })
            .flatten()
            .or_else(|| enclosing_class_for_node(file, semantic, decl.id()));
        let mut sources: Vec<&'a Expression<'a>> = Vec::new();
        match decl.kind() {
            oxc_ast::AstKind::VariableDeclarator(d) => {
                collect_binding_defaults(&d.id, sym, &mut sources);
                if let Some(init) = &d.init {
                    sources.push(init);
                } else if let Some(grand) = semantic.nodes().ancestors(decl.id()).nth(2)
                    && let oxc_ast::AstKind::ForOfStatement(f) = grand.kind()
                    && f.left.span().contains_inclusive(d.span)
                {
                    sources.push(&f.right);
                }
            }
            oxc_ast::AstKind::FormalParameter(p) => {
                if let Some(init) = &p.initializer {
                    sources.push(init);
                }
                collect_binding_defaults(&p.pattern, sym, &mut sources);
            }
            _ => {}
        }
        if self.is_mutated(file, sym) {
            for r in semantic
                .scoping()
                .get_resolved_references(sym)
                .filter(|r| r.is_write())
            {
                let ref_span = semantic.nodes().kind(r.node_id()).span();
                for ancestor in semantic.nodes().ancestors(r.node_id()).take(12) {
                    match ancestor.kind() {
                        oxc_ast::AstKind::UpdateExpression(_) => break,
                        oxc_ast::AstKind::AssignmentExpression(a) => {
                            if a.left.span().contains_inclusive(ref_span) {
                                sources.push(&a.right);
                            }
                            break;
                        }
                        oxc_ast::AstKind::ForOfStatement(f) => {
                            if f.left.span().contains_inclusive(ref_span) {
                                sources.push(&f.right);
                            }
                            break;
                        }
                        oxc_ast::AstKind::ExpressionStatement(_)
                        | oxc_ast::AstKind::BlockStatement(_)
                        | oxc_ast::AstKind::Function(_)
                        | oxc_ast::AstKind::ArrowFunctionExpression(_) => break,
                        _ => {}
                    }
                }
            }
        }
        for src in sources {
            match strip_parens(src) {
                Expression::ObjectExpression(_) if mode.is_builtin() => continue,
                Expression::ArrayExpression(_) if !mode.walks_array() => continue,
                _ => {}
            }
            self.taint_expr_target_inner(
                src,
                owner_this,
                mode,
                args_reach_db,
                db_arg,
                span,
                visited_syms,
                depth,
            );
        }
    }
    #[allow(clippy::too_many_arguments)]
    fn taint_assignment_target_expr(
        &mut self,
        target: &'a AssignmentTarget<'a>,
        this_target: Option<(ClassRef<'a>, bool)>,
        mode: TargetExprMode<'_>,
        args_reach_db: bool,
        db_arg: &Value<'a>,
        span: Span,
        visited_syms: &mut HashSet<(FileId, SymbolId)>,
        depth: u8,
    ) {
        if depth > 8 {
            return;
        }
        match target {
            AssignmentTarget::AssignmentTargetIdentifier(id) => {
                if self.symbol_of(self.file(), id).is_some() {
                    self.record_binding_db_write(id, db_arg, span);
                    let file = self.file();
                    if let Some(sym) = self.symbol_of(file, id) {
                        let scoping = self.p.files[file].semantic.scoping();
                        if scoping.symbol_scope_id(sym) != scoping.root_scope_id()
                            && visited_syms.insert((file, sym))
                        {
                            self.taint_local_alias_origins(
                                file,
                                sym,
                                mode,
                                args_reach_db,
                                db_arg,
                                span,
                                visited_syms,
                                depth + 1,
                            );
                        }
                    }
                }
            }
            AssignmentTarget::StaticMemberExpression(s) => {
                if let Some((class, is_static)) = this_target
                    && matches!(strip_parens(&s.object), Expression::ThisExpression(_))
                {
                    let key = (class.key(), s.property.name.as_str().to_owned());
                    if is_static {
                        self.shared_db.static_fields.insert(key);
                    } else {
                        self.shared_db.fields.insert(key);
                    }
                    return;
                }
                if let Expression::Identifier(id) = strip_parens(&s.object)
                    && let Some(sym) = self.symbol_of(self.file(), id)
                {
                    let file = self.file();
                    if self.record_namespace_export_by_name(file, sym, s.property.name.as_str()) {
                        return;
                    }
                }
                self.taint_expr_target_inner(
                    &s.object,
                    this_target,
                    mode,
                    args_reach_db,
                    db_arg,
                    span,
                    visited_syms,
                    depth + 1,
                );
            }
            AssignmentTarget::PrivateFieldExpression(p) => {
                if let Some((class, is_static)) = this_target
                    && matches!(strip_parens(&p.object), Expression::ThisExpression(_))
                {
                    let key = (class.key(), format!("#{}", p.field.name));
                    if is_static {
                        self.shared_db.static_fields.insert(key);
                    } else {
                        self.shared_db.fields.insert(key);
                    }
                    return;
                }
                self.taint_expr_target_inner(
                    &p.object,
                    this_target,
                    mode,
                    args_reach_db,
                    db_arg,
                    span,
                    visited_syms,
                    depth + 1,
                );
            }
            AssignmentTarget::ComputedMemberExpression(c) => {
                if let Some((class, is_static)) = this_target
                    && matches!(strip_parens(&c.object), Expression::ThisExpression(_))
                {
                    if let Expression::StringLiteral(s) = strip_parens(&c.expression)
                        && let Some(field) = s.value.as_str()
                    {
                        let key = (class.key(), field.to_owned());
                        if is_static {
                            self.shared_db.static_fields.insert(key);
                        } else {
                            self.shared_db.fields.insert(key);
                        }
                        return;
                    }
                    if is_static {
                        self.shared_db.any_static_field.insert(class.key());
                    } else {
                        self.shared_db.any_field.insert(class.key());
                    }
                    return;
                }
                if let Expression::Identifier(id) = strip_parens(&c.object)
                    && let Some(sym) = self.symbol_of(self.file(), id)
                    && let Expression::StringLiteral(s) = strip_parens(&c.expression)
                    && let Some(name) = s.value.as_str()
                {
                    let file = self.file();
                    if self.record_namespace_export_by_name(file, sym, name) {
                        return;
                    }
                }
                self.taint_expr_target_inner(
                    &c.object,
                    this_target,
                    mode,
                    args_reach_db,
                    db_arg,
                    span,
                    visited_syms,
                    depth + 1,
                );
            }
            AssignmentTarget::TSAsExpression(t) => self.taint_expr_target_inner(
                &t.expression,
                this_target,
                mode,
                args_reach_db,
                db_arg,
                span,
                visited_syms,
                depth + 1,
            ),
            AssignmentTarget::TSSatisfiesExpression(t) => self.taint_expr_target_inner(
                &t.expression,
                this_target,
                mode,
                args_reach_db,
                db_arg,
                span,
                visited_syms,
                depth + 1,
            ),
            AssignmentTarget::TSNonNullExpression(t) => self.taint_expr_target_inner(
                &t.expression,
                this_target,
                mode,
                args_reach_db,
                db_arg,
                span,
                visited_syms,
                depth + 1,
            ),
            AssignmentTarget::TSTypeAssertion(t) => self.taint_expr_target_inner(
                &t.expression,
                this_target,
                mode,
                args_reach_db,
                db_arg,
                span,
                visited_syms,
                depth + 1,
            ),
            _ => {}
        }
    }
    /// Taints an exported symbol reached through a namespace import by export
    /// name (`ns.foo` / `ns['foo']`, #209).
    /// Whether `id` resolves to a module-level `const` declaration explicitly
    /// marked immutable (`as const`, `Object.freeze(...)`, or `readonly T[]`
    /// array literal), which idiomatic TypeScript (H2) does not mutate with DB
    /// handles via an incidental call argument.
    fn is_readonly_const_global(
        &self,
        file: FileId,
        id: &'a oxc_ast::ast::IdentifierReference<'a>,
    ) -> bool {
        let Some((decl_file, decl_sym)) = self.declaration_through_barrels(file, id) else {
            return false;
        };
        self.is_readonly_const_decl(decl_file, decl_sym)
    }
    /// Whether `(decl_file, decl_sym)` is a module-level `const` declaration
    /// explicitly marked immutable (`as const`, `Object.freeze(...)`, or
    /// `readonly T[]` array literal).
    fn is_readonly_const_decl(&self, decl_file: FileId, decl_sym: SymbolId) -> bool {
        let sem = &self.p.files[decl_file].semantic;
        if sem.scoping().symbol_scope_id(decl_sym) != sem.scoping().root_scope_id()
            || sem.scoping().symbol_is_mutated(decl_sym)
        {
            return false;
        }
        let decl_node = sem.symbol_declaration(decl_sym);
        let oxc_ast::AstKind::VariableDeclarator(d) = decl_node.kind() else {
            return false;
        };
        if !matches!(
            sem.nodes().parent_kind(decl_node.id()),
            oxc_ast::AstKind::VariableDeclaration(vd) if vd.kind.is_const()
        ) {
            return false;
        }
        let Some(init) = &d.init else {
            return false;
        };
        fn is_as_const_or_freeze(mut e: &Expression<'_>) -> bool {
            while let Expression::ParenthesizedExpression(p) = e {
                e = &p.expression;
            }
            match e {
                Expression::TSSatisfiesExpression(s) => is_as_const_or_freeze(&s.expression),
                Expression::TSAsExpression(a) => {
                    if let oxc_ast::ast::TSType::TSTypeReference(r) = &a.type_annotation
                        && let oxc_ast::ast::TSTypeName::IdentifierReference(t) = &r.type_name
                        && t.name.as_str() == "const"
                    {
                        return true;
                    }
                    is_as_const_or_freeze(&a.expression)
                }
                Expression::CallExpression(c) => {
                    if let Some(m) = strip_parens(&c.callee).as_member_expression()
                        && let Some(prop) = super::prop_name(m)
                        && prop == "freeze"
                        && m.object().is_specific_id("Object")
                    {
                        return true;
                    }
                    false
                }
                _ => false,
            }
        }
        if is_as_const_or_freeze(init) {
            return true;
        }
        if matches!(strip_parens(init), Expression::ArrayExpression(_))
            && let Some(ty) = &d.type_annotation
            && let oxc_ast::ast::TSType::TSTypeOperatorType(op) = &ty.type_annotation
            && op.operator == oxc_ast::ast::TSTypeOperatorOperator::Readonly
        {
            return true;
        }
        false
    }
    fn record_namespace_export_by_name(&mut self, file: FileId, sym: SymbolId, name: &str) -> bool {
        let Some(import) = self.p.files[file].imports.get(&sym) else {
            return false;
        };
        if !matches!(import.name, crate::project::ImportName::Namespace) {
            return false;
        }
        let Some(target) = self.p.resolve(file, &import.specifier) else {
            return false;
        };
        if let Some(decl) = self.exported_declaration(target, name, 0, true) {
            self.shared_db.globals.insert(decl);
            if let Some(crate::project::Export::Local(export_sym)) =
                self.p.files[target].exports.get(name)
            {
                self.shared_db.globals.insert((target, *export_sym));
            }
            return true;
        }
        false
    }
    pub(super) fn taint_target_object(&mut self, target: &Value<'a>, keys: Option<&[String]>) {
        match target {
            Value::Instance(inst) => match keys {
                Some(ks) => {
                    for k in ks {
                        self.shared_db.fields.insert((inst.class.key(), k.clone()));
                    }
                }
                None => {
                    self.shared_db.any_field.insert(inst.class.key());
                }
            },
            Value::Class(class) => match keys {
                Some(ks) => {
                    for k in ks {
                        self.shared_db
                            .static_fields
                            .insert((class.key(), k.clone()));
                    }
                }
                None => {
                    self.shared_db.any_static_field.insert(class.key());
                }
            },
            Value::OneOf(alts) => {
                let alts = alts.clone();
                for alt in alts.iter() {
                    self.taint_target_object(alt, keys);
                }
            }
            Value::Mutable(id) => {
                let promote_shared = !self.summarizing.is_empty()
                    && (self.summary_arg_containers.contains(id)
                        || self.summary_escaped_mutables.contains(id));
                match keys {
                    Some(ks) => {
                        for k in ks {
                            self.process_db.written_props.insert(k.clone());
                            self.process_db.written_epoch += 1;
                            if promote_shared {
                                self.shared_db.props.insert(k.clone());
                            }
                        }
                    }
                    None => {
                        self.process_db.written_any_prop = true;
                        self.process_db.written_epoch += 1;
                        if promote_shared {
                            self.shared_db.any_prop = true;
                        }
                    }
                }
            }
            Value::Reaching(_) => match keys {
                Some(ks) => {
                    for k in ks {
                        self.process_db.written_props.insert(k.clone());
                        self.process_db.written_epoch += 1;
                        if !self.summarizing.is_empty() {
                            self.shared_db.props.insert(k.clone());
                        }
                    }
                }
                None => {
                    self.process_db.written_any_prop = true;
                    self.process_db.written_epoch += 1;
                    if !self.summarizing.is_empty() {
                        self.shared_db.any_prop = true;
                    }
                }
            },
            Value::Unknown
            | Value::SummaryArg
            | Value::Name(_)
            | Value::Row(_)
            | Value::Cond(_) => match keys {
                Some(ks) => {
                    for k in ks {
                        self.process_db.written_props.insert(k.clone());
                        self.process_db.written_epoch += 1;
                        self.shared_db.props.insert(k.clone());
                    }
                }
                None => {
                    self.process_db.written_any_prop = true;
                    self.process_db.written_epoch += 1;
                    self.shared_db.any_prop = true;
                }
            },
            _ => {}
        }
    }
    /// Evaluates a `SimpleAssignmentTarget` (used by `UpdateExpression` `++`/`--`
    /// so getter side effects on the operand are not skipped, #73 R2 #10).
    pub(super) fn eval_simple_assignment_target(
        &mut self,
        target: &'a SimpleAssignmentTarget<'a>,
    ) -> Value<'a> {
        match target {
            SimpleAssignmentTarget::AssignmentTargetIdentifier(id) => self.lookup(id),
            SimpleAssignmentTarget::StaticMemberExpression(s) => {
                let obj = self.eval(&s.object);
                let prop = s.property.name.as_str();
                let res = self.member(&obj, prop);
                self.maybe_getter_havoc(&obj, Some(prop), &res, s.span);
                res
            }
            SimpleAssignmentTarget::ComputedMemberExpression(c) => {
                let obj = self.eval(&c.object);
                let key = self.eval(&c.expression);
                let (key_str, res) = match key {
                    Value::Str(s) => {
                        let v = self.member(&obj, &s);
                        (Some(s), v)
                    }
                    Value::Num(n) if n.is_finite() => {
                        let k = js_num_key(n);
                        let v = self.member(&obj, &k);
                        (Some(k), v)
                    }
                    _ => (None, Value::Unknown),
                };
                self.maybe_getter_havoc(&obj, key_str.as_deref(), &res, c.span);
                res
            }
            SimpleAssignmentTarget::PrivateFieldExpression(p) => {
                let obj = self.eval(&p.object);
                let key = format!("#{}", p.field.name);
                let res = self.member(&obj, &key);
                self.maybe_getter_havoc(&obj, Some(&key), &res, p.span);
                res
            }
            SimpleAssignmentTarget::TSAsExpression(t) => self.eval(&t.expression),
            SimpleAssignmentTarget::TSSatisfiesExpression(t) => self.eval(&t.expression),
            SimpleAssignmentTarget::TSNonNullExpression(t) => self.eval(&t.expression),
            SimpleAssignmentTarget::TSTypeAssertion(t) => self.eval(&t.expression),
        }
    }
    /// Applies setter havoc checks for a `SimpleAssignmentTarget` (`++`/`--`).
    pub(super) fn assign_simple_target(
        &mut self,
        target: &'a SimpleAssignmentTarget<'a>,
        rhs: &Value<'a>,
        span: Span,
    ) {
        match target {
            SimpleAssignmentTarget::StaticMemberExpression(s) => {
                let obj = self.eval(&s.object);
                let prop = s.property.name.as_str();
                self.dirty_member_write(&obj, Some(prop));
                self.maybe_setter_havoc(&obj, Some(prop), span);
            }
            SimpleAssignmentTarget::ComputedMemberExpression(c) => {
                let obj = self.eval(&c.object);
                let key = self.eval(&c.expression);
                let prop = match &key {
                    Value::Str(s) => Some(s.clone()),
                    Value::Num(n) if n.is_finite() => Some(js_num_key(*n)),
                    _ => None,
                };
                self.dirty_member_write(&obj, prop.as_deref());
                self.maybe_setter_havoc(&obj, prop.as_deref(), span);
            }
            SimpleAssignmentTarget::PrivateFieldExpression(p) => {
                let obj = self.eval(&p.object);
                let key = format!("#{}", p.field.name);
                self.dirty_member_write(&obj, Some(&key));
                self.maybe_setter_havoc(&obj, Some(&key), span);
            }
            SimpleAssignmentTarget::TSAsExpression(t) => {
                self.assign_expr_target(&t.expression, rhs, span)
            }
            SimpleAssignmentTarget::TSSatisfiesExpression(t) => {
                self.assign_expr_target(&t.expression, rhs, span)
            }
            SimpleAssignmentTarget::TSNonNullExpression(t) => {
                self.assign_expr_target(&t.expression, rhs, span)
            }
            SimpleAssignmentTarget::TSTypeAssertion(t) => {
                self.assign_expr_target(&t.expression, rhs, span)
            }
            SimpleAssignmentTarget::AssignmentTargetIdentifier(_) => {}
        }
    }
    /// Evaluates the current value of an assignment target (used by logical
    /// assignments `??=`, `||=`, `&&=` so a prior DB-reaching LHS is preserved).
    pub(super) fn eval_assignment_target(&mut self, target: &'a AssignmentTarget<'a>) -> Value<'a> {
        match target {
            AssignmentTarget::AssignmentTargetIdentifier(id) => self.lookup(id),
            AssignmentTarget::StaticMemberExpression(s) => {
                let obj = self.eval(&s.object);
                let prop = s.property.name.as_str();
                let res = self.member(&obj, prop);
                self.maybe_getter_havoc(&obj, Some(prop), &res, s.span);
                res
            }
            AssignmentTarget::ComputedMemberExpression(c) => {
                let obj = self.eval(&c.object);
                let key = self.eval(&c.expression);
                let (key_str, res) = match key {
                    Value::Str(s) => {
                        let v = self.member(&obj, &s);
                        (Some(s), v)
                    }
                    Value::Num(n) if n.is_finite() => {
                        let k = js_num_key(n);
                        let v = match &obj {
                            Value::Array(items) if n >= 0.0 && n.fract() == 0.0 => {
                                items.get(n as usize).cloned().unwrap_or(Value::Undefined)
                            }
                            _ => self.member(&obj, &k),
                        };
                        (Some(k), v)
                    }
                    _ => {
                        let key_has_arg = self.has_summary_arg(&key);
                        let v = match &obj {
                            Value::Mutable(id) => {
                                let m = self.mutable_member(*id, None);
                                if key_has_arg && let Value::Mutable(mid) = m {
                                    self.taint_summary_arg_mutable(mid);
                                }
                                m
                            }
                            other if self.value_reaches_db_in_ctx(other) => {
                                Value::Reaching(Rc::new(vec![other.clone()]))
                            }
                            other => {
                                let fallback = self.dynamic_prop_fallback(other);
                                if key_has_arg && matches!(fallback, Value::Unknown) {
                                    Value::SummaryArg
                                } else {
                                    fallback
                                }
                            }
                        };
                        (None, v)
                    }
                };
                self.maybe_getter_havoc(&obj, key_str.as_deref(), &res, c.span);
                res
            }
            AssignmentTarget::PrivateFieldExpression(p) => {
                let obj = self.eval(&p.object);
                let key = format!("#{}", p.field.name);
                let res = self.member(&obj, &key);
                self.maybe_getter_havoc(&obj, Some(&key), &res, p.span);
                res
            }
            AssignmentTarget::TSAsExpression(t) => self.eval(&t.expression),
            AssignmentTarget::TSSatisfiesExpression(t) => self.eval(&t.expression),
            AssignmentTarget::TSNonNullExpression(t) => self.eval(&t.expression),
            AssignmentTarget::TSTypeAssertion(t) => self.eval(&t.expression),
            _ => Value::Unknown,
        }
    }
    /// Whether `rhs` being assigned may reach the DB in the current context
    /// (`ClassExpression`s and static-DB classes are covered by
    /// `value_reaches_db_inner`, #205).
    fn rhs_reaches_db(&mut self, rhs: &Value<'a>) -> bool {
        self.value_reaches_db_in_ctx(rhs)
    }
    /// Walks an assignment target so DB-reaching values (and untainted
    /// `Value::Mutable` aliases) written to locals, object properties, array
    /// elements, or class fields never vanish (#73).
    pub(crate) fn assign_target(
        &mut self,
        target: &'a AssignmentTarget<'a>,
        rhs: &Value<'a>,
        span: Span,
    ) {
        match target {
            AssignmentTarget::AssignmentTargetIdentifier(id) => {
                if self.rhs_reaches_db(rhs) {
                    self.record_binding_db_write(id, rhs, span);
                } else if let Some(sym) = self.symbol_of(self.file(), id)
                    && self.is_straight_line_local(self.file(), sym)
                {
                    let file = self.file();
                    let bound = self.binding_value(file, sym, rhs.clone());
                    for frame in self.frames.iter_mut().rev() {
                        if frame.file == file && frame.locals.contains_key(&sym) {
                            frame.locals.insert(sym, bound);
                            break;
                        }
                    }
                } else {
                    self.record_binding_mutable_write(id, rhs);
                }
            }
            AssignmentTarget::StaticMemberExpression(s) => {
                let obj = self.eval(&s.object);
                let prop = s.property.name.as_str();
                self.dirty_member_write(&obj, Some(prop));
                self.maybe_setter_havoc(&obj, Some(prop), span);
                if self.rhs_reaches_db(rhs) {
                    self.record_member_db_write(&s.object, &obj, Some(prop), rhs, span);
                } else {
                    self.record_member_mutable_write(&s.object, &obj, Some(prop), rhs);
                }
            }
            AssignmentTarget::ComputedMemberExpression(c) => {
                let obj = self.eval(&c.object);
                let key = self.eval(&c.expression);
                let prop = match &key {
                    Value::Str(s) => Some(s.clone()),
                    Value::Num(n) if n.is_finite() => Some(js_num_key(*n)),
                    _ => None,
                };
                self.dirty_member_write(&obj, prop.as_deref());
                self.maybe_setter_havoc(&obj, prop.as_deref(), span);
                if self.rhs_reaches_db(rhs) {
                    self.record_member_db_write(&c.object, &obj, prop.as_deref(), rhs, span);
                } else {
                    self.record_member_mutable_write(&c.object, &obj, prop.as_deref(), rhs);
                }
            }
            AssignmentTarget::PrivateFieldExpression(p) => {
                let obj = self.eval(&p.object);
                let key = format!("#{}", p.field.name);
                self.dirty_member_write(&obj, Some(&key));
                self.maybe_setter_havoc(&obj, Some(&key), span);
                if self.rhs_reaches_db(rhs) {
                    self.record_member_db_write(&p.object, &obj, Some(&key), rhs, span);
                } else {
                    self.record_member_mutable_write(&p.object, &obj, Some(&key), rhs);
                }
            }
            AssignmentTarget::TSAsExpression(t) => {
                self.assign_expr_target(&t.expression, rhs, span)
            }
            AssignmentTarget::TSSatisfiesExpression(t) => {
                self.assign_expr_target(&t.expression, rhs, span)
            }
            AssignmentTarget::TSNonNullExpression(t) => {
                self.assign_expr_target(&t.expression, rhs, span)
            }
            AssignmentTarget::TSTypeAssertion(t) => {
                self.assign_expr_target(&t.expression, rhs, span)
            }
            AssignmentTarget::ObjectAssignmentTarget(o) => {
                for prop in &o.properties {
                    match prop {
                        AssignmentTargetProperty::AssignmentTargetPropertyIdentifier(p) => {
                            let prop_name = p.binding.name.as_str();
                            let mut sub = self.member(rhs, prop_name);
                            self.maybe_getter_havoc(rhs, Some(prop_name), &sub, span);
                            if let Some(init) = &p.init {
                                sub = self.with_default(sub, init);
                            }
                            if self.rhs_reaches_db(&sub) {
                                self.record_binding_db_write(&p.binding, &sub, span);
                            } else {
                                self.record_binding_mutable_write(&p.binding, &sub);
                            }
                        }
                        AssignmentTargetProperty::AssignmentTargetPropertyProperty(p) => {
                            let (key_str, sub) = match key_name(&p.name) {
                                Some(key) => {
                                    let v = self.member(rhs, &key);
                                    (Some(key), v)
                                }
                                None => {
                                    let key_val = p
                                        .name
                                        .as_expression()
                                        .map_or(Value::Unknown, |k| self.eval(k));
                                    match key_val {
                                        Value::Str(k) => {
                                            let v = self.member(rhs, &k);
                                            (Some(k), v)
                                        }
                                        Value::Num(n) if n.is_finite() => {
                                            let k = js_num_key(n);
                                            let v = self.member(rhs, &k);
                                            (Some(k), v)
                                        }
                                        _ => {
                                            let key_has_arg = self.has_summary_arg(&key_val);
                                            let v = match rhs {
                                                Value::Mutable(id) => {
                                                    let m = self.mutable_member(*id, None);
                                                    if key_has_arg && let Value::Mutable(mid) = m {
                                                        self.taint_summary_arg_mutable(mid);
                                                    }
                                                    m
                                                }
                                                other if self.value_reaches_db_in_ctx(other) => {
                                                    Value::Reaching(Rc::new(vec![other.clone()]))
                                                }
                                                other => {
                                                    let fallback =
                                                        self.dynamic_prop_fallback(other);
                                                    if key_has_arg
                                                        && matches!(fallback, Value::Unknown)
                                                    {
                                                        Value::SummaryArg
                                                    } else {
                                                        fallback
                                                    }
                                                }
                                            };
                                            (None, v)
                                        }
                                    }
                                }
                            };
                            self.maybe_getter_havoc(rhs, key_str.as_deref(), &sub, span);
                            self.assign_maybe_default(&p.binding, sub, span);
                        }
                    }
                }
                if let Some(rest) = &o.rest {
                    self.maybe_getter_havoc(rhs, None, rhs, span);
                    self.assign_target(&rest.target, rhs, span);
                }
            }
            AssignmentTarget::ArrayAssignmentTarget(a) => {
                for (i, elem) in a.elements.iter().enumerate() {
                    let Some(elem) = elem else { continue };
                    let sub = match rhs {
                        Value::Array(items) => items.get(i).cloned().unwrap_or(Value::Undefined),
                        Value::SummaryArg => Value::SummaryArg,
                        reaching @ Value::Reaching(_) => reaching.clone(),
                        Value::Mutable(id) => self.mutable_member(*id, Some(&i.to_string())),
                        Value::OneOf(alts)
                            if !alts.is_empty()
                                && alts.iter().all(|a| matches!(a, Value::Array(_))) =>
                        {
                            let elems: Vec<Value<'a>> = alts
                                .iter()
                                .map(|a| match a {
                                    Value::Array(items) => {
                                        items.get(i).cloned().unwrap_or(Value::Undefined)
                                    }
                                    _ => unreachable!(),
                                })
                                .collect();
                            super::call::one_of(elems)
                        }
                        Value::OneOf(alts) => self.unsure(alts),
                        other if self.value_reaches_db_in_ctx(other) => {
                            Value::Reaching(Rc::new(vec![other.clone()]))
                        }
                        other if self.has_summary_arg(other) => Value::SummaryArg,
                        _ => Value::Unknown,
                    };
                    self.assign_maybe_default(elem, sub, span);
                }
                if let Some(rest) = &a.rest {
                    let rest_val = match rhs {
                        Value::Array(items) => {
                            let tail: Vec<_> =
                                items.iter().skip(a.elements.len()).cloned().collect();
                            Value::Array(Rc::new(tail))
                        }
                        Value::SummaryArg => Value::SummaryArg,
                        Value::Mutable(id) => self.mutable_member(*id, None),
                        other if self.value_reaches_db_in_ctx(other) => {
                            Value::Reaching(Rc::new(vec![other.clone()]))
                        }
                        other if self.has_summary_arg(other) => Value::SummaryArg,
                        _ => Value::Unknown,
                    };
                    self.assign_target(&rest.target, &rest_val, span);
                }
            }
        }
    }
    fn assign_maybe_default(
        &mut self,
        target: &'a AssignmentTargetMaybeDefault<'a>,
        value: Value<'a>,
        span: Span,
    ) {
        match target {
            AssignmentTargetMaybeDefault::AssignmentTargetWithDefault(d) => {
                let value = self.with_default(value, &d.init);
                self.assign_target(&d.binding, &value, span);
            }
            other => {
                if let Some(t) = other.as_assignment_target() {
                    self.assign_target(t, &value, span);
                }
            }
        }
    }
    fn assign_expr_target(&mut self, expr: &'a Expression<'a>, rhs: &Value<'a>, span: Span) {
        match strip_parens(expr) {
            Expression::Identifier(id) => {
                if self.rhs_reaches_db(rhs) {
                    self.record_binding_db_write(id, rhs, span);
                } else {
                    self.record_binding_mutable_write(id, rhs);
                }
            }
            Expression::StaticMemberExpression(s) => {
                let obj = self.eval(&s.object);
                let prop = s.property.name.as_str();
                self.dirty_member_write(&obj, Some(prop));
                self.maybe_setter_havoc(&obj, Some(prop), span);
                if self.rhs_reaches_db(rhs) {
                    self.record_member_db_write(&s.object, &obj, Some(prop), rhs, span);
                } else {
                    self.record_member_mutable_write(&s.object, &obj, Some(prop), rhs);
                }
            }
            Expression::ComputedMemberExpression(c) => {
                let obj = self.eval(&c.object);
                let key = self.eval(&c.expression);
                let prop = match &key {
                    Value::Str(s) => Some(s.clone()),
                    Value::Num(n) if n.is_finite() => Some(js_num_key(*n)),
                    _ => None,
                };
                self.dirty_member_write(&obj, prop.as_deref());
                self.maybe_setter_havoc(&obj, prop.as_deref(), span);
                if self.rhs_reaches_db(rhs) {
                    self.record_member_db_write(&c.object, &obj, prop.as_deref(), rhs, span);
                } else {
                    self.record_member_mutable_write(&c.object, &obj, prop.as_deref(), rhs);
                }
            }
            Expression::PrivateFieldExpression(p) => {
                let obj = self.eval(&p.object);
                let key = format!("#{}", p.field.name);
                self.dirty_member_write(&obj, Some(&key));
                self.maybe_setter_havoc(&obj, Some(&key), span);
                if self.rhs_reaches_db(rhs) {
                    self.record_member_db_write(&p.object, &obj, Some(&key), rhs, span);
                } else {
                    self.record_member_mutable_write(&p.object, &obj, Some(&key), rhs);
                }
            }
            _ => {}
        }
    }
    /// Links an untainted `Value::Mutable` assigned to a `let` or module-level
    /// binding so later writes to the container propagate to that binding (#73 R2 #1).
    fn record_binding_mutable_write(&mut self, id: &IdentifierReference<'a>, rhs: &Value<'a>) {
        let file = self.file();
        let sym_opt = self.symbol_of(file, id);
        let is_global_or_written = sym_opt.is_none_or(|sym| {
            let scoping = self.p.files[file].semantic.scoping();
            scoping.symbol_scope_id(sym) == scoping.root_scope_id()
                || self.written_through(file, sym)
        });
        self.make_dirty_stored(rhs, is_global_or_written);
        let ids = collect_mutable_ids_dedup(std::slice::from_ref(rhs));
        let rhs_has_arg = self.has_summary_arg(rhs);
        if ids.is_empty() && !rhs_has_arg {
            return;
        }
        let Some(sym) = sym_opt else {
            return;
        };
        let scoping = self.p.files[file].semantic.scoping();
        if scoping.symbol_scope_id(sym) == scoping.root_scope_id() {
            let decl = self.declaration_through_barrels(file, id);
            if rhs_has_arg {
                self.summary_arg_globals.insert((file, sym));
                if let Some(d) = decl {
                    self.summary_arg_globals.insert(d);
                }
            }
            for mut_id in ids {
                let entry = self.mutable_globals.entry(mut_id).or_default();
                entry.push((file, sym));
                if let Some(d) = decl {
                    entry.push(d);
                }
                self.invalidate_pushed_array(mut_id);
                self.invalidate_local_mutable(mut_id);
            }
            return;
        }
        let existing = self.frames.iter().rev().find_map(|f| {
            if f.file == file {
                f.locals.get(&sym).cloned()
            } else {
                None
            }
        });
        self.invalidate_tracked_objs_in(rhs);
        if matches!(existing, Some(Value::Reaching(_))) {
            return;
        }
        let merged = match existing {
            Some(prev) => self.merge_mutables(&prev, rhs),
            None => self.merge_mutables(rhs, &Value::Unknown),
        };
        let next_val = match merged {
            Some(val) => {
                if rhs_has_arg && let Value::Mutable(mid) = val {
                    self.taint_summary_arg_mutable(mid);
                }
                Some(val)
            }
            None if rhs_has_arg => Some(Value::SummaryArg),
            None => None,
        };
        if let Some(val) = next_val {
            for frame in self.frames.iter_mut().rev() {
                if frame.file == file && frame.locals.contains_key(&sym) {
                    frame.locals.insert(sym, val);
                    break;
                }
            }
        }
    }
    /// Links an untainted `Value::Mutable` assigned to an object property or
    /// class field so later writes to the container propagate through the alias
    /// (#73 R2 #1).
    fn record_member_mutable_write(
        &mut self,
        object_expr: &'a Expression<'a>,
        obj: &Value<'a>,
        prop: Option<&str>,
        rhs: &Value<'a>,
    ) {
        self.make_dirty_stored(rhs, true);
        if self.has_summary_arg(rhs) {
            match obj {
                Value::Mutable(lhs_id) => self.taint_summary_arg_mutable(*lhs_id),
                Value::Instance(_) | Value::Class(_) => match prop {
                    Some(p) => {
                        self.summary_arg_fields.insert(p.to_owned());
                    }
                    None => self.summary_lost = true,
                },
                _ => {}
            }
        }
        if self.value_reaches_db_or_class(rhs) {
            for id in collect_mutable_ids_dedup(std::slice::from_ref(obj)) {
                self.taint_class_mutable(id);
            }
        }
        self.invalidate_tracked_objs_in(rhs);
        let ids = collect_mutable_ids_dedup(std::slice::from_ref(rhs));
        if ids.is_empty() {
            return;
        }
        if !self.summarizing.is_empty() && self.has_summary_arg(obj) {
            for &id in &ids {
                self.taint_summary_arg_mutable(id);
            }
        }
        match obj {
            Value::Mutable(lhs_id) => {
                for id in ids {
                    self.link_mutable_pair(*lhs_id, id);
                }
            }
            Value::OneOf(alts) => {
                let alts = alts.clone();
                for alt in alts.iter() {
                    if !matches!(alt, Value::Null | Value::Undefined) {
                        self.record_member_mutable_write(object_expr, alt, prop, rhs);
                    }
                }
            }
            Value::Instance(inst) => {
                for id in ids {
                    self.process_db.mutable_fields.entry(id).or_default().push((
                        inst.class.key(),
                        prop.map(str::to_owned),
                        false,
                    ));
                    self.invalidate_local_mutable(id);
                }
            }
            Value::Class(class) => {
                for id in ids {
                    self.process_db.mutable_fields.entry(id).or_default().push((
                        class.key(),
                        prop.map(str::to_owned),
                        true,
                    ));
                    self.invalidate_local_mutable(id);
                }
            }
            _ => {
                if let Some((class, field)) = self.root_this_field(object_expr) {
                    for id in ids {
                        self.process_db.mutable_fields.entry(id).or_default().push((
                            class.key(),
                            Some(field.clone()),
                            false,
                        ));
                        self.invalidate_local_mutable(id);
                    }
                } else if let Some(root_id) = root_identifier(object_expr)
                    && let Some(sym) = self.symbol_of(self.file(), root_id)
                {
                    let file = self.file();
                    let scoping = self.p.files[file].semantic.scoping();
                    if scoping.symbol_scope_id(sym) == scoping.root_scope_id() {
                        let decl = self.declaration_through_barrels(file, root_id);
                        for id in &ids {
                            let entry = self.mutable_globals.entry(*id).or_default();
                            entry.push((file, sym));
                            if let Some(d) = decl {
                                entry.push(d);
                            }
                        }
                    }
                    for id in ids {
                        self.process_db
                            .mutable_props
                            .entry(id)
                            .or_default()
                            .push(prop.map(str::to_owned));
                        self.invalidate_local_mutable(id);
                    }
                } else {
                    for id in ids {
                        self.process_db
                            .mutable_props
                            .entry(id)
                            .or_default()
                            .push(prop.map(str::to_owned));
                        self.invalidate_local_mutable(id);
                    }
                }
            }
        }
    }
    fn mark_after_commit_lost_if_queued(&mut self) {
        if let Some(tx) = self.ambient
            && self.after_commit.contains_key(&tx)
        {
            self.lost_queues.insert(tx);
        }
    }
    fn record_binding_db_write(
        &mut self,
        id: &IdentifierReference<'a>,
        rhs: &Value<'a>,
        span: Span,
    ) {
        self.mark_after_commit_lost_if_queued();
        let file = self.file();
        let Some(sym) = self.symbol_of(file, id) else {
            self.mark_value_sites(rhs);
            self.havoc_all(
                span,
                "stores database access in an undeclared global: anything may happen to tracked rows here",
            );
            return;
        };
        let scoping = self.p.files[file].semantic.scoping();
        if scoping.symbol_scope_id(sym) == scoping.root_scope_id() {
            self.shared_db.globals.insert((file, sym));
            if let Some((decl_file, decl_sym)) = self.declaration_through_barrels(file, id) {
                self.shared_db.globals.insert((decl_file, decl_sym));
            }
            self.process_db
                .assigned_locals
                .entry((file, sym))
                .or_default()
                .push(rhs.clone());
            return;
        }
        self.process_db
            .assigned_locals
            .entry((file, sym))
            .or_default()
            .push(rhs.clone());
        for frame in self.frames.iter_mut().rev() {
            if frame.file == file && frame.locals.contains_key(&sym) {
                match frame.locals.get(&sym) {
                    Some(Value::Reaching(_)) => {}
                    Some(prev) => {
                        let prev = prev.clone();
                        frame
                            .locals
                            .insert(sym, Value::Reaching(Rc::new(vec![prev, rhs.clone()])));
                    }
                    None => {}
                }
                break;
            }
        }
    }
    fn record_member_db_write(
        &mut self,
        object_expr: &'a Expression<'a>,
        obj: &Value<'a>,
        prop: Option<&str>,
        rhs: &Value<'a>,
        span: Span,
    ) {
        self.mark_after_commit_lost_if_queued();
        match obj {
            Value::Mutable(id) => {
                self.taint_mutable(*id, rhs);
                let promote_shared = !self.summarizing.is_empty()
                    && (self.summary_arg_containers.contains(id)
                        || self.summary_escaped_mutables.contains(id));
                match prop {
                    Some(key) => {
                        self.process_db.written_props.insert(key.to_owned());
                        self.process_db.written_epoch += 1;
                        if promote_shared {
                            self.shared_db.props.insert(key.to_owned());
                        }
                    }
                    None => {
                        self.process_db.written_any_prop = true;
                        self.process_db.written_epoch += 1;
                        if promote_shared {
                            self.shared_db.any_prop = true;
                        }
                    }
                }
            }
            Value::OneOf(alts) => {
                let alts = alts.clone();
                for alt in alts.iter() {
                    if !matches!(alt, Value::Null | Value::Undefined) {
                        self.record_member_db_write(object_expr, alt, prop, rhs, span);
                    }
                }
            }
            Value::Instance(inst) => match prop {
                Some(key) => {
                    self.shared_db
                        .fields
                        .insert((inst.class.key(), key.to_owned()));
                }
                None => {
                    self.shared_db.any_field.insert(inst.class.key());
                }
            },
            Value::Class(class) => match prop {
                Some(key) => {
                    self.shared_db
                        .static_fields
                        .insert((class.key(), key.to_owned()));
                }
                None => {
                    self.shared_db.any_static_field.insert(class.key());
                }
            },
            Value::AmbientCtx(tx) => {
                self.lost_queues.insert(*tx);
                self.mark_value_sites(rhs);
                self.havoc_all(
                    span,
                    "writes database access into an ambient transaction context: anything may happen to tracked rows here",
                );
            }
            _ => {
                match prop {
                    Some(key) => {
                        self.process_db.written_props.insert(key.to_owned());
                        self.process_db.written_epoch += 1;
                    }
                    None => {
                        self.process_db.written_any_prop = true;
                        self.process_db.written_epoch += 1;
                    }
                }
                if let Some(root_id) = root_identifier(object_expr)
                    && self.symbol_of(self.file(), root_id).is_some()
                {
                    self.record_binding_db_write(root_id, rhs, span);
                    let file = self.file();
                    if let Some(sym) = self.symbol_of(file, root_id) {
                        let scoping = self.p.files[file].semantic.scoping();
                        if scoping.symbol_scope_id(sym) == scoping.root_scope_id() {
                            let is_untracked_ns =
                                self.p.files[file].imports.get(&sym).is_some_and(|imp| {
                                    matches!(imp.name, crate::project::ImportName::Namespace)
                                }) && !self.record_namespace_member_write(file, sym, object_expr);
                            let is_summary_unknown = !self.summarizing.is_empty()
                                && matches!(
                                    obj,
                                    Value::Unknown | Value::Reaching(_) | Value::SummaryArg
                                );
                            if is_untracked_ns || is_summary_unknown {
                                match prop {
                                    Some(key) => {
                                        self.shared_db.props.insert(key.to_owned());
                                    }
                                    None => {
                                        self.shared_db.any_prop = true;
                                    }
                                }
                            }
                        } else if !self.summarizing.is_empty()
                            && matches!(
                                obj,
                                Value::SummaryArg
                                    | Value::Unknown
                                    | Value::Name(_)
                                    | Value::Row(_)
                                    | Value::Reaching(_)
                            )
                        {
                            // Inside a detached summary, writing a DB handle onto a
                            // property of a caller argument (`SummaryArg`), a binding
                            // already overwritten with `Value::Reaching(_)`, or an
                            // untracked local object may be observed by the caller or
                            // other runs (#73 R2 #5, #205).
                            match prop {
                                Some(key) => {
                                    self.shared_db.props.insert(key.to_owned());
                                }
                                None => {
                                    self.shared_db.any_prop = true;
                                }
                            }
                        }
                    }
                } else if let Some((class, field)) = self.root_this_field(object_expr) {
                    self.shared_db.fields.insert((class.key(), field));
                    match prop {
                        Some(key) => {
                            self.shared_db.props.insert(key.to_owned());
                        }
                        None if !self.summarizing.is_empty() => {
                            self.shared_db.any_prop = true;
                        }
                        None => {}
                    }
                } else {
                    match prop {
                        Some(key) => {
                            self.shared_db.props.insert(key.to_owned());
                        }
                        None => {
                            self.shared_db.any_prop = true;
                        }
                    }
                    self.mark_value_sites(rhs);
                    self.havoc_all(
                        span,
                        "stores database access in a property of an object the extractor cannot track: anything may happen to tracked rows here",
                    );
                }
            }
        }
    }
    /// If `sym` is a namespace import (`import * as ns from './mod'`) and
    /// `object_expr` accesses `ns.<export>` (or deeper), also taints the
    /// underlying exported symbol in `./mod` (including through re-exports and
    /// `export *` barrels) inside `shared_db.globals` (#73 R1 #9, R2 #8).
    /// Returns `true` when resolved to a concrete module export.
    fn record_namespace_member_write(
        &mut self,
        file: FileId,
        sym: SymbolId,
        mut expr: &'a Expression<'a>,
    ) -> bool {
        let Some(import) = self.p.files[file].imports.get(&sym) else {
            return false;
        };
        if !matches!(import.name, crate::project::ImportName::Namespace) {
            return false;
        }
        let Some(target) = self.p.resolve(file, &import.specifier) else {
            return false;
        };
        let mut export_name: Option<String> = None;
        loop {
            match strip_parens(expr) {
                Expression::Identifier(_) => break,
                Expression::StaticMemberExpression(m) => {
                    export_name = Some(m.property.name.as_str().to_owned());
                    expr = &m.object;
                }
                Expression::ComputedMemberExpression(m) => {
                    export_name = match strip_parens(&m.expression) {
                        Expression::StringLiteral(s) => s.value.as_str().map(str::to_owned),
                        _ => None,
                    };
                    expr = &m.object;
                }
                Expression::ChainExpression(c) => match &c.expression {
                    ChainElement::StaticMemberExpression(m) => {
                        export_name = Some(m.property.name.as_str().to_owned());
                        expr = &m.object;
                    }
                    ChainElement::ComputedMemberExpression(m) => {
                        export_name = match strip_parens(&m.expression) {
                            Expression::StringLiteral(s) => s.value.as_str().map(str::to_owned),
                            _ => None,
                        };
                        expr = &m.object;
                    }
                    ChainElement::TSNonNullExpression(t) => expr = &t.expression,
                    _ => return false,
                },
                _ => return false,
            }
        }
        if let Some(name) = export_name
            && let Some(decl) = self.exported_declaration(target, &name, 0, true)
        {
            self.shared_db.globals.insert(decl);
            if let Some(crate::project::Export::Local(export_sym)) =
                self.p.files[target].exports.get(&name)
            {
                self.shared_db.globals.insert((target, *export_sym));
            }
            return true;
        }
        false
    }
    /// If `expr` is a member chain rooted at `this.<field>` (e.g. `this.box.inner`),
    /// returns the current `this` class and outermost field name `"box"`.
    fn root_this_field(&self, expr: &'a Expression<'a>) -> Option<(ClassRef<'a>, String)> {
        let this_target = match &self.frame().this {
            Value::Instance(inst) => Some((inst.class, false)),
            Value::Class(c) => Some((*c, true)),
            _ => None,
        };
        let (class, _, field) = root_this_field_for_target(expr, this_target)?;
        Some((class, field?))
    }
    pub(crate) fn prop_db_written(&self, key: &str) -> bool {
        self.process_db.written_any_prop
            || self.shared_db.any_prop
            || self.process_db.written_props.contains(key)
            || self.shared_db.props.contains(key)
    }
    pub(crate) fn any_prop_db_written(&self) -> bool {
        self.process_db.written_any_prop
            || self.shared_db.any_prop
            || !self.process_db.written_props.is_empty()
            || !self.shared_db.props.is_empty()
    }
    /// Property names on a closed object literal whose values are `this`-free
    /// functions (or `OneOf` of them) and never written anywhere in the
    /// project: calling `opts.onRun(...)` cannot observe `opts` through `this`.
    pub(crate) fn this_free_object_methods(&self, obj: &Obj<'a>) -> Vec<String> {
        if obj.opaque {
            return Vec::new();
        }
        let mut out = Vec::new();
        for (key, _) in &obj.props {
            if self.writes.writes(key) || out.contains(key) {
                continue;
            }
            if value_is_this_free_fn(&obj.get(key)) {
                out.push(key.clone());
            }
        }
        out
    }
    /// Whether code may give this object a property it is read for: some
    /// property it holds, or the status, is written in memory somewhere.
    pub(crate) fn object_may_change(&self, value: &Value<'a>) -> bool {
        fn has_written_key(
            v: &Value<'_>,
            writes: &super::super::writes::WriteSet<'_>,
            seen: &mut HashSet<(u8, usize)>,
        ) -> bool {
            fn walk_cond(
                c: &CondObj<'_>,
                writes: &super::super::writes::WriteSet<'_>,
                seen: &mut HashSet<(u8, usize)>,
            ) -> bool {
                if !seen.insert((1, std::ptr::from_ref(c) as usize)) {
                    return false;
                }
                match c {
                    CondObj::Leaf(CondLeaf::Obj(o)) => {
                        if !seen.insert((0, Rc::as_ptr(o) as usize)) {
                            return false;
                        }
                        o.props
                            .iter()
                            .any(|(k, v)| writes.writes(k) || has_written_key(v, writes, seen))
                    }
                    CondObj::Leaf(_) => false,
                    CondObj::Branch {
                        then, otherwise, ..
                    } => walk_cond(then, writes, seen) || walk_cond(otherwise, writes, seen),
                }
            }
            match v {
                Value::Object(o) => {
                    if !seen.insert((0, Rc::as_ptr(o) as usize)) {
                        return false;
                    }
                    o.props
                        .iter()
                        .any(|(k, v)| writes.writes(k) || has_written_key(v, writes, seen))
                }
                Value::CondObj(c) => walk_cond(c, writes, seen),
                Value::OneOf(alts) => {
                    if !seen.insert((2, Rc::as_ptr(alts) as usize)) {
                        return false;
                    }
                    alts.iter().any(|a| has_written_key(a, writes, seen))
                }
                _ => false,
            }
        }
        has_written_key(value, &self.writes, &mut HashSet::new())
            || self.ents.iter().any(|e| {
                e.status_field
                    .iter()
                    .chain(&e.nums)
                    .any(|f| self.writes.writes(f))
            })
    }
    /// Whether the value at `n` may no longer be what the name says: it lies
    /// below a value handed to code the extractor cannot follow. A field of
    /// a read may itself be an object that code changes in place (a
    /// `Decimal`, a `Date`, JSON): handing it out changes it too. A field of
    /// an input is a primitive or what lies below it.
    pub(crate) fn changed(&self, n: &Name) -> bool {
        self.dirty.iter().any(|d| {
            let below = match d.root {
                ops::Root::Bind(_) if !d.path.is_empty() => n.path.len() >= d.path.len(),
                _ => n.path.len() > d.path.len(),
            };
            d.root == n.root && below && n.path.starts_with(&d.path)
        })
    }
    /// Marks a value dirty when one of its properties is assigned, updated, or
    /// deleted in memory (catching direct, alias, `this`, and container writes).
    pub(crate) fn dirty_member_write(&mut self, obj: &Value<'a>, prop: Option<&str>) {
        self.make_dirty(obj);
        self.invalidate_pushed_arrays_in(obj);
        self.invalidate_tracked_objs_in(obj);
        if matches!(
            obj,
            Value::Unknown
                | Value::Mutable(_)
                | Value::Reaching(_)
                | Value::Name(_)
                | Value::Row(_)
                | Value::SummaryArg
        ) {
            match prop {
                Some(k) => {
                    self.process_db.non_db_written_props.insert(k.to_owned());
                }
                None => {
                    self.process_db.non_db_written_any_prop = true;
                }
            }
            self.process_db.written_epoch += 1;
        }
    }
    /// Marks rows, times, decimals, and escaping names dirty when stored into
    /// a reassigned local, module global, class field, or mutable container.
    /// Scalar fields of a read (`order.id`) are only dirtied when
    /// `include_bind_leaf` is true (e.g., stored into shared/mutable state or
    /// a written-through binding).
    pub(crate) fn make_dirty_stored(&mut self, value: &Value<'a>, include_bind_leaf: bool) {
        struct FuncRefs<'s> {
            sem: &'s oxc_semantic::Semantic<'s>,
            syms: HashSet<SymbolId>,
            has_eval_or_with: bool,
        }
        impl<'b> oxc_ast_visit::Visit<'b> for FuncRefs<'_> {
            fn visit_identifier_reference(&mut self, id: &IdentifierReference<'b>) {
                if let Some(sym) = id
                    .reference_id
                    .get()
                    .and_then(|r| self.sem.scoping().get_reference(r).symbol_id())
                {
                    self.syms.insert(sym);
                }
            }
            fn visit_call_expression(&mut self, call: &oxc_ast::ast::CallExpression<'b>) {
                if matches!(strip_parens(&call.callee), Expression::Identifier(id) if id.name == "eval")
                {
                    self.has_eval_or_with = true;
                }
                oxc_ast_visit::walk::walk_call_expression(self, call);
            }
            fn visit_with_statement(&mut self, stmt: &oxc_ast::ast::WithStatement<'b>) {
                self.has_eval_or_with = true;
                oxc_ast_visit::walk::walk_with_statement(self, stmt);
            }
        }
        fn is_immutable_row_scalar(
            p: &crate::project::Project<'_>,
            ents: &[super::super::EntityInfo],
            binds: &[super::super::BindInfo],
            n: &Name,
        ) -> bool {
            let ops::Root::Bind(bind) = n.root else {
                return false;
            };
            let [field_name] = n.path.as_slice() else {
                return false;
            };
            let Some(entity) = binds.get(bind).and_then(|b| b.entity) else {
                return false;
            };
            p.schema
                .model(&ents[entity].name)
                .and_then(|m| m.fields.iter().find(|f| f.name == *field_name))
                .is_some_and(|f| {
                    !f.list
                        && f.relation.is_none()
                        && (matches!(
                            f.ty.as_str(),
                            "String" | "Int" | "BigInt" | "Float" | "Boolean"
                        ) || p.schema.enum_def(&f.ty).is_some())
                })
        }
        #[allow(clippy::too_many_arguments)]
        fn walk_cond<'a>(
            c: &CondObj<'a>,
            p: &crate::project::Project<'a>,
            ents: &[super::super::EntityInfo],
            binds: &[super::super::BindInfo],
            frames: &[super::super::Frame<'a>],
            dirty: &mut HashSet<Name>,
            include_bind_leaf: bool,
            seen: &mut HashSet<(u8, usize)>,
        ) {
            if !seen.insert((1, std::ptr::from_ref(c) as usize)) {
                return;
            }
            match c {
                CondObj::Leaf(CondLeaf::Obj(o)) => {
                    if seen.insert((0, Rc::as_ptr(o) as usize)) {
                        for (_, v) in &o.props {
                            walk(v, p, ents, binds, frames, dirty, include_bind_leaf, seen);
                        }
                    }
                }
                CondObj::Leaf(_) => {}
                CondObj::Branch {
                    then, otherwise, ..
                } => {
                    walk_cond(then, p, ents, binds, frames, dirty, include_bind_leaf, seen);
                    walk_cond(
                        otherwise,
                        p,
                        ents,
                        binds,
                        frames,
                        dirty,
                        include_bind_leaf,
                        seen,
                    );
                }
            }
        }
        #[allow(clippy::too_many_arguments)]
        fn walk<'a>(
            value: &Value<'a>,
            p: &crate::project::Project<'a>,
            ents: &[super::super::EntityInfo],
            binds: &[super::super::BindInfo],
            frames: &[super::super::Frame<'a>],
            dirty: &mut HashSet<Name>,
            include_bind_leaf: bool,
            seen: &mut HashSet<(u8, usize)>,
        ) {
            match value {
                Value::Row(r) => {
                    dirty.insert(Name::bind(r.bind));
                }
                Value::Name(n) => {
                    if (include_bind_leaf
                        || n.path.is_empty()
                        || matches!(n.root, ops::Root::Param(_)))
                        && !is_immutable_row_scalar(p, ents, binds, n)
                    {
                        dirty.insert(n.clone());
                    }
                }
                Value::Time(t) => {
                    if let Some((n, _)) = &t.stamp {
                        dirty.insert(n.clone());
                    }
                }
                Value::Decimal(inner) => walk(inner, p, ents, binds, frames, dirty, true, seen),
                Value::Guarded {
                    value, fallback, ..
                } => {
                    walk(
                        value,
                        p,
                        ents,
                        binds,
                        frames,
                        dirty,
                        include_bind_leaf,
                        seen,
                    );
                    walk(
                        fallback,
                        p,
                        ents,
                        binds,
                        frames,
                        dirty,
                        include_bind_leaf,
                        seen,
                    );
                }
                Value::Object(o) => {
                    if seen.insert((0, Rc::as_ptr(o) as usize)) {
                        for (_, v) in &o.props {
                            walk(v, p, ents, binds, frames, dirty, include_bind_leaf, seen);
                        }
                    }
                }
                Value::CondObj(c) => {
                    walk_cond(c, p, ents, binds, frames, dirty, include_bind_leaf, seen)
                }
                Value::Array(items) if seen.insert((2, Rc::as_ptr(items) as usize)) => {
                    for v in items.iter() {
                        walk(v, p, ents, binds, frames, dirty, include_bind_leaf, seen);
                    }
                }
                Value::OneOf(alts) if seen.insert((3, Rc::as_ptr(alts) as usize)) => {
                    for v in alts.iter() {
                        walk(v, p, ents, binds, frames, dirty, include_bind_leaf, seen);
                    }
                }
                Value::Func(f) if seen.insert((4, Rc::as_ptr(f) as usize)) => {
                    walk(
                        &f.this,
                        p,
                        ents,
                        binds,
                        frames,
                        dirty,
                        include_bind_leaf,
                        seen,
                    );
                    for v in &f.bound {
                        walk(v, p, ents, binds, frames, dirty, include_bind_leaf, seen);
                    }
                    let mut refs = FuncRefs {
                        sem: &p.files[f.file].semantic,
                        syms: HashSet::new(),
                        has_eval_or_with: false,
                    };
                    match f.kind {
                        FuncKind::Arrow(a) => {
                            oxc_ast_visit::Visit::visit_arrow_function_expression(&mut refs, a);
                        }
                        FuncKind::Function(func) => {
                            oxc_ast_visit::Visit::visit_function(
                                &mut refs,
                                func,
                                oxc_semantic::ScopeFlags::empty(),
                            );
                        }
                    }
                    if refs.has_eval_or_with {
                        if let Some(env) = &f.env {
                            for v in env.values() {
                                walk(v, p, ents, binds, frames, dirty, include_bind_leaf, seen);
                            }
                        }
                        for frame in frames {
                            if frame.file == f.file {
                                for v in frame.locals.values() {
                                    walk(v, p, ents, binds, frames, dirty, include_bind_leaf, seen);
                                }
                            }
                        }
                    } else {
                        for sym in &refs.syms {
                            if let Some(env) = &f.env
                                && let Some(v) = env.get(sym)
                            {
                                walk(v, p, ents, binds, frames, dirty, include_bind_leaf, seen);
                            }
                            for frame in frames.iter().rev() {
                                if frame.file == f.file
                                    && let Some(v) = frame.locals.get(sym)
                                {
                                    walk(v, p, ents, binds, frames, dirty, include_bind_leaf, seen);
                                    break;
                                }
                            }
                        }
                    }
                }
                Value::Instance(inst) if seen.insert((5, Rc::as_ptr(inst) as usize)) => {
                    if let Some(fields) = &inst.fields {
                        for v in fields.values() {
                            walk(v, p, ents, binds, frames, dirty, include_bind_leaf, seen);
                        }
                    }
                }
                Value::Reaching(alts) if seen.insert((6, Rc::as_ptr(alts) as usize)) => {
                    for v in alts.iter() {
                        walk(v, p, ents, binds, frames, dirty, include_bind_leaf, seen);
                    }
                }
                _ => {}
            }
        }
        walk(
            value,
            self.p,
            &self.ents,
            &self.binds,
            &self.frames,
            &mut self.dirty,
            include_bind_leaf,
            &mut HashSet::new(),
        );
    }
    /// Code the extractor cannot follow may change what this read or input
    /// holds in memory.
    pub(crate) fn make_dirty(&mut self, value: &Value<'a>) {
        self.make_dirty_stored(value, true);
    }
    /// Whether some assignment to `symbol` gives it a value that reaches the database.
    fn assigned_values_reach_db(&mut self, file: FileId, symbol: SymbolId) -> bool {
        let semantic = &self.p.files[file].semantic;
        let rights: Vec<&'a Expression<'a>> = semantic
            .scoping()
            .get_resolved_references(symbol)
            .filter(|r| r.is_write())
            .filter_map(|r| {
                // The assignment (or loop) this write is a target of.
                semantic
                    .nodes()
                    .ancestors(r.node_id())
                    .take(12)
                    .find_map(|n| match n.kind() {
                        oxc_ast::AstKind::AssignmentExpression(a) => Some(&a.right),
                        oxc_ast::AstKind::ForOfStatement(f) => Some(&f.right),
                        oxc_ast::AstKind::ForInStatement(f) => Some(&f.right),
                        _ => None,
                    })
            })
            .collect();
        rights
            .into_iter()
            .any(|e| self.assigned_rhs_result_reaches_db(file, e, 0))
    }

    /// Whether `call` is a direct ORM model operation on a `Value::Db` field
    /// of `this_inst` (`this.<db>.<model>.<op>(...)`), which always returns
    /// plain database row/count/aggregate data rather than a database handle.
    fn is_direct_orm_model_call(
        &mut self,
        this_inst: &Rc<Instance<'a>>,
        call: &'a oxc_ast::ast::CallExpression<'a>,
    ) -> bool {
        if call.optional || self.writes.builtin_proto_written || self.writes.symbol_tampered {
            return false;
        }
        if self
            .p
            .data
            .model_call_effect(&self.p.schema, call)
            .is_none()
        {
            return false;
        }
        let Expression::StaticMemberExpression(op_m) = strip_parens(&call.callee) else {
            return false;
        };
        let op_name = op_m.property.name.as_str();
        let Expression::StaticMemberExpression(model_m) = strip_parens(&op_m.object) else {
            return false;
        };
        let model_name = model_m.property.name.as_str();
        if self.prop_db_written(op_name) || self.prop_db_written(model_name) {
            return false;
        }
        let Expression::StaticMemberExpression(db_m) = strip_parens(&model_m.object) else {
            return false;
        };
        if !matches!(strip_parens(&db_m.object), Expression::ThisExpression(_)) {
            return false;
        }
        let db_field = db_m.property.name.as_str();
        if self.class_field_db_written(this_inst.class, Some(db_field), false)
            || self.prop_db_written(db_field)
        {
            return false;
        }
        matches!(
            self.member(&Value::Instance(this_inst.clone()), db_field),
            Value::Db(_)
        )
    }

    /// Whether the *value produced* by `expr` may reach the database (as
    /// opposed to merely touching the database while running). For `await
    /// this.method(...)`, `await this.dep.method(...)`, or direct ORM model
    /// calls on a concrete leaf class method, inspects the method's `return`
    /// expressions instead of treating DB-writing side effects in the body as
    /// a DB-reaching return value.
    fn assigned_rhs_result_reaches_db(
        &mut self,
        file: FileId,
        expr: &'a Expression<'a>,
        depth: u32,
    ) -> bool {
        if depth > 4 {
            return self.expr_reaches_db_in_ctx(expr, false);
        }
        let inner = match strip_parens(expr) {
            Expression::AwaitExpression(aw) => strip_parens(&aw.argument),
            other => other,
        };
        if let Expression::CallExpression(call) = inner
            && !call.optional
            && let Value::Instance(cur_inst) = self.frame().this.clone()
        {
            if cur_inst.class.file == file && self.is_direct_orm_model_call(&cur_inst, call) {
                return false;
            }
            if let Expression::StaticMemberExpression(m) = strip_parens(&call.callee) {
                let method_name = m.property.name.as_str();
                let target_inst: Option<Rc<Instance<'a>>> = match strip_parens(&m.object) {
                    Expression::ThisExpression(_) if cur_inst.class.file == file => {
                        Some(cur_inst.clone())
                    }
                    Expression::StaticMemberExpression(fm)
                        if cur_inst.class.file == file
                            && matches!(
                                strip_parens(&fm.object),
                                Expression::ThisExpression(_)
                            )
                            && !self.class_field_db_written(
                                cur_inst.class,
                                Some(fm.property.name.as_str()),
                                false,
                            )
                            && !self.prop_db_written(fm.property.name.as_str()) =>
                    {
                        match self.member(
                            &Value::Instance(cur_inst.clone()),
                            fm.property.name.as_str(),
                        ) {
                            Value::Instance(dep) => Some(dep),
                            _ => None,
                        }
                    }
                    _ => None,
                };
                if let Some(target_inst) = target_inst
                    && !self.class_field_db_written(target_inst.class, Some(method_name), false)
                    && !self.prop_db_written(method_name)
                    && let Some(method_fn) =
                        self.concrete_this_method(target_inst.class, method_name)
                    && !method_fn.generator
                    && let Some(body) = &method_fn.body
                {
                    let target_file = target_inst.class.file;
                    let pushed_frame = !Rc::ptr_eq(&target_inst, &cur_inst);
                    if pushed_frame {
                        let exit = self.fresh_id();
                        self.frames.push(super::super::Frame {
                            file: target_file,
                            locals: HashMap::new(),
                            env: None,
                            this: Value::Instance(target_inst.clone()),
                            via: Rc::new(Vec::new()),
                            exit,
                            returns: Vec::new(),
                            func: std::ptr::from_ref(method_fn) as usize,
                            breakables: Vec::new(),
                            home: Some(target_inst.class),
                        });
                    }
                    let mut rets = Vec::new();
                    collect_direct_returns(&body.statements, &mut rets);
                    let mut all_safe = true;
                    for ret in rets {
                        let ret_inner = match strip_parens(ret) {
                            Expression::AwaitExpression(aw) => strip_parens(&aw.argument),
                            other => other,
                        };
                        if let Expression::Identifier(id) = ret_inner
                            && let Some(pidx) = method_fn.params.items.iter().position(|p| {
                                p.pattern
                                    .get_binding_identifier()
                                    .is_some_and(|bid| bid.name == id.name)
                            })
                        {
                            let popped = pushed_frame.then(|| self.frames.pop());
                            let arg_reaches = call
                                .arguments
                                .get(pidx)
                                .and_then(Argument::as_expression)
                                .is_some_and(|a| {
                                    self.assigned_rhs_result_reaches_db(file, a, depth + 1)
                                });
                            if let Some(Some(frame)) = popped {
                                self.frames.push(frame);
                            }
                            if arg_reaches {
                                all_safe = false;
                                break;
                            }
                            continue;
                        }
                        if let Expression::CallExpression(rc) = ret_inner
                            && !rc.optional
                            && self.is_direct_orm_model_call(&target_inst, rc)
                        {
                            continue;
                        }
                        if let Expression::CallExpression(rc) = ret_inner
                            && !rc.optional
                            && let Expression::StaticMemberExpression(rm) = strip_parens(&rc.callee)
                            && (matches!(strip_parens(&rm.object), Expression::ThisExpression(_))
                                || matches!(
                                    strip_parens(&rm.object),
                                    Expression::StaticMemberExpression(fm)
                                        if matches!(
                                            strip_parens(&fm.object),
                                            Expression::ThisExpression(_)
                                        )
                                ))
                        {
                            if self.assigned_rhs_result_reaches_db(
                                target_file,
                                ret_inner,
                                depth + 1,
                            ) {
                                all_safe = false;
                                break;
                            }
                            continue;
                        }
                        // Static mapper call returning a plain object literal (e.g.
                        // `Mapper.toDomain(row)` where `row` comes from an ORM
                        // query) does not return a DB handle.
                        if let Expression::CallExpression(rc) = ret_inner
                            && !rc.optional
                            && !self.expr_reaches_db_in_ctx(&rc.callee, false)
                            && self.call_returns_plain_object_literal(target_file, rc)
                        {
                            continue;
                        }
                        if self.expr_reaches_db_in_ctx(ret, false) {
                            all_safe = false;
                            break;
                        }
                    }
                    if pushed_frame {
                        self.frames.pop();
                    }
                    if all_safe {
                        return false;
                    }
                }
            }
        }
        self.expr_reaches_db_in_ctx(expr, false)
    }

    fn concrete_this_method(&self, class: ClassRef<'a>, name: &str) -> Option<&'a Function<'a>> {
        for el in &class.class.body.body {
            if let oxc_ast::ast::ClassElement::MethodDefinition(m) = el
                && !m.r#static
                && m.kind == oxc_ast::ast::MethodDefinitionKind::Method
                && m.key.is_specific_static_name(name)
                && m.value.body.is_some()
            {
                let is_private = matches!(
                    m.accessibility,
                    Some(oxc_ast::ast::TSAccessibility::Private)
                );
                if is_private {
                    return Some(&m.value);
                }
                if !class.class.r#abstract
                    && !self.writes.builtin_proto_written
                    && !self.writes.symbol_tampered
                    && !self.writes.writes_prop_or_accessor_static(name)
                    && let Some(sym) = class.class.id.as_ref().and_then(|id| id.symbol_id.get())
                    && !super::super::escape::class_has_subclass_or_impl(
                        self.p,
                        class.file,
                        sym,
                        class.class,
                    )
                    && !super::super::escape::class_has_di_override(self.p, class.file, sym)
                {
                    return Some(&m.value);
                }
            }
        }
        None
    }

    fn call_returns_plain_object_literal(
        &mut self,
        file: FileId,
        call: &'a oxc_ast::ast::CallExpression<'a>,
    ) -> bool {
        let Expression::StaticMemberExpression(m) = strip_parens(&call.callee) else {
            return false;
        };
        let Expression::Identifier(cls_id) = strip_parens(&m.object) else {
            return false;
        };
        let Value::Class(cls) = self.lookup_in(file, cls_id) else {
            return false;
        };
        let Some(f) = cls.class.body.body.iter().find_map(|el| match el {
            oxc_ast::ast::ClassElement::MethodDefinition(md)
                if md.r#static
                    && md.kind == oxc_ast::ast::MethodDefinitionKind::Method
                    && md.key.is_specific_static_name(m.property.name.as_str()) =>
            {
                md.value.body.as_ref().map(|b| (&md.value, b))
            }
            _ => None,
        }) else {
            return false;
        };
        let args_non_db = call.arguments.iter().all(|a| {
            a.as_expression().is_some_and(|ae| {
                if let Expression::Identifier(id) = strip_parens(ae)
                    && let Some(sym) = self.symbol_of(file, id)
                    && let oxc_ast::AstKind::VariableDeclarator(vd) =
                        self.p.files[file].semantic.nodes().kind(
                            self.p.files[file]
                                .semantic
                                .scoping()
                                .symbol_declaration(sym),
                        )
                    && let Some(init) = &vd.init
                {
                    let init_inner = match strip_parens(init) {
                        Expression::AwaitExpression(aw) => strip_parens(&aw.argument),
                        other => other,
                    };
                    if let Expression::CallExpression(ic) = init_inner
                        && let Expression::StaticMemberExpression(im) = strip_parens(&ic.callee)
                        && let Expression::StaticMemberExpression(im2) = strip_parens(&im.object)
                        && self
                            .p
                            .data
                            .model_accessor(&self.p.schema, im2.property.name.as_str())
                            .is_some()
                    {
                        return true;
                    }
                }
                !self.expr_reaches_db_in_ctx(ae, false)
            })
        });
        let mut rets = Vec::new();
        collect_direct_returns(&f.1.statements, &mut rets);
        args_non_db
            && !rets.is_empty()
            && rets.iter().all(|r| {
                matches!(
                    strip_parens(r),
                    Expression::ObjectExpression(_) | Expression::NullLiteral(_)
                )
            })
            && !self.class_reaches_db(cls, cls, false)
    }
    pub(super) fn bind_function_decl(&mut self, f: &'a Function<'a>) {
        let Some(symbol) = f.id.as_ref().and_then(|id| id.symbol_id.get()) else {
            return;
        };
        let env = self.capture_env(FuncKind::Function(f), Some(symbol));
        let func = Func {
            home: None,
            bound: Vec::new(),
            file: self.file(),
            kind: FuncKind::Function(f),
            this: Value::Unknown,
            lexical_via: Some(self.frame().via.clone()),
            name: f.id.as_ref().map(|id| id.name.as_str().to_owned()),
            env,
            this_bound: false,
        };
        self.frame_mut()
            .locals
            .insert(symbol, Value::Func(Rc::new(func)));
    }
}

/// Whether `v` is a function (or `OneOf` of functions / nullish) that never
/// reads `this`, `arguments` or `eval` when called as an object method.
fn value_is_this_free_fn(v: &Value<'_>) -> bool {
    match v {
        Value::Func(f) => match f.kind {
            FuncKind::Arrow(_) => true,
            FuncKind::Function(func) => {
                let (uses_this, uses_args) = super::escape::reads_this_or_arguments(func);
                !uses_this && !uses_args
            }
        },
        Value::OneOf(alts) => alts
            .iter()
            .all(|a| matches!(a, Value::Undefined | Value::Null) || value_is_this_free_fn(a)),
        _ => false,
    }
}

/// An object or array that holds objects or arrays.
/// Levels of objects and arrays in a value: 0 for a primitive, 1 for an
/// array of strings, 2 for an object of such arrays.
fn nesting(v: &Value<'_>) -> u32 {
    fn walk_cond(c: &CondObj<'_>, memo: &mut HashMap<(u8, usize), u32>) -> u32 {
        let key = (1, std::ptr::from_ref(c) as usize);
        if let Some(&n) = memo.get(&key) {
            return n;
        }
        let n = match c {
            CondObj::Leaf(CondLeaf::Obj(o)) => {
                let okey = (0, Rc::as_ptr(o) as usize);
                if let Some(&on) = memo.get(&okey) {
                    on
                } else {
                    let on = 1 + o
                        .props
                        .iter()
                        .map(|(_, v)| walk(v, memo))
                        .max()
                        .unwrap_or(0);
                    memo.insert(okey, on);
                    on
                }
            }
            CondObj::Leaf(_) => 1,
            CondObj::Branch {
                then, otherwise, ..
            } => walk_cond(then, memo).max(walk_cond(otherwise, memo)),
        };
        memo.insert(key, n);
        n
    }
    fn walk(v: &Value<'_>, memo: &mut HashMap<(u8, usize), u32>) -> u32 {
        match v {
            Value::Object(o) => {
                let key = (0, Rc::as_ptr(o) as usize);
                if let Some(&n) = memo.get(&key) {
                    return n;
                }
                let n = 1 + o
                    .props
                    .iter()
                    .map(|(_, v)| walk(v, memo))
                    .max()
                    .unwrap_or(0);
                memo.insert(key, n);
                n
            }
            Value::CondObj(c) => walk_cond(c, memo),
            Value::Array(items) => {
                let key = (2, Rc::as_ptr(items) as usize);
                if let Some(&n) = memo.get(&key) {
                    return n;
                }
                let n = 1 + items.iter().map(|v| walk(v, memo)).max().unwrap_or(0);
                memo.insert(key, n);
                n
            }
            Value::OneOf(alts) => {
                let key = (3, Rc::as_ptr(alts) as usize);
                if let Some(&n) = memo.get(&key) {
                    return n;
                }
                let n = alts.iter().map(|v| walk(v, memo)).max().unwrap_or(0);
                memo.insert(key, n);
                n
            }
            Value::Row(_) | Value::Rows { .. } | Value::Time(_) | Value::Instance(_) => 1,
            _ => 0,
        }
    }
    walk(v, &mut HashMap::new())
}

pub(super) fn name_hint(pattern: &BindingPattern<'_>) -> Option<String> {
    match pattern {
        BindingPattern::BindingIdentifier(id) => Some(id.name.as_str().to_owned()),
        BindingPattern::ObjectPattern(p) => p
            .properties
            .first()
            .and_then(|prop| prop.value.get_binding_identifier())
            .map(|id| id.name.as_str().to_owned()),
        _ => None,
    }
}

/// `v` with every random id it holds (`uuidv7()`) made an ordinary unknown
/// value: one the code may hand on before a create writes it.
pub(super) fn forget_random<'a>(v: Value<'a>) -> Value<'a> {
    if !value_contains(&v, &|x| matches!(x, Value::RandomId)) {
        return v;
    }
    // Borrow `v` for the entire rewrite so every `Rc` address in `memo` stays
    // alive until `memo` is dropped (no pointer-reuse ABA).
    fn rewrite_obj<'a>(o: &Rc<Obj<'a>>, memo: &mut HashMap<(u8, usize), Value<'a>>) -> Rc<Obj<'a>> {
        let key = (0, Rc::as_ptr(o) as usize);
        if let Some(Value::Object(cached)) = memo.get(&key) {
            return cached.clone();
        }
        let mut next = (**o).clone();
        next.props = o
            .props
            .iter()
            .map(|(k, v)| (k.clone(), rewrite(v, memo)))
            .collect();
        let rc = Rc::new(next);
        memo.insert(key, Value::Object(rc.clone()));
        rc
    }
    fn rewrite_cond<'a>(
        c: &Rc<CondObj<'a>>,
        memo: &mut HashMap<(u8, usize), Value<'a>>,
    ) -> Rc<CondObj<'a>> {
        let key = (1, Rc::as_ptr(c) as usize);
        if let Some(Value::CondObj(cached)) = memo.get(&key) {
            return cached.clone();
        }
        let next = match c.as_ref() {
            CondObj::Leaf(CondLeaf::Obj(o)) => CondObj::Leaf(CondLeaf::Obj(rewrite_obj(o, memo))),
            CondObj::Leaf(other) => CondObj::Leaf(other.clone()),
            CondObj::Branch {
                cond,
                site,
                then,
                otherwise,
            } => CondObj::Branch {
                cond: cond.clone(),
                site: site.clone(),
                then: rewrite_cond(then, memo),
                otherwise: rewrite_cond(otherwise, memo),
            },
        };
        let rc = Rc::new(next);
        memo.insert(key, Value::CondObj(rc.clone()));
        rc
    }
    fn rewrite<'a>(v: &Value<'a>, memo: &mut HashMap<(u8, usize), Value<'a>>) -> Value<'a> {
        match v {
            Value::RandomId => Value::Unknown,
            Value::Object(o) => Value::Object(rewrite_obj(o, memo)),
            Value::CondObj(c) => Value::CondObj(rewrite_cond(c, memo)),
            Value::Array(items) => {
                let key = (2, Rc::as_ptr(items) as usize);
                if let Some(cached) = memo.get(&key) {
                    return cached.clone();
                }
                let next = Value::Array(Rc::new(items.iter().map(|x| rewrite(x, memo)).collect()));
                memo.insert(key, next.clone());
                next
            }
            other => other.clone(),
        }
    }
    rewrite(&v, &mut HashMap::new())
}

/// Whether `v`, or any value nested in its objects and arrays, satisfies `pred`.
pub(super) fn value_contains(v: &Value<'_>, pred: &impl Fn(&Value<'_>) -> bool) -> bool {
    fn walk_cond(
        c: &CondObj<'_>,
        pred: &impl Fn(&Value<'_>) -> bool,
        seen: &mut HashSet<(u8, usize)>,
    ) -> bool {
        if !seen.insert((1, std::ptr::from_ref(c) as usize)) {
            return false;
        }
        match c {
            CondObj::Leaf(CondLeaf::Obj(o)) => {
                if !seen.insert((0, Rc::as_ptr(o) as usize)) {
                    return false;
                }
                o.props.iter().any(|(_, v)| walk(v, pred, seen))
            }
            CondObj::Leaf(_) => false,
            CondObj::Branch {
                then, otherwise, ..
            } => walk_cond(then, pred, seen) || walk_cond(otherwise, pred, seen),
        }
    }
    fn walk(
        v: &Value<'_>,
        pred: &impl Fn(&Value<'_>) -> bool,
        seen: &mut HashSet<(u8, usize)>,
    ) -> bool {
        if pred(v) {
            return true;
        }
        match v {
            Value::Object(o) => {
                if !seen.insert((0, Rc::as_ptr(o) as usize)) {
                    return false;
                }
                o.props.iter().any(|(_, v)| walk(v, pred, seen))
            }
            Value::CondObj(c) => walk_cond(c, pred, seen),
            Value::Guarded {
                value, fallback, ..
            } => walk(value, pred, seen) || walk(fallback, pred, seen),
            Value::Array(items) => {
                if !seen.insert((2, Rc::as_ptr(items) as usize)) {
                    return false;
                }
                items.iter().any(|v| walk(v, pred, seen))
            }
            Value::Reaching(items) => {
                if !seen.insert((3, Rc::as_ptr(items) as usize)) {
                    return false;
                }
                items.iter().any(|v| walk(v, pred, seen))
            }
            Value::OneOf(items) => {
                if !seen.insert((4, Rc::as_ptr(items) as usize)) {
                    return false;
                }
                items.iter().any(|v| walk(v, pred, seen))
            }
            _ => false,
        }
    }
    walk(v, pred, &mut HashSet::new())
}

/// The value at a property path inside `v`, when the extractor can follow it.
pub(super) fn path_value<'a>(v: &Value<'a>, path: &[String]) -> Option<Value<'a>> {
    let mut cur = v.clone();
    for key in path {
        cur = match &cur {
            Value::Name(n) => Value::Name(n.child(key)),
            Value::Object(o) => o.get(key),
            _ => return None,
        };
    }
    Some(cur)
}

/// Whether a binding pattern holds a default value anywhere.
pub(super) fn has_default(pattern: &BindingPattern<'_>) -> bool {
    match pattern {
        BindingPattern::BindingIdentifier(_) => false,
        BindingPattern::AssignmentPattern(_) => true,
        BindingPattern::ObjectPattern(p) => {
            p.properties.iter().any(|prop| has_default(&prop.value))
                || p.rest.as_ref().is_some_and(|r| has_default(&r.argument))
        }
        BindingPattern::ArrayPattern(p) => {
            p.elements.iter().flatten().any(has_default)
                || p.rest.as_ref().is_some_and(|r| has_default(&r.argument))
        }
    }
}

pub(super) fn collect_mutable_ids_dedup(values: &[Value<'_>]) -> Vec<u32> {
    let mut ids = Vec::new();
    let mut visited = HashSet::new();
    for v in values {
        collect_mutable_ids(v, &mut ids, &mut visited);
    }
    ids.sort_unstable();
    ids.dedup();
    ids
}

pub(super) fn is_tracked_scalar(v: &Value<'_>) -> bool {
    match v {
        Value::Str(_)
        | Value::Num(_)
        | Value::Bool(_)
        | Value::Null
        | Value::Undefined
        | Value::DefinedScalar
        | Value::RandomId
        | Value::Status(_)
        | Value::Number(_)
        | Value::Name(_) => true,
        Value::Decimal(inner) => is_tracked_scalar(inner),
        _ => false,
    }
}

/// Collects every `Value::Mutable(id)` nested in `v`, including through
/// captured closure environments and constructed class instances (#73 R1 #14).
fn collect_mutable_ids(v: &Value<'_>, out: &mut Vec<u32>, visited: &mut HashSet<(u8, usize)>) {
    fn walk_cond(c: &CondObj<'_>, out: &mut Vec<u32>, visited: &mut HashSet<(u8, usize)>) {
        if !visited.insert((1, std::ptr::from_ref(c) as usize)) {
            return;
        }
        match c {
            CondObj::Leaf(CondLeaf::Obj(o)) => {
                if visited.insert((0, Rc::as_ptr(o) as usize)) {
                    for (_, val) in &o.props {
                        collect_mutable_ids(val, out, visited);
                    }
                }
            }
            CondObj::Leaf(_) => {}
            CondObj::Branch {
                then, otherwise, ..
            } => {
                walk_cond(then, out, visited);
                walk_cond(otherwise, out, visited);
            }
        }
    }
    match v {
        Value::Mutable(id) => out.push(*id),
        Value::Object(o) => {
            if visited.insert((0, Rc::as_ptr(o) as usize)) {
                for (_, val) in &o.props {
                    collect_mutable_ids(val, out, visited);
                }
            }
        }
        Value::CondObj(c) => walk_cond(c, out, visited),
        Value::Guarded {
            value, fallback, ..
        } => {
            collect_mutable_ids(value, out, visited);
            collect_mutable_ids(fallback, out, visited);
        }
        Value::Array(items) => {
            if visited.insert((2, Rc::as_ptr(items) as usize)) {
                for item in items.iter() {
                    collect_mutable_ids(item, out, visited);
                }
            }
        }
        Value::OneOf(items) => {
            if visited.insert((3, Rc::as_ptr(items) as usize)) {
                for item in items.iter() {
                    collect_mutable_ids(item, out, visited);
                }
            }
        }
        Value::Reaching(items) => {
            if visited.insert((4, Rc::as_ptr(items) as usize)) {
                for item in items.iter() {
                    collect_mutable_ids(item, out, visited);
                }
            }
        }
        Value::Func(f) => {
            if visited.insert((5, Rc::as_ptr(f) as usize)) {
                for b in &f.bound {
                    collect_mutable_ids(b, out, visited);
                }
                collect_mutable_ids(&f.this, out, visited);
                if let Some(env) = &f.env {
                    for val in env.values() {
                        collect_mutable_ids(val, out, visited);
                    }
                }
            }
        }
        Value::Instance(inst) => {
            if visited.insert((6, Rc::as_ptr(inst) as usize))
                && let Some(fields) = &inst.fields
            {
                for val in fields.values() {
                    collect_mutable_ids(val, out, visited);
                }
            }
        }
        _ => {}
    }
}

/// Collects the symbols lexically referenced inside `f`'s parameters or body,
/// or `None` when `f`'s file calls direct `eval` (which may read any local).
fn func_referenced_symbols<'a>(
    p: &crate::project::Project<'a>,
    f: &super::super::value::Func<'a>,
) -> Option<HashSet<SymbolId>> {
    if super::super::escape::calls_eval(p, f.file) {
        return None;
    }
    let sem = &p.files[f.file].semantic;
    struct Refs<'s, 'a> {
        sem: &'s oxc_semantic::Semantic<'a>,
        syms: HashSet<SymbolId>,
    }
    impl<'a> oxc_ast_visit::Visit<'a> for Refs<'_, 'a> {
        fn visit_identifier_reference(&mut self, it: &oxc_ast::ast::IdentifierReference<'a>) {
            if let Some(ref_id) = it.reference_id.get()
                && let Some(sym) = self.sem.scoping().get_reference(ref_id).symbol_id()
            {
                self.syms.insert(sym);
            }
        }
    }
    let mut refs = Refs {
        sem,
        syms: HashSet::new(),
    };
    match f.kind {
        super::super::value::FuncKind::Function(func) => {
            oxc_ast_visit::walk::walk_formal_parameters(&mut refs, &func.params);
            if let Some(body) = &func.body {
                oxc_ast_visit::Visit::visit_function_body(&mut refs, body);
            }
        }
        super::super::value::FuncKind::Arrow(arrow) => {
            oxc_ast_visit::walk::walk_formal_parameters(&mut refs, &arrow.params);
            match &arrow.body {
                oxc_ast::ast::ArrowFunctionBody::FunctionBody(body) => {
                    oxc_ast_visit::Visit::visit_function_body(&mut refs, body);
                }
                other => {
                    if let Some(e) = other.as_expression() {
                        oxc_ast_visit::Visit::visit_expression(&mut refs, e);
                    }
                }
            }
        }
    }
    Some(refs.syms)
}

#[derive(Clone, Copy)]
enum TargetExprMode<'k> {
    Generic,
    Builtin {
        keys: Option<&'k [String]>,
        spread_tuple: bool,
    },
}

impl<'k> TargetExprMode<'k> {
    fn is_builtin(self) -> bool {
        matches!(self, TargetExprMode::Builtin { .. })
    }
    fn keys(self) -> Option<&'k [String]> {
        match self {
            TargetExprMode::Generic => None,
            TargetExprMode::Builtin { keys, .. } => keys,
        }
    }
    fn walks_array(self) -> bool {
        matches!(
            self,
            TargetExprMode::Generic
                | TargetExprMode::Builtin {
                    spread_tuple: true,
                    ..
                }
        )
    }
    fn for_array_element(self) -> Self {
        match self {
            TargetExprMode::Generic => TargetExprMode::Generic,
            TargetExprMode::Builtin { keys, .. } => TargetExprMode::Builtin {
                keys,
                spread_tuple: false,
            },
        }
    }
}

enum ArgExprLookup<'a> {
    Exact(&'a Expression<'a>),
    SpreadFallback(Vec<&'a Expression<'a>>),
    None,
}

/// Maps an evaluated argument index `idx` back to its AST expression, unfolding
/// statically-known `...[a, b]` array literal spreads and falling back cleanly
/// if an opaque spread appears at or before `idx` (#209).
fn expr_for_arg_index<'a>(arg_nodes: &'a [Argument<'a>], idx: usize) -> ArgExprLookup<'a> {
    let mut pos = 0usize;
    let mut fallback: Vec<&'a Expression<'a>> = Vec::new();
    let mut saw_opaque_spread = false;
    for arg in arg_nodes {
        match arg {
            Argument::SpreadElement(s) => {
                if !saw_opaque_spread
                    && let Expression::ArrayExpression(arr) = strip_parens(&s.argument)
                    && !arr.elements.iter().any(|e| {
                        matches!(e, oxc_ast::ast::ArrayExpressionElement::SpreadElement(_))
                    })
                {
                    for elem in &arr.elements {
                        if pos == idx {
                            return elem
                                .as_expression()
                                .map_or(ArgExprLookup::None, ArgExprLookup::Exact);
                        }
                        pos += 1;
                    }
                } else {
                    saw_opaque_spread = true;
                    fallback.push(&s.argument);
                }
            }
            other => {
                if !saw_opaque_spread {
                    if pos == idx {
                        return other
                            .as_expression()
                            .map_or(ArgExprLookup::None, ArgExprLookup::Exact);
                    }
                    pos += 1;
                } else if let Some(e) = other.as_expression() {
                    fallback.push(e);
                }
            }
        }
    }
    if saw_opaque_spread && !fallback.is_empty() {
        ArgExprLookup::SpreadFallback(fallback)
    } else {
        ArgExprLookup::None
    }
}

fn current_this_target<'a>(this: &Value<'a>) -> Option<(ClassRef<'a>, bool)> {
    match this {
        Value::Instance(inst) => Some((inst.class, false)),
        Value::Class(c) => Some((*c, true)),
        _ => None,
    }
}

/// Resolves the lexically enclosing class and static-ness for a declaration
/// node when its defining frame has already returned (escaped closures, #209).
fn enclosing_class_for_node<'a>(
    file: FileId,
    semantic: &oxc_semantic::Semantic<'a>,
    node_id: oxc_semantic::NodeId,
) -> Option<(ClassRef<'a>, bool)> {
    let mut is_static = false;
    let mut saw_member = false;
    for ancestor in semantic.nodes().ancestors(node_id) {
        match ancestor.kind() {
            oxc_ast::AstKind::MethodDefinition(m) if !saw_member => {
                is_static = m.r#static;
                saw_member = true;
            }
            oxc_ast::AstKind::PropertyDefinition(p) if !saw_member => {
                is_static = p.r#static;
                saw_member = true;
            }
            oxc_ast::AstKind::StaticBlock(_) if !saw_member => {
                is_static = true;
                saw_member = true;
            }
            oxc_ast::AstKind::Class(class) => {
                return Some((ClassRef { file, class }, is_static));
            }
            _ => {}
        }
    }
    None
}

/// Collects default expressions (`AssignmentPattern::right`) applicable to
/// `sym` inside a destructuring or parameter `BindingPattern` (#209).
fn collect_binding_defaults<'a>(
    pattern: &'a BindingPattern<'a>,
    sym: SymbolId,
    out: &mut Vec<&'a Expression<'a>>,
) {
    match pattern {
        BindingPattern::BindingIdentifier(_) => {}
        BindingPattern::AssignmentPattern(p) => {
            if pattern_binds_sym(&p.left, sym) {
                out.push(&p.right);
            }
            collect_binding_defaults(&p.left, sym, out);
        }
        BindingPattern::ObjectPattern(p) => {
            for prop in &p.properties {
                collect_binding_defaults(&prop.value, sym, out);
            }
            if let Some(rest) = &p.rest {
                collect_binding_defaults(&rest.argument, sym, out);
            }
        }
        BindingPattern::ArrayPattern(p) => {
            for elem in p.elements.iter().flatten() {
                collect_binding_defaults(elem, sym, out);
            }
            if let Some(rest) = &p.rest {
                collect_binding_defaults(&rest.argument, sym, out);
            }
        }
    }
}

fn pattern_binds_sym(pattern: &BindingPattern<'_>, sym: SymbolId) -> bool {
    match pattern {
        BindingPattern::BindingIdentifier(id) => id.symbol_id.get() == Some(sym),
        BindingPattern::AssignmentPattern(p) => pattern_binds_sym(&p.left, sym),
        BindingPattern::ObjectPattern(p) => {
            p.properties
                .iter()
                .any(|prop| pattern_binds_sym(&prop.value, sym))
                || p.rest
                    .as_ref()
                    .is_some_and(|r| pattern_binds_sym(&r.argument, sym))
        }
        BindingPattern::ArrayPattern(p) => {
            p.elements
                .iter()
                .flatten()
                .any(|e| pattern_binds_sym(e, sym))
                || p.rest
                    .as_ref()
                    .is_some_and(|r| pattern_binds_sym(&r.argument, sym))
        }
    }
}

fn is_non_target_leaf_value(v: &Value<'_>, is_builtin: bool) -> bool {
    if !is_builtin && matches!(v, Value::Func(_)) {
        return true;
    }
    matches!(
        v,
        Value::Db(_)
            | Value::Delegate(..)
            | Value::Namespace
            | Value::Enum(_)
            | Value::Str(_)
            | Value::Num(_)
            | Value::Bool(_)
            | Value::Null
            | Value::Undefined
            | Value::Template(_)
            | Value::DecimalCtor
            | Value::IdGenerator
            | Value::RandomId
            | Value::Status(_)
            | Value::Count(_)
            | Value::Number(_)
    )
}

fn immediate_member_parent<'a>(
    expr: &'a Expression<'a>,
) -> Option<(&'a Expression<'a>, Option<String>)> {
    match strip_parens(expr) {
        Expression::StaticMemberExpression(m) => {
            Some((&m.object, Some(m.property.name.as_str().to_owned())))
        }
        Expression::PrivateFieldExpression(m) => {
            Some((&m.object, Some(format!("#{}", m.field.name))))
        }
        Expression::ComputedMemberExpression(m) => {
            let key = match strip_parens(&m.expression) {
                Expression::StringLiteral(s) => s.value.as_str().map(str::to_owned),
                _ => None,
            };
            Some((&m.object, key))
        }
        Expression::ChainExpression(c) => match &c.expression {
            ChainElement::StaticMemberExpression(m) => {
                Some((&m.object, Some(m.property.name.as_str().to_owned())))
            }
            ChainElement::PrivateFieldExpression(m) => {
                Some((&m.object, Some(format!("#{}", m.field.name))))
            }
            ChainElement::ComputedMemberExpression(m) => {
                let key = match strip_parens(&m.expression) {
                    Expression::StringLiteral(s) => s.value.as_str().map(str::to_owned),
                    _ => None,
                };
                Some((&m.object, key))
            }
            _ => None,
        },
        _ => None,
    }
}

fn collect_cond_obj_values<'a>(
    c: &Rc<CondObj<'a>>,
    out: &mut Vec<Value<'a>>,
    seen: &mut HashSet<(u8, usize)>,
) {
    if !seen.insert((3, Rc::as_ptr(c) as usize)) {
        return;
    }
    match c.as_ref() {
        CondObj::Leaf(CondLeaf::Obj(o)) => {
            if seen.insert((2, Rc::as_ptr(o) as usize)) {
                for (_, v) in &o.props {
                    out.push(v.clone());
                }
            }
        }
        CondObj::Leaf(_) => {}
        CondObj::Branch {
            then, otherwise, ..
        } => {
            collect_cond_obj_values(then, out, seen);
            collect_cond_obj_values(otherwise, out, seen);
        }
    }
}

fn value_aliases_name_or_row(caller_val: &Value<'_>, param_val: &Value<'_>) -> bool {
    match (caller_val, param_val) {
        (Value::Name(cn), Value::Name(pn)) => {
            cn.root == pn.root && (pn.path.starts_with(&cn.path) || cn.path.starts_with(&pn.path))
        }
        (Value::Row(cr), Value::Row(pr)) => cr.bind == pr.bind,
        (Value::Row(cr), Value::Name(pn)) => pn.root == ops::Root::Bind(cr.bind),
        (Value::Name(cn), Value::Row(pr)) => cn.root == ops::Root::Bind(pr.bind),
        (Value::OneOf(alts), _) => alts.iter().any(|a| value_aliases_name_or_row(a, param_val)),
        (_, Value::OneOf(alts)) => alts
            .iter()
            .any(|a| value_aliases_name_or_row(caller_val, a)),
        _ => false,
    }
}

/// If `expr` is a member chain rooted at `this.<field>` (or dynamic `this[k]`),
/// returns `(class, is_static, outermost_field)` for the given `this_target`.
fn root_this_field_for_target<'a>(
    mut expr: &'a Expression<'a>,
    this_target: Option<(ClassRef<'a>, bool)>,
) -> Option<(ClassRef<'a>, bool, Option<String>)> {
    let (class, is_static) = this_target?;
    let mut saw_member = false;
    let mut outer_field: Option<String> = None;
    loop {
        match strip_parens(expr) {
            Expression::ThisExpression(_) => {
                if !saw_member {
                    return None;
                }
                return Some((class, is_static, outer_field));
            }
            Expression::StaticMemberExpression(m) => {
                saw_member = true;
                outer_field = Some(m.property.name.as_str().to_owned());
                expr = &m.object;
            }
            Expression::PrivateFieldExpression(m) => {
                saw_member = true;
                outer_field = Some(format!("#{}", m.field.name));
                expr = &m.object;
            }
            Expression::ComputedMemberExpression(m) => {
                saw_member = true;
                outer_field = match strip_parens(&m.expression) {
                    Expression::StringLiteral(s) => s.value.as_str().map(str::to_owned),
                    _ => None,
                };
                expr = &m.object;
            }
            Expression::ChainExpression(c) => match &c.expression {
                ChainElement::StaticMemberExpression(m) => {
                    saw_member = true;
                    outer_field = Some(m.property.name.as_str().to_owned());
                    expr = &m.object;
                }
                ChainElement::PrivateFieldExpression(m) => {
                    saw_member = true;
                    outer_field = Some(format!("#{}", m.field.name));
                    expr = &m.object;
                }
                ChainElement::ComputedMemberExpression(m) => {
                    saw_member = true;
                    outer_field = match strip_parens(&m.expression) {
                        Expression::StringLiteral(s) => s.value.as_str().map(str::to_owned),
                        _ => None,
                    };
                    expr = &m.object;
                }
                ChainElement::TSNonNullExpression(t) => expr = &t.expression,
                ChainElement::CallExpression(_) => return None,
            },
            _ => return None,
        }
    }
}

/// The root identifier of a member chain (`a.b[0].c` -> `a`), if any.
fn root_identifier<'a>(mut expr: &'a Expression<'a>) -> Option<&'a IdentifierReference<'a>> {
    loop {
        match strip_parens(expr) {
            Expression::Identifier(id) => return Some(id),
            Expression::StaticMemberExpression(m) => expr = &m.object,
            Expression::ComputedMemberExpression(m) => expr = &m.object,
            Expression::PrivateFieldExpression(m) => expr = &m.object,
            Expression::ChainExpression(c) => match &c.expression {
                ChainElement::StaticMemberExpression(m) => expr = &m.object,
                ChainElement::ComputedMemberExpression(m) => expr = &m.object,
                ChainElement::PrivateFieldExpression(m) => expr = &m.object,
                ChainElement::TSNonNullExpression(t) => expr = &t.expression,
                ChainElement::CallExpression(_) => return None,
            },
            _ => return None,
        }
    }
}

/// JS property key string for a finite number (e.g. `0.0` -> `"0"`).
pub(super) fn js_num_key(n: f64) -> String {
    if n == 0.0 {
        "0".to_owned()
    } else if n.fract() == 0.0 && n.abs() < 1e15 {
        format!("{}", n as i64)
    } else {
        n.to_string()
    }
}

impl<'p, 'a> Extractor<'p, 'a> {
    /// Side-effect-free predicate for values containing only plain data
    /// (primitives, numbers, decimals, times, rows/names/statuses, non-DB
    /// mutables, and closed objects/arrays/choices of the same — never DB
    /// handles, functions, classes, instances, after-commit queues, ambient
    /// contexts, or unresolved deps).
    pub(crate) fn is_plain_value(&self, v: &Value<'_>) -> bool {
        fn walk_cond(
            ex: &Extractor<'_, '_>,
            c: &super::super::value::CondObj<'_>,
            seen: &mut HashSet<(u8, usize)>,
        ) -> bool {
            let ptr = std::ptr::from_ref(c) as usize;
            if !seen.insert((2, ptr)) {
                return true;
            }
            match c {
                super::super::value::CondObj::Leaf(super::super::value::CondLeaf::Obj(o)) => {
                    let optr = Rc::as_ptr(o) as usize;
                    if !seen.insert((1, optr)) {
                        return true;
                    }
                    !o.opaque && o.props.iter().all(|(_, v)| walk(ex, v, seen))
                }
                super::super::value::CondObj::Leaf(_) => true,
                super::super::value::CondObj::Branch {
                    then, otherwise, ..
                } => walk_cond(ex, then, seen) && walk_cond(ex, otherwise, seen),
            }
        }
        fn walk(ex: &Extractor<'_, '_>, v: &Value<'_>, seen: &mut HashSet<(u8, usize)>) -> bool {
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
                | Value::Cond(_)
                | Value::Enum(_)
                | Value::Number(_)
                | Value::Time(_)
                | Value::RandomId
                | Value::DefinedScalar => true,
                Value::Mutable(id) => {
                    !ex.process_db.containers.contains(id)
                        && !ex.process_db.class_containers.contains(id)
                        && !ex.process_db.sql_containers.contains(id)
                        && !ex.summary_arg_containers.contains(id)
                }
                Value::Decimal(inner) => walk(ex, inner, seen),
                Value::Guarded {
                    value, fallback, ..
                } => walk(ex, value, seen) && walk(ex, fallback, seen),
                Value::Array(items) => {
                    if !seen.insert((0, Rc::as_ptr(items) as usize)) {
                        return true;
                    }
                    items.iter().all(|item| walk(ex, item, seen))
                }
                Value::Object(o) => {
                    if !seen.insert((1, Rc::as_ptr(o) as usize)) {
                        return true;
                    }
                    !o.opaque && o.props.iter().all(|(_, v)| walk(ex, v, seen))
                }
                Value::OneOf(alts) => {
                    if !seen.insert((3, Rc::as_ptr(alts) as usize)) {
                        return true;
                    }
                    alts.iter().all(|a| walk(ex, a, seen))
                }
                Value::CondObj(c) => walk_cond(ex, c, seen),
                _ => false,
            }
        }
        walk(self, v, &mut HashSet::new())
    }

    fn is_plain_value_allow_opaque(&self, v: &Value<'_>) -> bool {
        match v {
            Value::Object(o) if o.opaque => o.props.iter().all(|(_, pv)| self.is_plain_value(pv)),
            other => self.is_plain_value(other),
        }
    }
}

fn collect_direct_returns<'a>(
    stmts: &'a [oxc_ast::ast::Statement<'a>],
    out: &mut Vec<&'a Expression<'a>>,
) {
    use oxc_ast::ast::Statement;
    for stmt in stmts {
        match stmt {
            Statement::ReturnStatement(r) => {
                if let Some(arg) = &r.argument {
                    out.push(arg);
                }
            }
            Statement::BlockStatement(b) => collect_direct_returns(&b.body, out),
            Statement::IfStatement(i) => {
                collect_direct_returns(std::slice::from_ref(&i.consequent), out);
                if let Some(alt) = &i.alternate {
                    collect_direct_returns(std::slice::from_ref(alt), out);
                }
            }
            Statement::SwitchStatement(s) => {
                for c in &s.cases {
                    collect_direct_returns(&c.consequent, out);
                }
            }
            Statement::TryStatement(t) => {
                collect_direct_returns(&t.block.body, out);
                if let Some(h) = &t.handler {
                    collect_direct_returns(&h.body.body, out);
                }
                if let Some(f) = &t.finalizer {
                    collect_direct_returns(&f.body, out);
                }
            }
            Statement::ForStatement(f) => {
                collect_direct_returns(std::slice::from_ref(&f.body), out)
            }
            Statement::ForInStatement(f) => {
                collect_direct_returns(std::slice::from_ref(&f.body), out)
            }
            Statement::ForOfStatement(f) => {
                collect_direct_returns(std::slice::from_ref(&f.body), out)
            }
            Statement::WhileStatement(w) => {
                collect_direct_returns(std::slice::from_ref(&w.body), out)
            }
            Statement::DoWhileStatement(w) => {
                collect_direct_returns(std::slice::from_ref(&w.body), out)
            }
            Statement::LabeledStatement(l) => {
                collect_direct_returns(std::slice::from_ref(&l.body), out)
            }
            _ => {}
        }
    }
}
