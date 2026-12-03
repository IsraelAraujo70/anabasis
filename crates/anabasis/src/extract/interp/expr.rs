//! Expression evaluation: literals, templates, objects, conditionals,
//! logical operators, `new`, tagged templates, closures and arguments.

use std::collections::HashMap;
use std::rc::Rc;

use oxc_ast::ast::{
    Argument, ArrayExpressionElement, ChainElement, Class, ClassElement, ConditionalExpression,
    Expression, LogicalExpression, LogicalOperator, NewExpression, ObjectExpression,
    ObjectMethodKind, ObjectPropertyKind, PropertyKey, TaggedTemplateExpression, TemplateLiteral,
    UnaryOperator,
};

use super::super::ops::{self, ICond, IOp, Name};
use super::super::value::{
    ClassRef, Func, FuncKind, Handle, Instance, Obj, Sql, TPart, TimeLin, Value,
};
use super::super::{BindKind, Extractor, Frame};
use super::call::callee_set;
use super::{constructor, key_name, strip_parens};

impl<'p, 'a> Extractor<'p, 'a> {
    // ----- expressions ------------------------------------------------------

    pub(crate) fn eval(&mut self, e: &'a Expression<'a>) -> Value<'a> {
        let v = self.eval_unnarrowed(e);
        let v = self.narrowed(e, v);
        if may_run_code(e) {
            self.may_have_run();
        }
        v
    }
    fn eval_unnarrowed(&mut self, e: &'a Expression<'a>) -> Value<'a> {
        // Whether the value of `e` is awaited where it is produced; only the
        // expression that produces it consumes the flag.
        let awaited = std::mem::replace(&mut self.awaited, false);
        match e {
            Expression::BooleanLiteral(b) => Value::Bool(b.value),
            Expression::NullLiteral(_) => Value::Null,
            Expression::NumericLiteral(n) => Value::Num(n.value),
            Expression::StringLiteral(s) => match s.value.as_str() {
                Some(text) => Value::Str(text.to_owned()),
                None => Value::Unknown,
            },
            Expression::TemplateLiteral(t) => self.eval_template(t),
            Expression::Identifier(id) => self.lookup(id),
            Expression::ThisExpression(_) => self.frame().this.clone(),
            Expression::ArrayExpression(a) => {
                let mut items = Vec::new();
                let mut known = true;
                let mut reaching = Vec::new();
                let mut unknown_spreads = Vec::new();
                for element in &a.elements {
                    match element {
                        ArrayExpressionElement::SpreadElement(s) => match self.eval(&s.argument) {
                            Value::Array(inner) => items.extend(inner.iter().cloned()),
                            other => {
                                known = false;
                                if self.value_reaches_db(&other) {
                                    reaching.push(other);
                                } else {
                                    unknown_spreads.push(other);
                                }
                            }
                        },
                        ArrayExpressionElement::Elision(_) => items.push(Value::Undefined),
                        other => {
                            let v = other
                                .as_expression()
                                .map_or(Value::Unknown, |e| self.eval(e));
                            items.push(v);
                        }
                    }
                }
                if known {
                    Value::Array(Rc::new(items))
                } else {
                    for item in &items {
                        if self.value_reaches_db(item) {
                            reaching.push(item.clone());
                        }
                    }
                    if !reaching.is_empty() {
                        Value::Reaching(Rc::new(reaching))
                    } else if let Some(m) = self.merge_mutables_slice(&items, &unknown_spreads) {
                        m
                    } else {
                        Value::Unknown
                    }
                }
            }
            Expression::ObjectExpression(o) => self.eval_object(o),
            Expression::ArrowFunctionExpression(f) => self.closure(FuncKind::Arrow(f), true),
            Expression::FunctionExpression(f) => self.closure(FuncKind::Function(f), false),
            Expression::ClassExpression(c) => self.eval_class_expr(c),
            Expression::CallExpression(c) => self.eval_call(c, awaited),
            Expression::NewExpression(n) => self.eval_new(n),
            Expression::AwaitExpression(a) => {
                if self.pure > 0 {
                    return Value::Unknown;
                }
                self.awaited = true;
                let v = self.eval(&a.argument);
                self.settled = self.block.len();
                v
            }
            Expression::ParenthesizedExpression(p) => self.eval_forward(&p.expression, awaited),
            Expression::TSAsExpression(t) => self.eval_forward(&t.expression, awaited),
            Expression::TSSatisfiesExpression(t) => self.eval_forward(&t.expression, awaited),
            Expression::TSTypeAssertion(t) => self.eval_forward(&t.expression, awaited),
            Expression::TSNonNullExpression(t) => self.eval_forward(&t.expression, awaited),
            Expression::TSInstantiationExpression(t) => self.eval_forward(&t.expression, awaited),
            Expression::ChainExpression(c) => match &c.expression {
                ChainElement::CallExpression(call) => self.eval_call(call, awaited),
                ChainElement::TSNonNullExpression(t) => self.eval(&t.expression),
                other => match other.as_member_expression() {
                    Some(m) => self.eval_member(m),
                    None => Value::Unknown,
                },
            },
            Expression::StaticMemberExpression(_)
            | Expression::ComputedMemberExpression(_)
            | Expression::PrivateFieldExpression(_) => match e.as_member_expression() {
                Some(m) => self.eval_member(m),
                None => Value::Unknown,
            },
            Expression::ConditionalExpression(c) => self.eval_conditional(c, awaited),
            Expression::LogicalExpression(l) => self.eval_logical(l, awaited),
            Expression::BinaryExpression(b) => {
                let left = self.eval(&b.left);
                let right = self.eval(&b.right);
                if matches!(left, Value::Time(_)) || matches!(right, Value::Time(_)) {
                    return self.time_binary(b.operator, &left, &right, b.span);
                }
                self.binary(b.operator, &left, &right)
            }
            Expression::UnaryExpression(u)
                if u.operator == UnaryOperator::Void
                    && let Expression::CallExpression(call) = strip_parens(&u.argument) =>
            {
                self.eval_void_call(call);
                Value::Undefined
            }
            Expression::UnaryExpression(u) => {
                let v = self.eval(&u.argument);
                match u.operator {
                    UnaryOperator::LogicalNot => match v {
                        Value::Bool(b) => Value::Bool(!b),
                        Value::AmbientCtx(_) => Value::Bool(false),
                        v => Value::Cond(self.to_cond(&v).not()),
                    },
                    UnaryOperator::Void => Value::Undefined,
                    UnaryOperator::UnaryNegation => match v {
                        Value::Num(n) => Value::Num(-n),
                        Value::Time(t) => Value::Time(Rc::new(TimeLin::constant(0).plus(&t, -1))),
                        _ => Value::Unknown,
                    },
                    UnaryOperator::UnaryPlus => match v {
                        v @ Value::Num(_) => v,
                        Value::Time(t) => Value::Time(Rc::new(t.number())),
                        _ => Value::Unknown,
                    },
                    _ => Value::Unknown,
                }
            }
            Expression::AssignmentExpression(a) => {
                if self.pure > 0 {
                    return Value::Unknown;
                }
                if a.operator.is_logical() {
                    // `x ??= await f()`: f may or may not run, and the result
                    // may be either the prior LHS value or the new RHS (#73).
                    let lhs = self.eval_assignment_target(&a.left);
                    let mut rhs = Value::Unknown;
                    let then = self.capture(|x| {
                        rhs = x.eval(&a.right);
                        x.assign_target(&a.left, &rhs, a.span);
                    });
                    let site = self.site(a.span);
                    self.emit_branch(ICond::Opaque, site, then);
                    let mut alts = Vec::new();
                    if self.value_reaches_db(&lhs) {
                        alts.push(lhs.clone());
                    }
                    if self.value_reaches_db(&rhs) {
                        alts.push(rhs.clone());
                    }
                    if !alts.is_empty() {
                        return Value::Reaching(Rc::new(alts));
                    }
                    if let Some(m) = self.merge_mutables(&lhs, &rhs) {
                        return m;
                    }
                    return Value::Unknown;
                }
                let rhs = self.eval(&a.right);
                self.assign_target(&a.left, &rhs, a.span);
                rhs
            }
            Expression::UpdateExpression(u) => {
                if self.pure == 0 {
                    self.eval_simple_assignment_target(&u.argument);
                    self.assign_simple_target(&u.argument, &Value::Unknown, u.span);
                }
                Value::Unknown
            }
            Expression::SequenceExpression(s) => {
                let mut last = Value::Undefined;
                for (i, e) in s.expressions.iter().enumerate() {
                    self.awaited = awaited && i + 1 == s.expressions.len();
                    last = self.eval(e);
                }
                last
            }
            Expression::TaggedTemplateExpression(t) => self.eval_tagged(t, awaited),
            Expression::YieldExpression(y) => {
                if let Some(arg) = &y.argument {
                    self.eval(arg);
                }
                Value::Unknown
            }
            Expression::Super(_)
                if self.frame().home.is_none()
                    || matches!(self.frame().this, Value::Reaching(_)) =>
            {
                Value::Reaching(Rc::new(Vec::new()))
            }
            _ => Value::Unknown,
        }
    }
    fn eval_decorator(&mut self, dec: &'a oxc_ast::ast::Decorator<'a>) {
        let v = self.eval(&dec.expression);
        if self.value_reaches_db(&v) {
            self.mark_value_sites(&v);
            self.havoc_all(
                dec.span,
                "decorator on a class expression reaches the database: anything may happen to tracked rows here",
            );
        }
    }
    fn eval_class_expr(&mut self, c: &'a Class<'a>) -> Value<'a> {
        let cref = ClassRef {
            file: self.file(),
            class: c,
        };
        if self.pure == 0 {
            if let Some(heritage) = &c.heritage {
                self.eval(&heritage.expression);
            }
            for dec in &c.decorators {
                self.eval_decorator(dec);
            }
            for el in &c.body.body {
                match el {
                    ClassElement::MethodDefinition(m) => {
                        for dec in &m.decorators {
                            self.eval_decorator(dec);
                        }
                        if m.key.static_name().is_none()
                            && let Some(e) = m.key.as_expression()
                        {
                            self.eval(e);
                        }
                    }
                    ClassElement::PropertyDefinition(p) => {
                        for dec in &p.decorators {
                            self.eval_decorator(dec);
                        }
                        if p.key.static_name().is_none()
                            && let Some(e) = p.key.as_expression()
                        {
                            self.eval(e);
                        }
                        if p.r#static
                            && let Some(init) = &p.value
                        {
                            self.eval_in_class_static(cref, |x| {
                                x.eval(init);
                            });
                        }
                    }
                    ClassElement::AccessorProperty(a) => {
                        for dec in &a.decorators {
                            self.eval_decorator(dec);
                        }
                        if a.key.static_name().is_none()
                            && let Some(e) = a.key.as_expression()
                        {
                            self.eval(e);
                        }
                        if a.r#static
                            && let Some(init) = &a.value
                        {
                            self.eval_in_class_static(cref, |x| {
                                x.eval(init);
                            });
                        }
                    }
                    ClassElement::StaticBlock(b) => {
                        self.eval_in_class_static(cref, |x| {
                            x.exec_block(&b.body);
                        });
                    }
                    _ => {}
                }
            }
        }
        Value::Class(cref)
    }
    fn eval_in_class_static(&mut self, cref: ClassRef<'a>, run: impl FnOnce(&mut Self)) {
        let exit = self.fresh_id();
        let via = self.frame().via.clone();
        self.frames.push(Frame {
            file: cref.file,
            locals: HashMap::new(),
            env: None,
            this: Value::Class(cref),
            via,
            exit,
            returns: Vec::new(),
            func: 0,
            breakables: Vec::new(),
            home: Some(cref),
        });
        run(self);
        self.frames.pop();
    }
    fn eval_template(&mut self, t: &'a TemplateLiteral<'a>) -> Value<'a> {
        let mut parts = Vec::new();
        for (i, quasi) in t.quasis.iter().enumerate() {
            let text = quasi
                .value
                .cooked
                .and_then(|c| c.as_str())
                .unwrap_or(quasi.value.raw.as_str());
            if !text.is_empty() {
                parts.push(TPart::Text(text.to_owned()));
            }
            if let Some(e) = t.expressions.get(i) {
                let v = self.eval(e);
                parts.push(TPart::Value(v));
            }
        }
        // A time in a string: one the model does not follow.
        if parts
            .iter()
            .any(|p| matches!(p, TPart::Value(Value::Time(_))))
        {
            return Value::Time(Rc::new(TimeLin::lost()));
        }
        if parts.iter().all(|p| matches!(p, TPart::Text(_))) {
            let text: String = parts
                .iter()
                .map(|p| match p {
                    TPart::Text(t) => t.as_str(),
                    TPart::Value(_) => "",
                })
                .collect();
            return Value::Str(text);
        }
        Value::Template(Rc::new(parts))
    }
    fn eval_object(&mut self, o: &'a ObjectExpression<'a>) -> Value<'a> {
        let mut obj = Obj::default();
        let mut opaque_db: Vec<Value<'a>> = Vec::new();
        let mut opaque_vals: Vec<Value<'a>> = Vec::new();
        let mut has_accessor = false;
        for prop in &o.properties {
            match prop {
                ObjectPropertyKind::ObjectProperty(p) => {
                    let key = match &p.key {
                        PropertyKey::StaticIdentifier(_)
                        | PropertyKey::StaticStringLiteral(_)
                        | PropertyKey::StaticNumericLiteral(_) => key_name(&p.key),
                        other => other.as_expression().and_then(|k| match self.eval(k) {
                            Value::Str(s) => Some(s),
                            _ => None,
                        }),
                    };
                    let value = self.eval(&p.value);
                    // `__proto__: p` sets the prototype: a key the literal
                    // lacks may be found on `p` (#66 review).
                    let proto = !p.shorthand
                        && matches!(
                            p.key,
                            PropertyKey::StaticIdentifier(_) | PropertyKey::StaticStringLiteral(_)
                        )
                        && key.as_deref() == Some("__proto__");
                    match key {
                        _ if proto => {
                            obj.opaque = true;
                            if self.value_reaches_db(&value) {
                                opaque_db.push(value.clone());
                            } else {
                                opaque_vals.push(value.clone());
                            }
                            obj.props.push(("__proto__".into(), value));
                        }
                        Some(key) => obj.props.push((key, value)),
                        None => {
                            if self.value_reaches_db(&value) {
                                opaque_db.push(value);
                            } else {
                                opaque_vals.push(value);
                            }
                            for (_, v) in obj.props.drain(..) {
                                if self.value_reaches_db(&v) {
                                    opaque_db.push(v);
                                } else {
                                    opaque_vals.push(v);
                                }
                            }
                            obj.opaque = true;
                            obj.absent.clear();
                        }
                    }
                }
                ObjectPropertyKind::SpreadProperty(s) => match self.eval(&s.argument) {
                    Value::Object(inner) => {
                        if inner.opaque {
                            // A key stays surely absent when every unknown
                            // part spread so far lacks it.
                            let absent = if obj.opaque {
                                obj.absent
                                    .iter()
                                    .filter(|k| inner.absent.contains(k))
                                    .cloned()
                                    .collect()
                            } else {
                                inner.absent.clone()
                            };
                            self.overridable(&mut obj);
                            obj.absent = absent;
                        }
                        obj.props.extend(inner.props.iter().cloned());
                    }
                    Value::Undefined | Value::Null => {}
                    other => {
                        if self.value_reaches_db(&other) {
                            opaque_db.push(other);
                        } else {
                            opaque_vals.push(other);
                        }
                        self.overridable(&mut obj);
                        obj.absent.clear();
                    }
                },
                ObjectPropertyKind::MethodProperty(m) => match (key_name(&m.key), m.kind) {
                    (Some(key), ObjectMethodKind::Method) => {
                        let f = self.closure(FuncKind::Function(&m.value), false);
                        obj.props.push((key, f));
                    }
                    // A getter or setter runs code on every access, and a
                    // computed name hides which property it is.
                    _ => {
                        if m.kind != ObjectMethodKind::Method {
                            has_accessor = true;
                        }
                        let f = self.closure(FuncKind::Function(&m.value), false);
                        if self.value_reaches_db(&f) {
                            opaque_db.push(f);
                        } else {
                            opaque_vals.push(f);
                        }
                        for (_, v) in obj.props.drain(..) {
                            if self.value_reaches_db(&v) {
                                opaque_db.push(v);
                            } else {
                                opaque_vals.push(v);
                            }
                        }
                        obj.opaque = true;
                        obj.absent.clear();
                    }
                },
            }
        }
        if has_accessor {
            // A getter/setter declared before a DB-reaching property (e.g.
            // `{ get run() { return this.d.update(...); }, d: prisma.order }`)
            // can reach the DB via `this` (#73 R2 #6a).
            for (_, v) in &obj.props {
                if self.value_reaches_db(v) {
                    opaque_db.push(v.clone());
                }
            }
        }
        if !opaque_db.is_empty() {
            for (_, v) in obj.props {
                if self.value_reaches_db(&v) {
                    opaque_db.push(v);
                }
            }
            return Value::Reaching(Rc::new(opaque_db));
        }
        if obj.opaque && !opaque_vals.is_empty() {
            let prop_vals: Vec<Value<'a>> = obj.props.iter().map(|(_, v)| v.clone()).collect();
            if let Some(m) = self.merge_mutables_slice(&opaque_vals, &prop_vals) {
                return m;
            }
        }
        Value::Object(Rc::new(obj))
    }
    /// After a spread of something unknown, every earlier property may have
    /// been overridden: each is now either its value or anything.
    fn overridable(&mut self, obj: &mut Obj<'a>) {
        let props = std::mem::take(&mut obj.props);
        obj.props = props
            .into_iter()
            .map(|(k, v)| {
                let v = self.merge(v, Value::Unknown);
                (k, v)
            })
            .collect();
        obj.opaque = true;
    }
    fn closure(&mut self, kind: FuncKind<'a>, arrow: bool) -> Value<'a> {
        let this = if arrow {
            self.frame().this.clone()
        } else {
            Value::Unknown
        };
        // Module-level arrows are named functions: their call sites go in `via`.
        let lexical_via = (self.pure == 0).then(|| self.frame().via.clone());
        let env = self.capture_env(kind, None);
        Value::Func(Rc::new(Func {
            home: None,
            bound: Vec::new(),
            file: self.file(),
            kind,
            this,
            lexical_via,
            name: None,
            env,
            this_bound: false,
        }))
    }
    /// Captures enclosing lexical locals in the current file for a closure, so
    /// callbacks that outlive their defining frame keep their captured handles,
    /// services, functions and names (#66).
    ///
    /// Soundness collapses (#66 review round 2):
    /// - Any loop-scoped `BindKind::Element` container that reaches the DB is
    ///   collapsed to `Value::Reaching` instead of silently dropped.
    /// - Any outer non-root local variable referenced by `kind` that is not yet
    ///   bound in `frames` (late-bound `const`/`let`, hoisted function before
    ///   later bindings) is bound to `Value::Reaching`.
    pub(super) fn capture_env(
        &mut self,
        kind: FuncKind<'a>,
        self_symbol: Option<oxc_semantic::SymbolId>,
    ) -> Option<Rc<HashMap<oxc_semantic::SymbolId, Value<'a>>>> {
        if self.pure > 0 {
            return None;
        }
        let file = self.file();
        let mut entries: Vec<(oxc_semantic::SymbolId, Value<'a>)> = Vec::new();
        for frame in &self.frames {
            if frame.file != file {
                continue;
            }
            if let Some(captured) = &frame.env {
                for (&sym, val) in captured.iter() {
                    if self_symbol != Some(sym) {
                        entries.push((sym, val.clone()));
                    }
                }
            }
            for (&sym, val) in &frame.locals {
                if self_symbol != Some(sym) {
                    entries.push((sym, val.clone()));
                }
            }
        }
        let mut env = HashMap::new();
        let mut plain_loop_elems = std::collections::HashSet::new();
        for (sym, val) in entries {
            let loop_elem = super::bind::value_contains(&val, &|v| match v {
                Value::Row(r) => self.binds[r.bind].kind == BindKind::Element,
                Value::Status(b) => self.binds[*b].kind == BindKind::Element,
                Value::Name(n) => {
                    matches!(n.root, ops::Root::Bind(b) if self.binds[b].kind == BindKind::Element)
                }
                _ => false,
            });
            if loop_elem {
                if self.value_reaches_db(&val) {
                    env.insert(sym, Value::Reaching(Rc::new(vec![val])));
                } else {
                    plain_loop_elems.insert(sym);
                }
            } else {
                env.insert(sym, val);
            }
        }
        // Any outer non-root local referenced inside the closure that is not yet
        // bound in `env` (late-bound `const`/`let` or hoisted function before
        // later bindings) becomes `Value::Reaching` instead of `Value::Unknown`.
        struct Refs(Vec<oxc_semantic::ReferenceId>);
        impl<'b> oxc_ast_visit::Visit<'b> for Refs {
            fn visit_identifier_reference(&mut self, it: &oxc_ast::ast::IdentifierReference<'b>) {
                if let Some(r) = it.reference_id.get() {
                    self.0.push(r);
                }
            }
        }
        let mut refs = Refs(Vec::new());
        let fn_span = match kind {
            FuncKind::Arrow(a) => {
                oxc_ast_visit::Visit::visit_arrow_function_expression(&mut refs, a);
                a.span
            }
            FuncKind::Function(f) => {
                oxc_ast_visit::Visit::visit_function(
                    &mut refs,
                    f,
                    oxc_semantic::ScopeFlags::empty(),
                );
                f.span
            }
        };
        let scoping = self.p.files[file].semantic.scoping();
        let nodes = self.p.files[file].semantic.nodes();
        for r in refs.0 {
            let reference = scoping.get_reference(r);
            if !reference.is_value() {
                continue;
            }
            let Some(sym) = reference.symbol_id() else {
                continue;
            };
            if self_symbol == Some(sym)
                || env.contains_key(&sym)
                || plain_loop_elems.contains(&sym)
                || scoping.symbol_scope_id(sym) == scoping.root_scope_id()
            {
                continue;
            }
            let decl_span = oxc_span::GetSpan::span(&nodes.kind(scoping.symbol_declaration(sym)));
            let inside_fn = decl_span.start >= fn_span.start && decl_span.end <= fn_span.end;
            if !inside_fn {
                env.insert(sym, Value::Reaching(Rc::new(Vec::new())));
            }
        }
        (!env.is_empty()).then(|| Rc::new(env))
    }
    fn eval_conditional(&mut self, c: &'a ConditionalExpression<'a>, awaited: bool) -> Value<'a> {
        let test = self.eval(&c.test);
        if let Value::Bool(b) = test {
            let taken = if b { &c.consequent } else { &c.alternate };
            return self.eval_forward(taken, awaited);
        }
        let cond = self.to_cond(&test);
        let mut tv = Value::Unknown;
        let then = self.capture(|x| tv = x.eval_forward(&c.consequent, awaited));
        let mut ev = Value::Unknown;
        let otherwise = self.capture(|x| ev = x.eval_forward(&c.alternate, awaited));
        if !then.is_empty() || !otherwise.is_empty() {
            let site = self.site(c.span);
            self.emit(IOp::If {
                cond,
                site,
                then,
                otherwise,
            });
        }
        self.merge(tv, ev)
    }
    /// Evaluates `e` with the awaited flag of the expression that wraps it.
    fn eval_forward(&mut self, e: &'a Expression<'a>, awaited: bool) -> Value<'a> {
        self.awaited = awaited;
        self.eval(e)
    }
    /// One of two values, chosen at run time.
    pub(crate) fn merge(&mut self, a: Value<'a>, b: Value<'a>) -> Value<'a> {
        if a.same(&b) {
            return a;
        }
        if matches!(a, Value::Sql(_)) || matches!(b, Value::Sql(_)) {
            return Value::Sql(Rc::new(Sql {
                text: String::new(),
                params: Vec::new(),
                dynamic: true,
            }));
        }
        // Both sides code known exactly (`cond ? this.card : this.bank`):
        // exactly one of them, each followed as an alternative (#66).
        if let Some(alts) = callee_set(&[a.clone(), b.clone()]) {
            return alts;
        }
        if self.value_reaches_db(&a) || self.value_reaches_db(&b) {
            Value::Reaching(Rc::new(vec![a, b]))
        } else if let Some(m) = self.merge_mutables(&a, &b) {
            m
        } else {
            Value::Unknown
        }
    }
    fn eval_logical(&mut self, l: &'a LogicalExpression<'a>, awaited: bool) -> Value<'a> {
        let left = self.eval(&l.left);
        let mut right = Value::Unknown;
        let ops = self.capture(|x| right = x.eval_forward(&l.right, awaited));
        // As a value, `a || b` is one of its operands: exactly which ones
        // when each is code known exactly (`this.override ?? this.bank`, #66).
        let chosen = match l.operator {
            LogicalOperator::And => None,
            _ => fallback_set(&left, &right),
        };
        let reaching = (self.value_reaches_db(&left) || self.value_reaches_db(&right))
            .then(|| Value::Reaching(Rc::new(vec![left.clone(), right.clone()])));
        let lc = self.to_cond(&left);
        let rc = self.to_cond(&right);
        let site = self.site(l.span);
        match l.operator {
            LogicalOperator::And => {
                self.emit_branch(lc.clone(), site, ops);
                if let Some(reaching) = reaching {
                    return reaching;
                }
                if let Some(m) = self.merge_mutables(&left, &right) {
                    return m;
                }
                Value::Cond(ICond::And(vec![lc, rc]))
            }
            LogicalOperator::Or => {
                self.emit_branch(lc.clone().not(), site, ops);
                if let Some(chosen) = chosen {
                    return chosen;
                }
                if let Some(reaching) = reaching {
                    return reaching;
                }
                if let Some(m) = self.merge_mutables(&left, &right) {
                    return m;
                }
                Value::Cond(ICond::Or(vec![lc, rc]))
            }
            LogicalOperator::Coalesce => {
                self.emit_branch(ICond::Opaque, site, ops);
                match left {
                    Value::Null | Value::Undefined => right,
                    // `paid._sum.amount ?? 0`: the sum, 0 over no rows, as
                    // the IR's aggregate counts it.
                    Value::Name(ref n)
                        if matches!(n.root, ops::Root::Bind(b) if self.binds[b].kind == BindKind::Aggregate)
                            && n.path.len() == 2
                            && n.path[0] == self.p.data.sum_key()
                            && matches!(right, Value::Num(z) if z == 0.0) =>
                    {
                        Value::Name(Name {
                            root: n.root.clone(),
                            path: Vec::new(),
                        })
                    }
                    // A time field that holds no instant reads as 0, the
                    // epoch: long ago, as the IR takes it.
                    Value::Time(t)
                        if t.now == 0
                            && t.k == 0
                            && matches!(t.stamp, Some((_, 1)))
                            && matches!(right, Value::Num(n) if n == 0.0) =>
                    {
                        Value::Time(Rc::new(TimeLin {
                            nan: false,
                            ..(*t).clone()
                        }))
                    }
                    // Never nullish (a type-only `Instance` with no container or
                    // `new` fields may still be `undefined` at runtime, #73 R2 #10).
                    Value::Str(_)
                    | Value::Num(_)
                    | Value::Bool(_)
                    | Value::Template(_)
                    | Value::Array(_)
                    | Value::Object(_)
                    | Value::Func(_)
                    | Value::Class(_)
                    | Value::Enum(_)
                    | Value::Db(_)
                    | Value::Delegate(..) => left,
                    Value::Instance(ref i) if i.fields.is_some() || i.container => left,
                    // Some of several known values: each nullish one
                    // gives way to the right side.
                    Value::OneOf(_) if chosen.is_some() => chosen.unwrap_or(Value::Unknown),
                    // A read finds no row, a property is missing: either side.
                    other => self.merge(other, right),
                }
            }
        }
    }
    fn eval_tagged(&mut self, t: &'a TaggedTemplateExpression<'a>, awaited: bool) -> Value<'a> {
        if self.pure > 0 {
            return Value::Unknown;
        }
        let start = self.block.len();
        let mut text = String::new();
        let mut params = Vec::new();
        for (i, quasi) in t.quasi.quasis.iter().enumerate() {
            text.push_str(quasi.value.raw.as_str());
            if let Some(e) = t.quasi.expressions.get(i) {
                params.push(self.eval(e));
                text.push_str(&format!("${}", params.len()));
            }
        }
        let dynamic = t
            .quasi
            .expressions
            .iter()
            .zip(&params)
            .any(|(e, v)| matches!(v, Value::Sql(_)) || self.p.data.is_fragment(e));
        let data = self.p.data;
        let value = match data.tagged(self, &t.tag, t.span, text, params, dynamic) {
            Some(v) => v,
            None => {
                self.eval(&t.tag);
                Value::Unknown
            }
        };
        self.detach_unawaited(start, awaited, t.span);
        value
    }
    fn eval_new(&mut self, n: &'a NewExpression<'a>) -> Value<'a> {
        if self.track_times && self.is_global(&n.callee, "Date") {
            let args = self.eval_args(&n.arguments);
            // A `Date` the code may change in place is not the instant it was.
            if self.writes.date_setters || self.writes.writes_dynamic() {
                return Value::Time(Rc::new(TimeLin::lost()));
            }
            let t = match args.as_slice() {
                [] => TimeLin::clock(self.clock),
                [Value::Time(t)] => (**t).clone(),
                [Value::Num(k)] if k.fract() == 0.0 && k.abs() < 1e15 => {
                    TimeLin::constant(*k as i64)
                }
                _ => TimeLin::lost(),
            };
            return Value::Time(Rc::new(TimeLin { date: true, ..t }));
        }
        if self.constructs_client(&n.callee) {
            if self.pure == 0 {
                self.eval_args(&n.arguments);
            }
            return Value::Db(Handle::Client);
        }
        let callee = self.eval(&n.callee);
        if self.pure > 0 && !matches!(callee, Value::Class(_)) {
            return Value::Unknown;
        }
        if !matches!(callee, Value::Class(_) | Value::DecimalCtor) {
            self.note_lost_callee(&n.callee);
        }
        if matches!(callee, Value::DecimalCtor) {
            return self.decimal_of(&n.arguments);
        }
        // At module level only a project class is built (its arguments are
        // evaluated without running calls).
        let args = self.eval_args(&n.arguments);
        match callee {
            Value::Class(class) => {
                let mut fields = HashMap::new();
                let mut non_prop_db = false;
                let mut ctor_has_body = false;
                let mut ctor_found = None;
                let mut cur = Some(class);
                for _ in 0..32 {
                    let Some(c) = cur else { break };
                    if let Some(ctor) = constructor(c) {
                        ctor_found = Some((c, ctor));
                        break;
                    }
                    cur = self.super_class(c);
                }
                if let Some((ctor_class, ctor)) = ctor_found {
                    let mut prop_params = vec![false; ctor.params.items.len()];
                    for (i, param) in ctor.params.items.iter().enumerate() {
                        let mut v = args.get(i).cloned().unwrap_or(Value::Undefined);
                        if let Some(init) = &param.initializer
                            && self.pure == 0
                        {
                            let prev_file = self.frames.last().map(|f| f.file);
                            if prev_file == Some(ctor_class.file) {
                                v = self.with_default(v, init);
                            } else {
                                let dv = self.eval_pure_this(ctor_class.file, init, Value::Unknown);
                                if matches!(v, Value::Undefined) {
                                    v = dv;
                                } else if self.value_reaches_db(&dv) {
                                    v = self.merge(v, dv);
                                }
                            }
                        }
                        if param.accessibility.is_some() || param.readonly {
                            prop_params[i] = true;
                            for id in param.pattern.get_binding_identifiers() {
                                fields.insert(id.name.as_str().to_owned(), v.clone());
                            }
                        } else if self.value_reaches_db(&v) {
                            non_prop_db = true;
                        }
                    }
                    for (i, arg) in args.iter().enumerate() {
                        if !prop_params.get(i).copied().unwrap_or(false)
                            && self.value_reaches_db(arg)
                        {
                            non_prop_db = true;
                        }
                    }
                    if let Some(body) = &ctor.body {
                        ctor_has_body = !body.statements.is_empty();
                    }
                } else if args.iter().any(|a| self.value_reaches_db(a)) {
                    non_prop_db = true;
                }
                let inst = Value::Instance(Rc::new(Instance {
                    class,
                    fields: Some(fields.clone()),
                    container: false,
                }));
                if self.pure == 0 {
                    if non_prop_db {
                        self.shared_db.any_field.insert(class.key());
                        let db_arg = args
                            .iter()
                            .find(|a| self.value_reaches_db(a))
                            .cloned()
                            .unwrap_or(Value::Reaching(Rc::new(Vec::new())));
                        for arg in &args {
                            self.taint_mutables_in(arg, &db_arg);
                        }
                        if ctor_has_body || ctor_found.is_none() {
                            for arg in &args {
                                if self.value_reaches_db(arg) {
                                    self.mark_value_sites(arg);
                                }
                            }
                            self.havoc_all(
                                n.span,
                                "passes database access to a constructor whose body the extractor does not execute: anything may happen to tracked rows here",
                            );
                        }
                    } else if ctor_has_body && let Some((ctor_class, ctor)) = ctor_found {
                        let ctor_fn = super::member::class_method(
                            ctor_class,
                            ctor,
                            inst.clone(),
                            Some("constructor"),
                        );
                        if self.value_reaches_db(&ctor_fn) {
                            self.shared_db.any_field.insert(class.key());
                            for arg in &args {
                                self.taint_mutables_in(arg, &ctor_fn);
                            }
                            self.mark_value_sites(&ctor_fn);
                            self.havoc_all(
                                n.span,
                                "constructs a class whose constructor body reaches the database: anything may happen to tracked rows here",
                            );
                        }
                    }
                    // Instance field initializers run during `new` (#73 R2 #7b).
                    self.check_instance_field_initializers(class, &inst, n.span);
                }
                inst
            }
            _ => {
                let db = args.iter().any(|a| self.value_reaches_db(a));
                let reaches_callee = self.callee_class_reaches_db(&callee);
                if db || reaches_callee {
                    let db_arg = args
                        .iter()
                        .find(|a| self.value_reaches_db(a))
                        .cloned()
                        .unwrap_or_else(|| callee.clone());
                    for arg in &args {
                        self.taint_mutables_in(arg, &db_arg);
                    }
                    self.mark_sites(&n.callee);
                    self.mark_arg_sites(&n.arguments);
                    self.havoc_all(
                        n.span,
                        "passes database access to a constructor the extractor cannot follow: anything may happen to tracked rows here",
                    );
                    Value::Reaching(Rc::new(vec![db_arg]))
                } else {
                    Value::Unknown
                }
            }
        }
    }
    fn constructs_client(&mut self, callee: &'a Expression<'a>) -> bool {
        let Expression::Identifier(id) = strip_parens(callee) else {
            return false;
        };
        if self
            .imported_name(self.file(), id)
            .is_some_and(|n| self.p.data.is_client_class(&n))
        {
            return true;
        }
        match self.lookup(id) {
            Value::Class(class) => self.extends_client(class),
            _ => false,
        }
    }
    /// Whether `callee` in `new callee(...)` may reach the DB, including
    /// NestJS `Value::Class` / `Value::OneOf` of classes whose methods/fields
    /// reach the DB (#73 R2 #7a).
    fn callee_class_reaches_db(&mut self, callee: &Value<'a>) -> bool {
        match callee {
            Value::Class(c) => self.class_reaches_db(*c, *c, false),
            Value::OneOf(alts) => {
                let alts = alts.clone();
                alts.iter().any(|a| self.callee_class_reaches_db(a))
            }
            other => self.value_reaches_db(other),
        }
    }
    /// Checks instance field initializers along `class`'s inheritance chain
    /// during `new Class(...)` so side-effecting DB writes in field initializers
    /// never vanish (#73 R2 #7b).
    fn check_instance_field_initializers(
        &mut self,
        class: ClassRef<'a>,
        inst: &Value<'a>,
        span: oxc_span::Span,
    ) {
        let mut cur = Some(class);
        for _ in 0..32 {
            let Some(c) = cur else { break };
            for el in &c.class.body.body {
                let init = match el {
                    ClassElement::PropertyDefinition(p) if !p.r#static => p.value.as_ref(),
                    ClassElement::AccessorProperty(a) if !a.r#static => a.value.as_ref(),
                    _ => None,
                };
                let Some(init) = init else { continue };
                if !expr_has_side_effect(init) {
                    continue;
                }
                let exit = self.fresh_id();
                let via = self.frame().via.clone();
                self.frames.push(Frame {
                    file: c.file,
                    locals: HashMap::new(),
                    env: None,
                    this: inst.clone(),
                    via,
                    exit,
                    returns: Vec::new(),
                    func: 0,
                    breakables: Vec::new(),
                    home: Some(c),
                });
                let reaches = self.expr_reaches_db(init, false);
                if reaches {
                    self.mark_sites(init);
                }
                self.frames.pop();
                if reaches {
                    self.shared_db.any_field.insert(class.key());
                    self.havoc_all(
                        span,
                        "constructs a class whose field initializer executes database code: anything may happen to tracked rows here",
                    );
                    return;
                }
            }
            cur = self.super_class(c);
        }
    }
    pub(crate) fn eval_args(&mut self, args: &'a [Argument<'a>]) -> Vec<Value<'a>> {
        let (mut out, spread_tail) = self.eval_args_spread(args);
        if let Some((_, tail)) = spread_tail {
            out.push(tail);
        }
        out
    }
    /// Evaluates call arguments, splicing known literal arrays on `...spread`.
    /// Once an unknown spread occurs, every subsequent argument (spread or
    /// positional) is folded into `spread_tail` so no DB-reaching argument or
    /// `alts` are ever dropped (#66).
    pub(crate) fn eval_args_spread(
        &mut self,
        args: &'a [Argument<'a>],
    ) -> (Vec<Value<'a>>, Option<(usize, Value<'a>)>) {
        let mut out = Vec::new();
        let mut spread_tail: Option<(usize, Value<'a>)> = None;
        for a in args {
            match a {
                Argument::SpreadElement(s) => {
                    let v = self.eval(&s.argument);
                    match v {
                        Value::Array(items) if spread_tail.is_none() => {
                            out.extend(items.iter().cloned());
                        }
                        Value::Array(items) => {
                            let (first, mut acc) = spread_tail.take().expect("spread_tail is Some");
                            for item in items.iter() {
                                acc = self.merge_spread_tail(acc, item.clone());
                            }
                            spread_tail = Some((first, acc));
                        }
                        other => {
                            let idx = out.len();
                            let elem = self.reaching_or_unknown(other);
                            match spread_tail {
                                Some((first, prev)) => {
                                    let combined = self.merge_spread_tail(prev, elem);
                                    spread_tail = Some((first, combined));
                                }
                                None => {
                                    out.push(elem.clone());
                                    spread_tail = Some((idx, elem));
                                }
                            }
                        }
                    }
                }
                other => {
                    let v = other
                        .as_expression()
                        .map_or(Value::Unknown, |e| self.eval(e));
                    if let Some((first, prev)) = spread_tail.take() {
                        let combined = self.merge_spread_tail(prev, v.clone());
                        spread_tail = Some((first, combined));
                    }
                    out.push(v);
                }
            }
        }
        (out, spread_tail)
    }
    fn merge_spread_tail(&mut self, prev: Value<'a>, next: Value<'a>) -> Value<'a> {
        let mut alts = Vec::new();
        let mut collect = |x: &mut Self, v: Value<'a>| match v {
            Value::Reaching(inner) => {
                if inner.is_empty() {
                    alts.push(Value::Reaching(inner));
                } else {
                    alts.extend(inner.iter().cloned());
                }
            }
            other if x.value_reaches_db(&other) => alts.push(other),
            _ => {}
        };
        collect(self, prev);
        collect(self, next);
        if alts.is_empty() {
            Value::Unknown
        } else {
            Value::Reaching(Rc::new(alts))
        }
    }
}

