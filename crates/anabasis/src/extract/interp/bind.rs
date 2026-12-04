//! Pattern destructuring, local bindings, mutation and dirtiness tracking.

use std::collections::{HashMap, HashSet};
use std::rc::Rc;

use oxc_ast::ast::{
    Argument, AssignmentTarget, AssignmentTargetMaybeDefault, AssignmentTargetProperty,
    BindingPattern, Expression, Function, IdentifierReference, SimpleAssignmentTarget,
};
use oxc_semantic::SymbolId;
use oxc_span::{GetSpan, Span};

use super::super::Extractor;
use super::super::ops::{self, ICond, IOp, Name};
use super::super::value::{ClassRef, CondLeaf, CondObj, Func, FuncKind, Obj, Value};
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
        if self.is_mutated(file, symbol) {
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
        let unstable = match &value {
            Value::OneOf(alts) => alts.iter().any(|a| {
                matches!(a, Value::Object(_) | Value::CondObj(_) | Value::Array(_))
                    && (self.escapes(file, symbol, nesting(a)) || self.object_may_change(a))
            }),
            Value::Object(o) => {
                let safe_methods = self.this_free_object_methods(o);
                self.escapes_with_safe_methods(file, symbol, nesting(&value), &safe_methods)
                    || self.object_may_change(&value)
            }
            Value::CondObj(_) => {
                self.escapes(file, symbol, nesting(&value)) || self.object_may_change(&value)
            }
            Value::Array(_) => self.escapes(file, symbol, nesting(&value)),
            _ => false,
        };
        if unstable {
            self.make_dirty(&value);
            if self.value_reaches_db_in_ctx(&value) {
                return Value::Reaching(Rc::new(vec![value]));
            }
            let id = self.fresh_mutable(file, symbol);
            if self.value_has_sql(&value) {
                self.process_db.sql_containers.insert(id);
            }
            if self.value_reaches_db_or_class(&value) {
                self.taint_class_mutable(id);
            }
            if self.has_summary_arg(&value) {
                self.taint_summary_arg_mutable(id);
            }
            self.link_nested_mutables(id, &value);
            return Value::Mutable(id);
        }
        match &value {
            Value::Name(_) | Value::Row(_) if self.written_through(file, symbol) => {
                self.make_dirty(&value);
                Value::Unknown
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
    pub(super) fn link_mutable_pair(&mut self, a: u32, b: u32) {
        if a == b {
            return;
        }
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
    /// Marks `id` and every linked process-local mutable container as holding
    /// a DB-reaching class constructor without touching `shared_db` (#205).
    pub(crate) fn taint_class_mutable(&mut self, id: u32) {
        let mut stack = vec![id];
        while let Some(cur) = stack.pop() {
            if !self.process_db.class_containers.insert(cur) {
                continue;
            }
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
                            self.shared_db.props.insert(k);
                        }
                        None => {
                            self.process_db.written_any_prop = true;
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
        match prop {
            Some("assign") if is_object_call && args.len() >= 2 => {
                let mut named_keys: Vec<String> = Vec::new();
                let mut dynamic_source = false;
                for src in &args[1..] {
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
                    self.taint_target_object(&args[0], keys);
                    if let Some(target_expr) = arg_nodes.first().and_then(Argument::as_expression) {
                        self.taint_expr_target(target_expr, &args[0], db_arg, span);
                    }
                }
            }
            Some("defineProperty") if (is_object_call || is_reflect_call) && args.len() >= 2 => {
                let key = match &args[1] {
                    Value::Str(s) => Some(s.clone()),
                    Value::Num(n) if n.is_finite() => Some(js_num_key(*n)),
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
                self.taint_target_object(&args[0], keys);
                if let Some(target_expr) = arg_nodes.first().and_then(Argument::as_expression) {
                    self.taint_expr_target(target_expr, &args[0], db_arg, span);
                }
            }
            Some("set") if is_reflect_call && args.len() >= 2 => {
                let key = match &args[1] {
                    Value::Str(s) => Some(s.clone()),
                    Value::Num(n) if n.is_finite() => Some(js_num_key(*n)),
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
                self.taint_target_object(&args[0], keys);
                if let Some(target_expr) = arg_nodes.first().and_then(Argument::as_expression) {
                    self.taint_expr_target(target_expr, &args[0], db_arg, span);
                }
                if let Some(recv_arg) = args.get(3) {
                    self.taint_target_object(recv_arg, keys);
                }
            }
            Some("defineProperties" | "setPrototypeOf")
                if (is_object_call || is_reflect_call) && !args.is_empty() =>
            {
                self.taint_target_object(&args[0], None);
                if let Some(target_expr) = arg_nodes.first().and_then(Argument::as_expression) {
                    self.taint_expr_target(target_expr, &args[0], db_arg, span);
                }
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
                    self.taint_expr_target(obj_expr, recv, db_arg, span);
                    if !self.summarizing.is_empty() {
                        self.taint_target_object(recv, None);
                    }
                }
                // Unknown function or aliased writer (`assign(this, { hidden: d })`,
                // `stash(globalMap, d)`): taint passed instances, classes, and
                // non-DB container bindings (#73 R2 #2b).
                for (i, arg) in args.iter().enumerate() {
                    if matches!(arg, Value::Instance(_) | Value::Class(_) | Value::OneOf(_)) {
                        self.taint_target_object(arg, None);
                    } else if matches!(
                        arg,
                        Value::Unknown | Value::SummaryArg | Value::Name(_) | Value::Row(_)
                    ) && let Some(arg_expr) =
                        arg_nodes.get(i).and_then(Argument::as_expression)
                    {
                        self.taint_expr_target(arg_expr, arg, db_arg, span);
                    }
                }
            }
        }
    }
    /// Taints a receiver/argument expression (`registry`, `this.map`, `ns.box`)
    /// mutated by an unknown call such as `registry.set('k', d)`.
    fn taint_expr_target(
        &mut self,
        expr: &'a Expression<'a>,
        val: &Value<'a>,
        db_arg: &Value<'a>,
        span: Span,
    ) {
        if matches!(
            val,
            Value::Instance(_) | Value::Class(_) | Value::Mutable(_)
        ) {
            return;
        }
        if let Some(root_id) = root_identifier(expr)
            && self.symbol_of(self.file(), root_id).is_some()
        {
            self.record_binding_db_write(root_id, db_arg, span);
            let file = self.file();
            if let Some(sym) = self.symbol_of(file, root_id) {
                let scoping = self.p.files[file].semantic.scoping();
                if scoping.symbol_scope_id(sym) == scoping.root_scope_id() {
                    self.record_namespace_member_write(file, sym, expr);
                }
            }
        } else if let Some((class, field)) = self.root_this_field(expr) {
            self.shared_db.fields.insert((class.key(), field));
        }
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
                            if promote_shared {
                                self.shared_db.props.insert(k.clone());
                            }
                        }
                    }
                    None => {
                        self.process_db.written_any_prop = true;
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
                        if !self.summarizing.is_empty() {
                            self.shared_db.props.insert(k.clone());
                        }
                    }
                }
                None => {
                    self.process_db.written_any_prop = true;
                    if !self.summarizing.is_empty() {
                        self.shared_db.any_prop = true;
                    }
                }
            },
            Value::Unknown | Value::SummaryArg | Value::Name(_) | Value::Row(_) => match keys {
                Some(ks) => {
                    for k in ks {
                        self.process_db.written_props.insert(k.clone());
                        self.shared_db.props.insert(k.clone());
                    }
                }
                None => {
                    self.process_db.written_any_prop = true;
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
                self.dirty_member_write(&obj);
                self.maybe_setter_havoc(&obj, Some(s.property.name.as_str()), span);
            }
            SimpleAssignmentTarget::ComputedMemberExpression(c) => {
                let obj = self.eval(&c.object);
                let key = self.eval(&c.expression);
                let prop = match &key {
                    Value::Str(s) => Some(s.clone()),
                    Value::Num(n) if n.is_finite() => Some(js_num_key(*n)),
                    _ => None,
                };
                self.dirty_member_write(&obj);
                self.maybe_setter_havoc(&obj, prop.as_deref(), span);
            }
            SimpleAssignmentTarget::PrivateFieldExpression(p) => {
                let obj = self.eval(&p.object);
                let key = format!("#{}", p.field.name);
                self.dirty_member_write(&obj);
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
                } else {
                    self.record_binding_mutable_write(id, rhs);
                }
            }
            AssignmentTarget::StaticMemberExpression(s) => {
                let obj = self.eval(&s.object);
                let prop = s.property.name.as_str();
                self.dirty_member_write(&obj);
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
                self.dirty_member_write(&obj);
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
                self.dirty_member_write(&obj);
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
                self.dirty_member_write(&obj);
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
                self.dirty_member_write(&obj);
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
                self.dirty_member_write(&obj);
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
                }
            }
            Value::Class(class) => {
                for id in ids {
                    self.process_db.mutable_fields.entry(id).or_default().push((
                        class.key(),
                        prop.map(str::to_owned),
                        true,
                    ));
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
                    }
                } else {
                    for id in ids {
                        self.process_db
                            .mutable_props
                            .entry(id)
                            .or_default()
                            .push(prop.map(str::to_owned));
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
        let reaching = Value::Reaching(Rc::new(vec![rhs.clone()]));
        for frame in self.frames.iter_mut().rev() {
            if frame.file == file && frame.locals.contains_key(&sym) {
                if !matches!(frame.locals.get(&sym), Some(Value::Reaching(_))) {
                    frame.locals.insert(sym, reaching);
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
                        if promote_shared {
                            self.shared_db.props.insert(key.to_owned());
                        }
                    }
                    None => {
                        self.process_db.written_any_prop = true;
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
                    }
                    None => {
                        self.process_db.written_any_prop = true;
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
                    export_name = match &m.expression {
                        Expression::StringLiteral(s) => s.value.as_str().map(str::to_owned),
                        _ => None,
                    };
                    expr = &m.object;
                }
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
    fn root_this_field(&self, mut expr: &'a Expression<'a>) -> Option<(ClassRef<'a>, String)> {
        let mut outer_field: Option<String> = None;
        loop {
            match strip_parens(expr) {
                Expression::ThisExpression(_) => {
                    let field = outer_field?;
                    let class = match &self.frame().this {
                        Value::Instance(inst) => inst.class,
                        Value::Class(c) => *c,
                        _ => return None,
                    };
                    return Some((class, field));
                }
                Expression::StaticMemberExpression(m) => {
                    outer_field = Some(m.property.name.as_str().to_owned());
                    expr = &m.object;
                }
                Expression::PrivateFieldExpression(m) => {
                    outer_field = Some(format!("#{}", m.field.name));
                    expr = &m.object;
                }
                Expression::ComputedMemberExpression(m) => {
                    outer_field = match &m.expression {
                        Expression::StringLiteral(s) => s.value.as_str().map(str::to_owned),
                        _ => None,
                    };
                    expr = &m.object;
                }
                _ => return None,
            }
        }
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
    pub(crate) fn dirty_member_write(&mut self, obj: &Value<'a>) {
        self.make_dirty(obj);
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
        fn walk_cond<'a>(
            c: &CondObj<'a>,
            p: &crate::project::Project<'a>,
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
                            walk(v, p, frames, dirty, include_bind_leaf, seen);
                        }
                    }
                }
                CondObj::Leaf(_) => {}
                CondObj::Branch {
                    then, otherwise, ..
                } => {
                    walk_cond(then, p, frames, dirty, include_bind_leaf, seen);
                    walk_cond(otherwise, p, frames, dirty, include_bind_leaf, seen);
                }
            }
        }
        fn walk<'a>(
            value: &Value<'a>,
            p: &crate::project::Project<'a>,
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
                    if include_bind_leaf
                        || n.path.is_empty()
                        || matches!(n.root, ops::Root::Param(_))
                    {
                        dirty.insert(n.clone());
                    }
                }
                Value::Time(t) => {
                    if let Some((n, _)) = &t.stamp {
                        dirty.insert(n.clone());
                    }
                }
                Value::Decimal(inner) => walk(inner, p, frames, dirty, true, seen),
                Value::Object(o) => {
                    if seen.insert((0, Rc::as_ptr(o) as usize)) {
                        for (_, v) in &o.props {
                            walk(v, p, frames, dirty, include_bind_leaf, seen);
                        }
                    }
                }
                Value::CondObj(c) => walk_cond(c, p, frames, dirty, include_bind_leaf, seen),
                Value::Array(items) if seen.insert((2, Rc::as_ptr(items) as usize)) => {
                    for v in items.iter() {
                        walk(v, p, frames, dirty, include_bind_leaf, seen);
                    }
                }
                Value::OneOf(alts) if seen.insert((3, Rc::as_ptr(alts) as usize)) => {
                    for v in alts.iter() {
                        walk(v, p, frames, dirty, include_bind_leaf, seen);
                    }
                }
                Value::Func(f) if seen.insert((4, Rc::as_ptr(f) as usize)) => {
                    walk(&f.this, p, frames, dirty, include_bind_leaf, seen);
                    for v in &f.bound {
                        walk(v, p, frames, dirty, include_bind_leaf, seen);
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
                                walk(v, p, frames, dirty, include_bind_leaf, seen);
                            }
                        }
                        for frame in frames {
                            if frame.file == f.file {
                                for v in frame.locals.values() {
                                    walk(v, p, frames, dirty, include_bind_leaf, seen);
                                }
                            }
                        }
                    } else {
                        for sym in &refs.syms {
                            if let Some(env) = &f.env
                                && let Some(v) = env.get(sym)
                            {
                                walk(v, p, frames, dirty, include_bind_leaf, seen);
                            }
                            for frame in frames.iter().rev() {
                                if frame.file == f.file
                                    && let Some(v) = frame.locals.get(sym)
                                {
                                    walk(v, p, frames, dirty, include_bind_leaf, seen);
                                    break;
                                }
                            }
                        }
                    }
                }
                Value::Instance(inst) if seen.insert((5, Rc::as_ptr(inst) as usize)) => {
                    if let Some(fields) = &inst.fields {
                        for v in fields.values() {
                            walk(v, p, frames, dirty, include_bind_leaf, seen);
                        }
                    }
                }
                Value::Reaching(alts) if seen.insert((6, Rc::as_ptr(alts) as usize)) => {
                    for v in alts.iter() {
                        walk(v, p, frames, dirty, include_bind_leaf, seen);
                    }
                }
                _ => {}
            }
        }
        walk(
            value,
            self.p,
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
            .any(|e| self.expr_reaches_db_in_ctx(e, false))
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
            Value::Row(_)
            | Value::Rows { .. }
            | Value::Time(_)
            | Value::Mutable(_)
            | Value::Decimal(_)
            | Value::Instance(_) => 1,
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

/// The root identifier of a member chain (`a.b[0].c` -> `a`), if any.
fn root_identifier<'a>(mut expr: &'a Expression<'a>) -> Option<&'a IdentifierReference<'a>> {
    loop {
        match strip_parens(expr) {
            Expression::Identifier(id) => return Some(id),
            Expression::StaticMemberExpression(m) => expr = &m.object,
            Expression::ComputedMemberExpression(m) => expr = &m.object,
            Expression::PrivateFieldExpression(m) => expr = &m.object,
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
