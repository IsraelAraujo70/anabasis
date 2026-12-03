//! Pattern destructuring, local bindings, mutation and dirtiness tracking.

use std::rc::Rc;

use oxc_ast::ast::{BindingPattern, Expression, Function};
use oxc_semantic::SymbolId;
use oxc_span::{GetSpan, Span};

use super::super::Extractor;
use super::super::ops::{self, ICond, IOp, Name};
use super::super::value::{Func, FuncKind, Obj, Value};
use super::call::callee_set;
use super::key_name;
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
                    let sub = match key_name(&prop.key) {
                        Some(key) => self.member(&value, &key),
                        None => Value::Unknown,
                    };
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
                        (Value::Undefined | Value::Null, _) | (_, None) => Value::Unknown,
                        (Value::Object(o), Some(taken)) => {
                            Value::Object(Rc::new(o.without(&taken)))
                        }
                        (_, Some(taken)) => Value::Object(Rc::new(Obj {
                            opaque: true,
                            absent: taken,
                            ..Obj::default()
                        })),
                    };
                    self.bind_pattern(&rest.argument, rest_value);
                }
            }
            BindingPattern::ArrayPattern(p) => {
                for (i, element) in p.elements.iter().enumerate() {
                    let Some(element) = element else { continue };
                    let sub = match &value {
                        Value::Array(items) => items.get(i).cloned().unwrap_or(Value::Undefined),
                        reaching @ Value::Reaching(_) => reaching.clone(),
                        Value::OneOf(alts) => self.unsure(alts),
                        _ => Value::Unknown,
                    };
                    self.bind_pattern(element, sub);
                }
                if let Some(rest) = &p.rest {
                    self.bind_pattern(&rest.argument, Value::Unknown);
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
            | Value::Instance(_)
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
                                if alts.iter().any(|a| self.value_reaches_db(a)) {
                                    Value::Reaching(Rc::new(alts))
                                } else {
                                    Value::Unknown
                                }
                            }
                        }
                    }
                    other if self.value_reaches_db(&taken) => self.merge(taken, other),
                    other => other,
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
        if self.value_reaches_db(&value) {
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
            if self.value_reaches_db(&value) || self.assigned_values_reach_db(file, symbol) {
                return Value::Reaching(Rc::new(vec![value]));
            }
            return Value::Unknown;
        }
        // An object or array (or a `OneOf` holding one) that something may change.
        let unstable = match &value {
            Value::OneOf(alts) => alts.iter().any(|a| {
                matches!(a, Value::Object(_) | Value::Array(_))
                    && (self.escapes(file, symbol, nesting(a)) || self.object_may_change(a))
            }),
            Value::Object(o) => {
                let safe_methods = self.this_free_object_methods(o);
                self.escapes_with_safe_methods(file, symbol, nesting(&value), &safe_methods)
                    || self.object_may_change(&value)
            }
            Value::Array(_) => self.escapes(file, symbol, nesting(&value)),
            _ => false,
        };
        if unstable {
            return self.reaching_or_unknown(value);
        }
        match &value {
            Value::Name(_) | Value::Row(_) if self.written_through(file, symbol) => {
                self.make_dirty(&value);
                Value::Unknown
            }
            _ => value,
        }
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
        fn keys<'v>(v: &'v Value<'_>, out: &mut Vec<&'v str>) {
            match v {
                Value::Object(o) => {
                    for (k, v) in &o.props {
                        out.push(k);
                        keys(v, out);
                    }
                }
                Value::OneOf(alts) => alts.iter().for_each(|a| keys(a, out)),
                _ => {}
            }
        }
        let mut found = Vec::new();
        keys(value, &mut found);
        found.iter().any(|k| self.writes.writes(k))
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
    /// Code the extractor cannot follow may change what this read or input
    /// holds in memory.
    pub(crate) fn make_dirty(&mut self, value: &Value<'a>) {
        match value {
            Value::Row(r) => {
                self.dirty.insert(Name::bind(r.bind));
            }
            Value::Name(n) => {
                self.dirty.insert(n.clone());
            }
            // The `Date` a time field of a read holds.
            Value::Time(t) => {
                if let Some((n, _)) = &t.stamp {
                    self.dirty.insert(n.clone());
                }
            }
            Value::Object(o) => {
                let o = o.clone();
                o.props.iter().for_each(|(_, v)| self.make_dirty(v));
            }
            Value::Array(items) => {
                let items = items.clone();
                items.iter().for_each(|v| self.make_dirty(v));
            }
            _ => {}
        }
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
        rights.into_iter().any(|e| self.expr_reaches_db(e, false))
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
    match v {
        Value::Object(o) => 1 + o.props.iter().map(|(_, v)| nesting(v)).max().unwrap_or(0),
        Value::Array(items) => 1 + items.iter().map(nesting).max().unwrap_or(0),
        Value::OneOf(alts) => alts.iter().map(nesting).max().unwrap_or(0),
        _ => 0,
    }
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
pub(super) fn forget_random(v: Value<'_>) -> Value<'_> {
    let is_random = |v: &Value<'_>| matches!(v, Value::RandomId);
    match v {
        Value::RandomId => Value::Unknown,
        Value::Object(o) if o.props.iter().any(|(_, v)| value_contains(v, &is_random)) => {
            let mut o = (*o).clone();
            o.props = o
                .props
                .into_iter()
                .map(|(k, v)| (k, forget_random(v)))
                .collect();
            Value::Object(Rc::new(o))
        }
        Value::Array(items) if items.iter().any(|v| value_contains(v, &is_random)) => {
            Value::Array(Rc::new(items.iter().cloned().map(forget_random).collect()))
        }
        other => other,
    }
}

/// Whether `v`, or any value nested in its objects and arrays, satisfies `pred`.
pub(super) fn value_contains(v: &Value<'_>, pred: &impl Fn(&Value<'_>) -> bool) -> bool {
    pred(v)
        || match v {
            Value::Object(o) => o.props.iter().any(|(_, v)| value_contains(v, pred)),
            Value::Array(items) => items.iter().any(|v| value_contains(v, pred)),
            _ => false,
        }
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