/// `left || right` or `left ?? right` as the set of values it may give:
/// each alternative of `left` that is surely nullish gives way to `right`,
/// each surely an object or function stays. `None` when an alternative may
/// be either, or the result is not a [`callee_set`].
fn fallback_set<'a>(left: &Value<'a>, right: &Value<'a>) -> Option<Value<'a>> {
    let alts: Vec<Value<'a>> = match left {
        Value::OneOf(alts) => alts.to_vec(),
        other => vec![other.clone()],
    };
    let mut out = Vec::new();
    for alt in alts {
        match alt {
            Value::Undefined | Value::Null => out.push(right.clone()),
            // An instance only the declared type gives (a field the code
            // writes, a dependency of an instance the container was not seen
            // building) may be `undefined` too: the fallback may run (#66
            // review round 2).
            Value::Instance(ref i) if i.fields.is_none() && !i.container => return None,
            Value::Func(_) | Value::Instance(_) | Value::Class(_) => out.push(alt),
            _ => return None,
        }
    }
    callee_set(&out)
}

/// Whether evaluating `e` (without invoking nested functions) may run calls,
/// assignments, or other side effects.
pub(super) fn expr_has_side_effect(e: &Expression<'_>) -> bool {
    struct Check(bool);
    impl<'a> oxc_ast_visit::Visit<'a> for Check {
        fn visit_function(
            &mut self,
            _it: &oxc_ast::ast::Function<'a>,
            _flags: oxc_semantic::ScopeFlags,
        ) {
        }
        fn visit_arrow_function_expression(
            &mut self,
            _it: &oxc_ast::ast::ArrowFunctionExpression<'a>,
        ) {
        }
        fn visit_expression(&mut self, it: &Expression<'a>) {
            if self.0 {
                return;
            }
            if may_run_code(it) {
                self.0 = true;
                return;
            }
            oxc_ast_visit::walk::walk_expression(self, it);
        }
    }
    let mut check = Check(false);
    oxc_ast_visit::Visit::visit_expression(&mut check, e);
    check.0
}

/// An expression that may itself run code: whatever follows it may see an
/// input changed.
fn may_run_code(e: &Expression<'_>) -> bool {
    match e {
        Expression::CallExpression(_)
        | Expression::NewExpression(_)
        | Expression::AwaitExpression(_)
        | Expression::AssignmentExpression(_)
        | Expression::UpdateExpression(_)
        | Expression::TaggedTemplateExpression(_)
        | Expression::YieldExpression(_)
        | Expression::ImportExpression(_)
        | Expression::ChainExpression(_) => true,
        Expression::UnaryExpression(u) => u.operator == oxc_ast::ast::UnaryOperator::Delete,
        _ => false,
    }
}
