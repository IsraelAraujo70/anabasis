//! Expression evaluation: literals, templates, objects, conditionals,
//! logical operators, `new`, tagged templates, closures and arguments.

use std::collections::HashMap;
use std::rc::Rc;

use oxc_ast::ast::{
    Argument, ArrayExpressionElement, AssignmentOperator, AssignmentTarget, ChainElement, Class,
    ClassElement, ConditionalExpression, Expression, LogicalExpression, LogicalOperator,
    MethodDefinitionKind, NewExpression, ObjectExpression, ObjectMethodKind, ObjectPropertyKind,
    PropertyKey, Statement, TaggedTemplateExpression, TemplateLiteral, UnaryOperator,
};

use super::super::ops::{self, ICond, IOp, Name};
use super::super::value::{
    ClassRef, CondLeaf, CondObj, CondStr, Func, FuncKind, Handle, Instance, MAX_COND_LEAVES, Obj,
    Sql, TPart, TimeLin, Value, strip_elapsed,
};
use super::super::{BindKind, Extractor, Frame};
use super::bind::value_contains;
use super::call::callee_set;
use super::{constructor, key_name, strip_parens};

impl<'p, 'a> Extractor<'p, 'a> {
    // ----- expressions ------------------------------------------------------

    pub(crate) fn eval(&mut self, e: &'a Expression<'a>) -> Value<'a> {
        let v = self.eval_unnarrowed(e);
        let v = self.narrowed(e, v);
        let v = self.chosen_str(v);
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
                if let [ArrayExpressionElement::SpreadElement(s)] = a.elements.as_slice() {
                    let spread = self.eval(&s.argument);
                    match &spread {
                        Value::Array(_) => return spread,
                        Value::OneOf(alts)
                            if !alts.is_empty()
                                && alts.len() <= 8
                                && alts.iter().all(|x| matches!(x, Value::Array(_))) =>
                        {
                            return spread;
                        }
                        Value::Mutable(id)
                            if self.pure == 0
                                && !self.process_db.containers.contains(id)
                                && !self.process_db.class_containers.contains(id)
                                && !self.summary_arg_containers.contains(id)
                                && let Some(Some(elems)) =
                                    self.process_db.pushed_arrays.get(id).cloned() =>
                        {
                            let copy_id = self.fresh_id();
                            self.process_db
                                .container_links
                                .entry(copy_id)
                                .or_default()
                                .push(*id);
                            self.process_db
                                .container_links
                                .entry(*id)
                                .or_default()
                                .push(copy_id);
                            self.process_db.pushed_arrays.insert(copy_id, Some(elems));
                            return Value::Mutable(copy_id);
                        }
                        _ => {
                            if self.pure == 0 {
                                self.make_dirty(&spread);
                            }
                            if self.value_reaches_db_in_ctx(&spread) {
                                return Value::Reaching(Rc::new(vec![spread]));
                            }
                            if !self.summarizing.is_empty() && self.has_summary_arg(&spread) {
                                return Value::SummaryArg;
                            }
                            return Value::Unknown;
                        }
                    }
                }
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
                                if self.value_reaches_db_in_ctx(&other) {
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
                    if self.pure == 0 {
                        for item in &items {
                            self.make_dirty(item);
                        }
                        for u in &unknown_spreads {
                            self.make_dirty(u);
                        }
                    }
                    for item in &items {
                        if self.value_reaches_db_in_ctx(item) {
                            reaching.push(item.clone());
                        }
                    }
                    if !reaching.is_empty() {
                        Value::Reaching(Rc::new(reaching))
                    } else if let Some(m) = self.merge_mutables_slice(&items, &unknown_spreads) {
                        if !self.summarizing.is_empty()
                            && (items.iter().any(|i| self.has_summary_arg(i))
                                || unknown_spreads.iter().any(|u| self.has_summary_arg(u)))
                            && let Value::Mutable(id) = m
                        {
                            self.taint_summary_arg_mutable(id);
                        }
                        m
                    } else if items.iter().any(|i| self.has_summary_arg(i))
                        || unknown_spreads.iter().any(|u| self.has_summary_arg(u))
                    {
                        Value::SummaryArg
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
                    if !self.summarizing.is_empty()
                        && self.expr_reaches_db_in_ctx(&a.argument, false)
                    {
                        return Value::Reaching(Rc::new(Vec::new()));
                    }
                    return Value::Unknown;
                }
                let prev_ran_async = std::mem::replace(&mut self.ran_async, false);
                self.awaited = true;
                let v = self.eval(&a.argument);
                self.ran_async = prev_ran_async;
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
                ChainElement::TSNonNullExpression(t) => self.eval_forward(&t.expression, awaited),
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
            Expression::UnaryExpression(u) if u.operator == UnaryOperator::Delete => {
                let mut cur = &u.argument;
                let member = loop {
                    cur = strip_parens(cur);
                    match cur {
                        Expression::ChainExpression(c) => match &c.expression {
                            ChainElement::TSNonNullExpression(nn) => cur = &nn.expression,
                            other => break other.as_member_expression(),
                        },
                        other => break other.as_member_expression(),
                    }
                };
                if let Some(m) = member {
                    let obj = self.eval(m.object());
                    let prop = match m {
                        oxc_ast::ast::MemberExpression::StaticMemberExpression(s) => {
                            Some(s.property.name.as_str().to_owned())
                        }
                        oxc_ast::ast::MemberExpression::ComputedMemberExpression(c) => {
                            match self.eval(&c.expression) {
                                Value::Str(s) => Some(s),
                                Value::Num(n) if n.is_finite() => Some(super::bind::js_num_key(n)),
                                _ => None,
                            }
                        }
                        oxc_ast::ast::MemberExpression::PrivateFieldExpression(p) => {
                            Some(format!("#{}", p.field.name))
                        }
                    };
                    self.dirty_member_write(&obj, prop.as_deref());
                } else {
                    self.eval(&u.argument);
                }
                Value::Unknown
            }
            Expression::UnaryExpression(u) => {
                let v = self.eval(&u.argument);
                match u.operator {
                    UnaryOperator::LogicalNot => match v {
                        Value::Bool(b) => Value::Bool(!b),
                        Value::Undefined | Value::Null => Value::Bool(true),
                        Value::AmbientCtx(_) | Value::Db(_) => Value::Bool(false),
                        ref other if self.has_summary_arg(other) => Value::SummaryArg,
                        v => Value::Cond(self.to_cond(&v).not()),
                    },
                    UnaryOperator::Void => Value::Undefined,
                    UnaryOperator::UnaryNegation => match v {
                        Value::Num(n) => Value::Num(-n),
                        Value::Time(t) => Value::Time(Rc::new(TimeLin::constant(0).plus(&t, -1))),
                        ref other if self.has_summary_arg(other) => Value::SummaryArg,
                        _ => Value::Unknown,
                    },
                    UnaryOperator::UnaryPlus => match v {
                        v @ Value::Num(_) => v,
                        Value::Time(t) => Value::Time(Rc::new(t.number())),
                        ref other if self.has_summary_arg(other) => Value::SummaryArg,
                        _ => Value::Unknown,
                    },
                    _ => {
                        if self.has_summary_arg(&v) {
                            Value::SummaryArg
                        } else {
                            Value::Unknown
                        }
                    }
                }
            }
            Expression::AssignmentExpression(a) => {
                if self.pure > 0 {
                    if !self.summarizing.is_empty() && self.expr_reaches_db_in_ctx(&a.right, false)
                    {
                        return Value::Reaching(Rc::new(Vec::new()));
                    }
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
                    if self.value_reaches_db_in_ctx(&lhs) {
                        alts.push(lhs.clone());
                    }
                    if self.value_reaches_db_in_ctx(&rhs) {
                        alts.push(rhs.clone());
                    }
                    if !alts.is_empty() {
                        return Value::Reaching(Rc::new(alts));
                    }
                    if let Some(m) = self.merge_mutables(&lhs, &rhs) {
                        if (self.has_summary_arg(&lhs) || self.has_summary_arg(&rhs))
                            && let Value::Mutable(id) = m
                        {
                            self.summary_arg_containers.insert(id);
                        }
                        return m;
                    }
                    if self.has_summary_arg(&lhs) || self.has_summary_arg(&rhs) {
                        return Value::SummaryArg;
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
            Expression::ImportExpression(imp) => {
                self.eval(&imp.source);
                if !self.summarizing.is_empty() {
                    self.summary_lost = true;
                }
                if let Expression::StringLiteral(s) = strip_parens(&imp.source)
                    && s.value
                        .as_str()
                        .is_some_and(crate::config::is_secondary_db_driver)
                {
                    return Value::Reaching(Rc::new(Vec::new()));
                }
                Value::Unknown
            }
            _ => Value::Unknown,
        }
    }
    fn eval_decorator(&mut self, dec: &'a oxc_ast::ast::Decorator<'a>) {
        let v = self.eval(&dec.expression);
        if self.value_reaches_db_in_ctx(&v) {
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
        // A `ClassExpression` evaluated inside a callee frame may capture that
        // frame's locals (e.g. a factory `makeCanceller(dep)`) which disappear
        // once the frame pops; preserve DB reachability before returning (#205).
        if self.pure == 0 && self.frames.len() > 1 {
            let reaches = if self.include_classes_in_ctx() {
                self.class_reaches_db_or_class(cref, cref, false)
            } else {
                self.class_reaches_db(cref, cref, false)
            };
            if reaches {
                return Value::Reaching(Rc::new(vec![Value::Class(cref)]));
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
        // When a clean conditional spread (`...(cond ? { status: S } : {})`)
        // enters a non-opaque object, `cond_obj` tracks the bounded decision
        // tree of non-opaque `Obj` leaves; any opaque/unknown spread collapses
        // it back into `obj` with `opaque = true` (#100).
        let mut cond_obj: Option<CondObj<'a>> = None;
        let mut cond_overflowed = false;
        let mut opaque_db: Vec<Value<'a>> = Vec::new();
        let mut opaque_vals: Vec<Value<'a>> = Vec::new();
        let mut opaque_has_summary_arg = false;
        let mut has_accessor = false;
        for prop in &o.properties {
            match prop {
                ObjectPropertyKind::ObjectProperty(p) => {
                    let mut computed_key_arg = false;
                    let key = match &p.key {
                        PropertyKey::StaticIdentifier(_)
                        | PropertyKey::StaticStringLiteral(_)
                        | PropertyKey::StaticNumericLiteral(_) => key_name(&p.key),
                        other => other.as_expression().and_then(|k| match self.eval(k) {
                            Value::Str(s) => Some(s),
                            other_k => {
                                if self.has_summary_arg(&other_k) {
                                    computed_key_arg = true;
                                }
                                None
                            }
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
                            self.collapse_cond_into_obj(&mut cond_obj, &mut obj);
                            obj.opaque = true;
                            if self.has_summary_arg(&value) {
                                opaque_has_summary_arg = true;
                            }
                            if self.value_reaches_db_in_ctx(&value) {
                                opaque_db.push(value.clone());
                            } else {
                                opaque_vals.push(value.clone());
                            }
                            obj.props.push(("__proto__".into(), value));
                        }
                        Some(key) => {
                            if cond_obj.is_some() && !self.is_clean_cond_value(&value) {
                                self.collapse_cond_into_obj(&mut cond_obj, &mut obj);
                            }
                            if let Some(tree) = &mut cond_obj {
                                *tree = tree.map_leaves(&mut |leaf| match leaf {
                                    CondLeaf::Obj(o) => {
                                        let mut next = (**o).clone();
                                        next.props.push((key.clone(), value.clone()));
                                        CondLeaf::Obj(Rc::new(next))
                                    }
                                    other => other.clone(),
                                });
                            } else {
                                obj.props.push((key, value));
                            }
                        }
                        None => {
                            self.collapse_cond_into_obj(&mut cond_obj, &mut obj);
                            if self.pure == 0 {
                                self.make_dirty(&value);
                            }
                            if computed_key_arg || self.has_summary_arg(&value) {
                                opaque_has_summary_arg = true;
                            }
                            if self.value_reaches_db_in_ctx(&value) {
                                opaque_db.push(value);
                            } else {
                                opaque_vals.push(value);
                            }
                            for (_, v) in obj.props.drain(..) {
                                if self.pure == 0 {
                                    self.make_dirty(&v);
                                }
                                if self.has_summary_arg(&v) {
                                    opaque_has_summary_arg = true;
                                }
                                if self.value_reaches_db_in_ctx(&v) {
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
                ObjectPropertyKind::SpreadProperty(s) => match self.eval_spread_expr(&s.argument) {
                    SpreadEval::Value(Value::OneOf(alts))
                        if !alts.is_empty()
                            && alts.iter().all(|a| matches!(a, Value::Object(_))) =>
                    {
                        let mut any_opaque = false;
                        let mut keys: Vec<String> = Vec::new();
                        let mut seen_keys = std::collections::HashSet::new();
                        for alt in alts.iter() {
                            if let Value::Object(o) = alt {
                                any_opaque |= o.opaque;
                                for (k, _) in &o.props {
                                    if seen_keys.insert(k.clone()) {
                                        keys.push(k.clone());
                                    }
                                }
                            }
                        }
                        let mut props = Vec::with_capacity(keys.len());
                        for k in keys {
                            let mut merged: Option<Value<'a>> = None;
                            for alt in alts.iter() {
                                if let Value::Object(o) = alt {
                                    let v = o.get(&k);
                                    merged = Some(match merged {
                                        Some(acc) => self.merge(acc, v),
                                        None => v,
                                    });
                                }
                            }
                            props.push((k, merged.unwrap_or(Value::Undefined)));
                        }
                        let absent = if any_opaque {
                            let mut iter = alts.iter().filter_map(|a| match a {
                                Value::Object(o) if o.opaque => Some(&o.absent),
                                _ => None,
                            });
                            let mut common = iter.next().cloned().unwrap_or_default();
                            for next in iter {
                                common.retain(|k| next.contains(k));
                            }
                            common
                        } else {
                            Vec::new()
                        };
                        let inner = Rc::new(Obj {
                            props,
                            opaque: any_opaque,
                            absent,
                        });
                        if inner.opaque {
                            self.collapse_cond_into_obj(&mut cond_obj, &mut obj);
                            let next_absent = if obj.opaque {
                                obj.absent
                                    .iter()
                                    .filter(|k| inner.absent.contains(k) && !obj.has(k))
                                    .cloned()
                                    .collect()
                            } else {
                                inner
                                    .absent
                                    .iter()
                                    .filter(|k| !obj.has(k))
                                    .cloned()
                                    .collect()
                            };
                            self.overridable(&mut obj);
                            obj.absent = next_absent;
                            obj.props.extend(inner.props.iter().cloned());
                        } else {
                            self.collapse_cond_into_obj(&mut cond_obj, &mut obj);
                            if obj.opaque {
                                for (k, _) in &inner.props {
                                    obj.absent.retain(|a| a != k);
                                }
                            }
                            obj.props.extend(inner.props.iter().cloned());
                        }
                    }
                    SpreadEval::Value(Value::Object(inner)) => {
                        if inner.opaque {
                            self.collapse_cond_into_obj(&mut cond_obj, &mut obj);
                            // A key stays surely absent when every unknown
                            // part spread so far lacks it and no earlier
                            // property on `obj` already defines it.
                            let absent = if obj.opaque {
                                obj.absent
                                    .iter()
                                    .filter(|k| inner.absent.contains(k) && !obj.has(k))
                                    .cloned()
                                    .collect()
                            } else {
                                inner
                                    .absent
                                    .iter()
                                    .filter(|k| !obj.has(k))
                                    .cloned()
                                    .collect()
                            };
                            self.overridable(&mut obj);
                            obj.absent = absent;
                            obj.props.extend(inner.props.iter().cloned());
                        } else if cond_obj.is_some()
                            && inner.props.iter().all(|(_, v)| self.is_clean_cond_value(v))
                        {
                            let tree = cond_obj.as_mut().expect("checked");
                            *tree = tree.map_leaves(&mut |leaf| match leaf {
                                CondLeaf::Obj(o) => {
                                    let mut next = (**o).clone();
                                    next.props.extend(inner.props.iter().cloned());
                                    CondLeaf::Obj(Rc::new(next))
                                }
                                other => other.clone(),
                            });
                        } else {
                            self.collapse_cond_into_obj(&mut cond_obj, &mut obj);
                            if obj.opaque {
                                for (k, _) in &inner.props {
                                    obj.absent.retain(|a| a != k);
                                }
                            }
                            obj.props.extend(inner.props.iter().cloned());
                        }
                    }
                    SpreadEval::Value(Value::CondObj(ext)) => {
                        if let Some(keys) = self.non_sensitive_spread_keys(&ext) {
                            // Spread touches only non-model-relevant keys (e.g.
                            // `...(note ? { note } : {})`): record each key as
                            // `Unknown` without multiplying branches, merging
                            // with any prior property so DB/Mutable/Sql values
                            // are never shadowed (#100).
                            if let Some(tree) = &mut cond_obj {
                                *tree = tree.map_leaves(&mut |leaf| match leaf {
                                    CondLeaf::Obj(o) => {
                                        let mut next = (**o).clone();
                                        for k in &keys {
                                            next.props.push((k.clone(), Value::Unknown));
                                        }
                                        CondLeaf::Obj(Rc::new(next))
                                    }
                                    other => other.clone(),
                                });
                            } else {
                                for k in keys {
                                    let prev = obj.get(&k);
                                    let merged = self.merge(prev, Value::Unknown);
                                    if obj.opaque {
                                        obj.absent.retain(|a| a != &k);
                                    }
                                    obj.props.push((k, merged));
                                }
                            }
                        } else if !obj.opaque
                            && !cond_overflowed
                            && (cond_obj.is_some()
                                || obj.props.iter().all(|(_, v)| self.is_clean_cond_value(v)))
                        {
                            let base = cond_obj.take().unwrap_or_else(|| {
                                CondObj::Leaf(CondLeaf::Obj(Rc::new(std::mem::take(&mut obj))))
                            });
                            if let Some(next) = base.spread_onto(&ext, MAX_COND_LEAVES) {
                                cond_obj = Some(next);
                            } else {
                                cond_overflowed = true;
                                cond_obj = Some(base);
                                self.collapse_cond_into_obj(&mut cond_obj, &mut obj);
                                if let Some(closed) = self.cond_obj_to_closed_spread(&ext) {
                                    self.apply_closed_spread(&mut obj, closed);
                                } else {
                                    let ext_val = Value::CondObj(ext);
                                    if self.pure == 0 {
                                        self.make_dirty(&ext_val);
                                    }
                                    if self.has_summary_arg(&ext_val) {
                                        opaque_has_summary_arg = true;
                                    }
                                    if self.value_reaches_db_in_ctx(&ext_val) {
                                        opaque_db.push(ext_val);
                                    } else {
                                        opaque_vals.push(ext_val);
                                    }
                                    self.overridable(&mut obj);
                                    obj.absent.clear();
                                }
                            }
                        } else {
                            self.collapse_cond_into_obj(&mut cond_obj, &mut obj);
                            if let Some(closed) = self.cond_obj_to_closed_spread(&ext) {
                                self.apply_closed_spread(&mut obj, closed);
                            } else {
                                let ext_val = Value::CondObj(ext);
                                if self.pure == 0 {
                                    self.make_dirty(&ext_val);
                                }
                                if self.has_summary_arg(&ext_val) {
                                    opaque_has_summary_arg = true;
                                }
                                if self.value_reaches_db_in_ctx(&ext_val) {
                                    opaque_db.push(ext_val);
                                } else {
                                    opaque_vals.push(ext_val);
                                }
                                self.overridable(&mut obj);
                                obj.absent.clear();
                            }
                        }
                    }
                    SpreadEval::Closed(closed) => {
                        if cond_obj.is_some()
                            && let Some(keys) = self.closed_spread_non_sensitive_keys(&closed)
                        {
                            let tree = cond_obj.as_mut().expect("checked");
                            *tree = tree.map_leaves(&mut |leaf| match leaf {
                                CondLeaf::Obj(o) => {
                                    let mut next = (**o).clone();
                                    for k in &keys {
                                        next.props.push((k.clone(), Value::Unknown));
                                    }
                                    CondLeaf::Obj(Rc::new(next))
                                }
                                other => other.clone(),
                            });
                        } else {
                            self.collapse_cond_into_obj(&mut cond_obj, &mut obj);
                            self.apply_closed_spread(&mut obj, closed);
                        }
                    }
                    SpreadEval::Value(Value::Instance(inst))
                        if !inst.container
                            && inst.fields.as_ref().is_some_and(|fs| {
                                !fs.is_empty() && fs.values().all(|v| self.is_plain_value(v))
                            })
                            && self.is_plain_data_class(inst.class) =>
                    {
                        let fs = inst.fields.as_ref().expect("checked");
                        let mut props: Vec<(String, Value<'a>)> =
                            fs.iter().map(|(k, v)| (k.clone(), v.clone())).collect();
                        props.sort_by(|a, b| a.0.cmp(&b.0));
                        self.collapse_cond_into_obj(&mut cond_obj, &mut obj);
                        if obj.opaque {
                            for (k, _) in &props {
                                obj.absent.retain(|a| a != k);
                            }
                        }
                        obj.props.extend(props);
                    }
                    SpreadEval::Value(Value::Undefined | Value::Null | Value::Bool(false)) => {}
                    SpreadEval::Value(other) => {
                        self.collapse_cond_into_obj(&mut cond_obj, &mut obj);
                        let mut copied_props: Vec<(String, Value<'a>)> = Vec::new();
                        if let Value::Row(ref r) = other
                            && self
                                .binds
                                .get(r.bind)
                                .is_some_and(|b| b.kind == crate::extract::BindKind::Create)
                            && let Some(ref cf) = r.created_fields
                        {
                            for (k, _) in &cf.props {
                                let v = self.member(&other, k);
                                if !matches!(v, Value::Unknown | Value::Undefined) {
                                    copied_props.push((k.clone(), v));
                                }
                            }
                        } else if let Value::Mutable(id) = other
                            && !self.process_db.containers.contains(&id)
                            && !self.process_db.class_containers.contains(&id)
                            && !self.summary_arg_containers.contains(&id)
                            && !self.writes.builtin_proto_written
                            && !self.writes.symbol_tampered
                            && !self.writes.writes_builtin("Object")
                            && let Some(Some((alloc_loop, tracked, _))) =
                                self.process_db.tracked_objs.get(&id)
                            && *alloc_loop == self.current_loop
                        {
                            for (k, v) in &tracked.props {
                                if !self.writes.accessor(k)
                                    && !matches!(v, Value::Name(n) if self.changed(n))
                                {
                                    copied_props.push((k.clone(), v.clone()));
                                }
                            }
                        }
                        if self.pure == 0 {
                            if let Value::Row(ref r) = other {
                                // Shallow `{ ...order }` copies scalar properties
                                // (like `status`) by value, but aliases nested
                                // `Date`/`Decimal` object fields.
                                let times = self.ents[r.entity].times.clone();
                                let nums = self.ents[r.entity].nums.clone();
                                for f in times.into_iter().chain(nums) {
                                    self.dirty.insert(Name::bind(r.bind).child(&f));
                                }
                            } else {
                                self.make_dirty(&other);
                            }
                        }
                        if self.has_summary_arg(&other) {
                            opaque_has_summary_arg = true;
                        }
                        if self.value_reaches_db_in_ctx(&other) {
                            opaque_db.push(other);
                        } else {
                            opaque_vals.push(other);
                        }
                        self.overridable(&mut obj);
                        obj.absent.clear();
                        obj.props.extend(copied_props);
                    }
                },
                ObjectPropertyKind::MethodProperty(m) => match (key_name(&m.key), m.kind) {
                    (Some(key), ObjectMethodKind::Method) => {
                        self.collapse_cond_into_obj(&mut cond_obj, &mut obj);
                        let f = self.closure(FuncKind::Function(&m.value), false);
                        obj.props.push((key, f));
                    }
                    // A getter or setter runs code on every access, and a
                    // computed name hides which property it is.
                    _ => {
                        self.collapse_cond_into_obj(&mut cond_obj, &mut obj);
                        if m.kind != ObjectMethodKind::Method {
                            has_accessor = true;
                        }
                        let f = self.closure(FuncKind::Function(&m.value), false);
                        if self.has_summary_arg(&f) {
                            opaque_has_summary_arg = true;
                        }
                        if self.value_reaches_db_in_ctx(&f) {
                            opaque_db.push(f);
                        } else {
                            opaque_vals.push(f);
                        }
                        for (_, v) in obj.props.drain(..) {
                            if self.has_summary_arg(&v) {
                                opaque_has_summary_arg = true;
                            }
                            if self.value_reaches_db_in_ctx(&v) {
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
        if let Some(tree) = cond_obj {
            if !opaque_db.is_empty() || has_accessor {
                self.collapse_cond_into_obj(&mut Some(tree), &mut obj);
            } else {
                return match tree {
                    CondObj::Leaf(CondLeaf::Obj(o)) => Value::Object(o),
                    other => Value::CondObj(Rc::new(other)),
                };
            }
        }
        if has_accessor {
            // A getter/setter declared before a DB-reaching property (e.g.
            // `{ get run() { return this.d.update(...); }, d: prisma.order }`)
            // can reach the DB via `this` (#73 R2 #6a), and one with a
            // `SummaryArg` property may invoke it via `this` (#131 R2 #7a).
            for (_, v) in &obj.props {
                if self.has_summary_arg(v) {
                    opaque_has_summary_arg = true;
                }
                if self.value_reaches_db_in_ctx(v) {
                    opaque_db.push(v.clone());
                }
            }
            if !self.summarizing.is_empty() && opaque_has_summary_arg {
                self.summary_lost = true;
            }
        }
        if !opaque_db.is_empty() {
            let mut any_sql = opaque_vals.iter().any(|v| self.value_has_sql(v));
            for (_, v) in obj.props {
                if self.value_has_sql(&v) {
                    any_sql = true;
                }
                if self.value_reaches_db_in_ctx(&v) {
                    opaque_db.push(v);
                }
            }
            if any_sql {
                opaque_db.push(Value::Sql(Rc::new(Sql {
                    text: String::new(),
                    params: Vec::new(),
                    dynamic: true,
                })));
            }
            return Value::Reaching(Rc::new(opaque_db));
        }
        if obj.opaque && !opaque_vals.is_empty() {
            let prop_vals: Vec<Value<'a>> = obj.props.iter().map(|(_, v)| v.clone()).collect();
            let has_sql = opaque_vals.iter().any(|v| self.value_has_sql(v))
                || prop_vals.iter().any(|v| self.value_has_sql(v));
            let merged_mut = self.merge_mutables_slice(&opaque_vals, &prop_vals);
            if (has_sql || merged_mut.is_some())
                && prop_vals.iter().any(|v| self.value_reaches_db_in_ctx(v))
            {
                let mut reaching: Vec<Value<'a>> = prop_vals
                    .into_iter()
                    .filter(|v| self.value_reaches_db_in_ctx(v))
                    .collect();
                if let Some(m) = merged_mut {
                    if has_sql && let Value::Mutable(id) = m {
                        self.process_db.sql_containers.insert(id);
                    }
                    reaching.push(m);
                }
                if has_sql {
                    reaching.push(Value::Sql(Rc::new(Sql {
                        text: String::new(),
                        params: Vec::new(),
                        dynamic: true,
                    })));
                }
                return Value::Reaching(Rc::new(reaching));
            }
            if let Some(m) = merged_mut {
                // `{ ...m, ... }` constructs a fresh shallow object: allocate a
                // new mutable id linked to `m` for DB/summary taint propagation
                // so top-level writes/deletes on the copy do not invalidate
                // `tracked_objs` of the original spread source.
                let new_id = self.fresh_id();
                if let Value::Mutable(old_id) = m {
                    self.link_mutable_pair(new_id, old_id);
                    if self.process_db.containers.contains(&old_id) {
                        let sites = self
                            .process_db
                            .container_sites
                            .get(&old_id)
                            .cloned()
                            .unwrap_or_default();
                        self.taint_mutable(new_id, &Value::Reaching(Rc::new(sites)));
                    }
                    if self.process_db.sql_containers.contains(&old_id) {
                        self.process_db.sql_containers.insert(new_id);
                    }
                }
                if has_sql {
                    self.process_db.sql_containers.insert(new_id);
                }
                if opaque_has_summary_arg {
                    self.taint_summary_arg_mutable(new_id);
                }
                if !self.process_db.containers.contains(&new_id)
                    && !self.process_db.class_containers.contains(&new_id)
                    && !self.summary_arg_containers.contains(&new_id)
                    && !self.writes.builtin_proto_written
                    && !self.writes.symbol_tampered
                    && !self.writes.writes_builtin("Object")
                {
                    let scalar_props: Vec<(String, Value<'a>)> = obj
                        .props
                        .iter()
                        .filter(|(_, v)| super::bind::is_tracked_scalar(v))
                        .cloned()
                        .collect();
                    if !scalar_props.is_empty() {
                        self.process_db.tracked_objs.insert(
                            new_id,
                            Some((
                                self.current_loop,
                                Rc::new(Obj {
                                    props: scalar_props,
                                    opaque: true,
                                    absent: Vec::new(),
                                }),
                                None,
                            )),
                        );
                    }
                }
                return Value::Mutable(new_id);
            }
            if has_sql {
                return Value::Sql(Rc::new(Sql {
                    text: String::new(),
                    params: Vec::new(),
                    dynamic: true,
                }));
            }
            if !self.summarizing.is_empty() && opaque_has_summary_arg {
                let mut reaching: Vec<Value<'a>> = prop_vals
                    .into_iter()
                    .filter(|v| self.value_reaches_db_in_ctx(v))
                    .collect();
                if !reaching.is_empty() {
                    reaching.push(Value::SummaryArg);
                    return Value::Reaching(Rc::new(reaching));
                }
                return Value::SummaryArg;
            }
        }
        Value::Object(Rc::new(obj))
    }
    /// Collapses a pending `CondObj` tree into `obj`, preserving the exact
    /// finite union of keys across leaves when every leaf is a non-opaque `Obj`
    /// (#200). Falls back to opaque with empty `absent` if any leaf is opaque
    /// or non-object.
    fn collapse_cond_into_obj(&mut self, cond_obj: &mut Option<CondObj<'a>>, obj: &mut Obj<'a>) {
        let Some(tree) = cond_obj.take() else {
            return;
        };
        if let Some(collapsed) = self.collapse_cond_tree_to_obj(&tree) {
            if obj.props.is_empty() && !obj.opaque && obj.absent.is_empty() {
                *obj = collapsed;
            } else {
                if obj.opaque {
                    for (k, _) in &collapsed.props {
                        obj.absent.retain(|a| a != k);
                    }
                }
                obj.props.extend(collapsed.props);
            }
            return;
        }
        let mut all_props: Vec<(String, Value<'a>)> = Vec::new();
        tree.visit_leaves(&mut |leaf| {
            if let CondLeaf::Obj(o) = leaf {
                all_props.extend(o.props.iter().cloned());
            }
        });
        obj.props.extend(all_props);
        self.overridable(obj);
        obj.absent.clear();
    }
    /// Collapses a `CondObj` whose every leaf is a non-opaque `Obj` into a
    /// single closed (`!opaque`) `Obj`, merging each key across all leaves
    /// (treating keys absent in a leaf as `Value::Undefined`) (#200).
    pub(super) fn collapse_cond_tree_to_obj(&mut self, tree: &CondObj<'a>) -> Option<Obj<'a>> {
        let mut leaves: Vec<Rc<Obj<'a>>> = Vec::new();
        let mut all_closed_objs = true;
        tree.visit_leaves(&mut |leaf| match leaf {
            CondLeaf::Obj(o) if !o.opaque => leaves.push(o.clone()),
            _ => all_closed_objs = false,
        });
        if !all_closed_objs {
            return None;
        }
        if leaves.is_empty() {
            return Some(Obj::default());
        }
        let mut keys: Vec<String> = Vec::new();
        for o in &leaves {
            for (k, _) in &o.props {
                if !keys.contains(k) {
                    keys.push(k.clone());
                }
            }
        }
        let mut props = Vec::with_capacity(keys.len());
        for k in keys {
            let mut merged: Option<Value<'a>> = None;
            for o in &leaves {
                let leaf_val = o
                    .props
                    .iter()
                    .rev()
                    .find(|(pk, _)| pk == &k)
                    .map_or(Value::Undefined, |(_, v)| v.clone());
                merged = Some(match merged {
                    Some(acc) => self.merge(acc, leaf_val),
                    None => leaf_val,
                });
            }
            props.push((k, merged.unwrap_or(Value::Undefined)));
        }
        Some(Obj {
            props,
            opaque: false,
            absent: Vec::new(),
        })
    }
    /// Evaluates a spread argument `{ ...e }`, preserving closed-key-set
    /// precision for conditional (`c ? t : e`) and logical-AND (`c && rhs`)
    /// spreads even when branch values have side effects, `Mutable`, `Sql`,
    /// or DB reachability that prevented building a clean `CondObj` (#200).
    ///
    /// Note on JS semantics:
    /// - For `lhs && rhs`, every JS falsy value (`false`, `null`, `undefined`,
    ///   `+0`, `-0`, `NaN`, `0n`, `""`) spreads 0 properties in `{ ...val }`,
    ///   and any truthy `lhs` discards `lhs` and spreads `rhs`.
    /// - For `lhs || rhs` and `lhs ?? rhs`, a truthy/non-nullish `lhs` IS
    ///   returned directly, so those are NOT handled here and continue through
    ///   `self.eval` (failing closed when `lhs` can be an opaque object).
    fn eval_spread_expr(&mut self, e: &'a Expression<'a>) -> SpreadEval<'a> {
        match strip_parens(e) {
            Expression::ConditionalExpression(c) => {
                let test = self.eval(&c.test);
                if let Value::Bool(b) = test {
                    let taken = if b { &c.consequent } else { &c.alternate };
                    return self.eval_spread_expr(taken);
                }
                let test_has_arg = self.has_summary_arg(&test);
                let cond = self.to_cond(&test);
                let mut tv = SpreadEval::Value(Value::Unknown);
                let then = self.capture(|x| tv = x.eval_spread_expr(&c.consequent));
                let mut ev = SpreadEval::Value(Value::Unknown);
                let otherwise = self.capture(|x| ev = x.eval_spread_expr(&c.alternate));
                let has_ops = !then.is_empty() || !otherwise.is_empty();
                if has_ops {
                    let site = self.site(c.span);
                    self.emit(IOp::If {
                        cond: cond.clone(),
                        site,
                        then,
                        otherwise,
                    });
                }
                if !test_has_arg
                    && !has_ops
                    && let (SpreadEval::Value(t_val), SpreadEval::Value(e_val)) = (&tv, &ev)
                {
                    if t_val.same(e_val) {
                        return SpreadEval::Value(t_val.clone());
                    }
                    if let Some(cond_obj) = self.make_cond_obj(cond, c.span, t_val, e_val) {
                        return SpreadEval::Value(cond_obj);
                    }
                }
                if !test_has_arg
                    && let (Some(a), Some(b)) =
                        (self.as_closed_spread(&tv), self.as_closed_spread(&ev))
                {
                    return SpreadEval::Closed(self.merge_closed_spreads(a, b));
                }
                let t_val = self.spread_eval_to_value(tv);
                let e_val = self.spread_eval_to_value(ev);
                let merged = self.merge(t_val, e_val);
                if test_has_arg {
                    match merged {
                        Value::Unknown => SpreadEval::Value(Value::SummaryArg),
                        Value::Mutable(id) => {
                            self.taint_summary_arg_mutable(id);
                            SpreadEval::Value(Value::Mutable(id))
                        }
                        other => SpreadEval::Value(other),
                    }
                } else {
                    SpreadEval::Value(merged)
                }
            }
            Expression::LogicalExpression(l) if l.operator == LogicalOperator::And => {
                let left = self.eval(&l.left);
                if matches!(left, Value::Bool(false) | Value::Null | Value::Undefined) {
                    return SpreadEval::Value(left);
                }
                if matches!(
                    left,
                    Value::Bool(true) | Value::Object(_) | Value::Array(_) | Value::Mutable(_)
                ) {
                    return self.eval_spread_expr(&l.right);
                }
                let left_has_arg = self.has_summary_arg(&left);
                let mut right = SpreadEval::Value(Value::Unknown);
                let ops = self.capture(|x| right = x.eval_spread_expr(&l.right));
                let lc = self.to_cond(&left);
                let site = self.site(l.span);
                let no_ops = ops.is_empty();
                self.emit_branch(lc.clone(), site, ops);
                if no_ops
                    && !left_has_arg
                    && let SpreadEval::Value(r_val) = &right
                    && !self.value_reaches_db_in_ctx(&left)
                    && self.merge_mutables(&left, r_val).is_none()
                    && let Some(cond_obj) =
                        self.make_cond_obj(lc, l.span, r_val, &Value::Bool(false))
                {
                    return SpreadEval::Value(cond_obj);
                }
                if !left_has_arg && let Some(mut closed) = self.as_closed_spread(&right) {
                    for (_, _, always_present) in &mut closed.entries {
                        *always_present = false;
                    }
                    return SpreadEval::Closed(closed);
                }
                let r_val = self.spread_eval_to_value(right);
                let has_sql = self.value_has_sql(&left) || self.value_has_sql(&r_val);
                let has_arg = left_has_arg || self.has_summary_arg(&r_val);
                if self.value_reaches_db_in_ctx(&left) || self.value_reaches_db_in_ctx(&r_val) {
                    let mut alts = if left.same(&r_val) {
                        if matches!(left, Value::Reaching(_)) && !has_sql {
                            return SpreadEval::Value(left);
                        }
                        vec![left]
                    } else {
                        vec![left, r_val]
                    };
                    if has_sql {
                        alts.push(Value::Sql(Rc::new(Sql {
                            text: String::new(),
                            params: Vec::new(),
                            dynamic: true,
                        })));
                    }
                    return SpreadEval::Value(Value::Reaching(Rc::new(alts)));
                }
                if let Some(m) = self.merge_mutables(&left, &r_val) {
                    if has_sql && let Value::Mutable(id) = m {
                        self.process_db.sql_containers.insert(id);
                    }
                    if has_arg && let Value::Mutable(id) = m {
                        self.taint_summary_arg_mutable(id);
                    }
                    return SpreadEval::Value(m);
                }
                if has_sql {
                    return SpreadEval::Value(Value::Sql(Rc::new(Sql {
                        text: String::new(),
                        params: Vec::new(),
                        dynamic: true,
                    })));
                }
                if has_arg {
                    return SpreadEval::Value(Value::SummaryArg);
                }
                SpreadEval::Value(Value::Unknown)
            }
            _ => SpreadEval::Value(self.eval(e)),
        }
    }
    /// Converts a `CondObj` whose every `Obj` leaf is non-opaque into a
    /// `ClosedSpread`. Fails closed (`None`) if any leaf is opaque.
    fn cond_obj_to_closed_spread(&mut self, tree: &CondObj<'a>) -> Option<ClosedSpread<'a>> {
        let mut leaves: Vec<CondLeaf<'a>> = Vec::new();
        let mut has_opaque = false;
        tree.visit_leaves(&mut |leaf| {
            if let CondLeaf::Obj(o) = leaf
                && o.opaque
            {
                has_opaque = true;
            }
            leaves.push(leaf.clone());
        });
        if has_opaque {
            return None;
        }
        let mut keys: Vec<String> = Vec::new();
        for leaf in &leaves {
            if let CondLeaf::Obj(o) = leaf {
                for (k, v) in &o.props {
                    if !self.is_closed_spread_value(v) {
                        return None;
                    }
                    if !keys.contains(k) {
                        keys.push(k.clone());
                    }
                }
            }
        }
        let mut entries = Vec::with_capacity(keys.len());
        for k in keys {
            let mut always_present = true;
            let mut merged: Option<Value<'a>> = None;
            for leaf in &leaves {
                match leaf {
                    CondLeaf::Obj(o) => {
                        if let Some((_, v)) = o.props.iter().rev().find(|(pk, _)| pk == &k) {
                            merged = Some(match merged {
                                Some(acc) => self.merge(acc, v.clone()),
                                None => v.clone(),
                            });
                        } else {
                            always_present = false;
                        }
                    }
                    CondLeaf::Null | CondLeaf::Undefined | CondLeaf::Falsy => {
                        always_present = false;
                    }
                }
            }
            entries.push((k, merged.unwrap_or(Value::Undefined), always_present));
        }
        Some(ClosedSpread { entries })
    }
    /// Whether a property value may stay inside a collapsed `ClosedSpread`:
    /// no DB reachability, no SQL fragment, and no code/strategy values
    /// (`Func`, `Instance`, `Class`, `OneOf`). Untainted `Value::Mutable`
    /// values (e.g. helper-computed JSON objects) are allowed while DB, SQL,
    /// and callable branches fail closed to opaque/havoc (#200 R2).
    fn is_closed_spread_value(&mut self, v: &Value<'a>) -> bool {
        !self.value_reaches_db(v)
            && !self.value_has_sql(v)
            && !value_contains(v, &|x| {
                matches!(
                    x,
                    Value::Func(_) | Value::Instance(_) | Value::Class(_) | Value::OneOf(_)
                )
            })
    }
    /// Converts a branch's `SpreadEval` into a `ClosedSpread` iff every
    /// possible runtime value of the branch is either a non-opaque data `Obj`
    /// (passing `is_closed_spread_value`) or a spread-empty primitive
    /// (`false`, `null`, `undefined`).
    fn as_closed_spread(&mut self, ev: &SpreadEval<'a>) -> Option<ClosedSpread<'a>> {
        match ev {
            SpreadEval::Closed(c) => Some(c.clone()),
            SpreadEval::Value(Value::Object(o)) if !o.opaque => {
                if !o.props.iter().all(|(_, v)| self.is_closed_spread_value(v)) {
                    return None;
                }
                let mut keys: Vec<String> = Vec::new();
                for (k, _) in &o.props {
                    if !keys.contains(k) {
                        keys.push(k.clone());
                    }
                }
                let entries = keys
                    .into_iter()
                    .map(|k| {
                        let v = o
                            .props
                            .iter()
                            .rev()
                            .find(|(pk, _)| pk == &k)
                            .map_or(Value::Undefined, |(_, v)| v.clone());
                        (k, v, true)
                    })
                    .collect();
                Some(ClosedSpread { entries })
            }
            SpreadEval::Value(Value::CondObj(c)) => self.cond_obj_to_closed_spread(c),
            SpreadEval::Value(Value::Null | Value::Undefined | Value::Bool(false)) => {
                Some(ClosedSpread {
                    entries: Vec::new(),
                })
            }
            _ => None,
        }
    }
    /// Merges two branches of a conditional spread into a single `ClosedSpread`.
    fn merge_closed_spreads(
        &mut self,
        a: ClosedSpread<'a>,
        b: ClosedSpread<'a>,
    ) -> ClosedSpread<'a> {
        let mut keys: Vec<String> = Vec::new();
        for (k, _, _) in a.entries.iter().chain(b.entries.iter()) {
            if !keys.contains(k) {
                keys.push(k.clone());
            }
        }
        let mut entries = Vec::with_capacity(keys.len());
        for k in keys {
            let ea = a.entries.iter().find(|(ak, _, _)| ak == &k);
            let eb = b.entries.iter().find(|(bk, _, _)| bk == &k);
            match (ea, eb) {
                (Some((_, va, true)), Some((_, vb, true))) => {
                    let merged = self.merge(va.clone(), vb.clone());
                    entries.push((k, merged, true));
                }
                (Some((_, va, _)), Some((_, vb, _))) => {
                    let merged = self.merge(va.clone(), vb.clone());
                    entries.push((k, merged, false));
                }
                (Some((_, va, _)), None) => entries.push((k, va.clone(), false)),
                (None, Some((_, vb, _))) => entries.push((k, vb.clone(), false)),
                (None, None) => unreachable!("key came from a or b"),
            }
        }
        ClosedSpread { entries }
    }
    /// Applies a `ClosedSpread` onto `obj`, merging optional keys with any
    /// prior value on `obj` and keeping keys outside the spread untouched.
    fn apply_closed_spread(&mut self, obj: &mut Obj<'a>, closed: ClosedSpread<'a>) {
        for (k, val, always_present) in closed.entries {
            let next_val = if always_present {
                val
            } else {
                let prev = obj.get(&k);
                self.merge(prev, val)
            };
            if obj.opaque {
                obj.absent.retain(|a| a != &k);
            }
            obj.props.push((k, next_val));
        }
    }
    /// Extracts the keys of a `ClosedSpread` when every key is non-sensitive
    /// and every branch value is clean (no DB/Mutable/Sql/CondObj), so an
    /// active `CondObj` on the enclosing object does not need to collapse.
    fn closed_spread_non_sensitive_keys(
        &mut self,
        closed: &ClosedSpread<'a>,
    ) -> Option<Vec<String>> {
        let mut keys = Vec::with_capacity(closed.entries.len());
        for (k, v, _) in &closed.entries {
            if self.is_sensitive_key(k)
                || value_contains(v, &|x| matches!(x, Value::CondObj(_)))
                || !self.is_clean_cond_value(v)
            {
                return None;
            }
            keys.push(k.clone());
        }
        Some(keys)
    }
    /// Converts a `SpreadEval` back into a `Value` for fail-closed merging
    /// when a sibling branch is opaque.
    fn spread_eval_to_value(&self, ev: SpreadEval<'a>) -> Value<'a> {
        match ev {
            SpreadEval::Value(v) => v,
            SpreadEval::Closed(c) => Value::Object(Rc::new(Obj {
                props: c.entries.into_iter().map(|(k, v, _)| (k, v)).collect(),
                opaque: false,
                absent: Vec::new(),
            })),
        }
    }
    /// Whether `key` can affect any status, tracked field, relation, unique
    /// key, or data-access operator. Keys outside this set can be collapsed to
    /// `Unknown` inside conditional spreads without losing model precision or
    /// multiplying branches (#100).
    fn is_sensitive_key(&self, key: &str) -> bool {
        let t = &self.p.data.table;
        let args = &t.args;
        let f = &t.filter;
        let w = &t.write;
        if key == args.r#where
            || key == args.data
            || key == args.create
            || key == args.update
            || key == args.skip_duplicates
            || key == args.select
            || key == args.omit
            || key == args.sum
            || args.plain.iter().any(|p| p == key)
            || key == f.equals
            || key == f.not
            || key == f.r#in
            || key == f.not_in
            || key == f.lt
            || key == f.lte
            || key == f.gt
            || key == f.gte
            || key == f.and
            || key == f.or
            || key == f.negate
            || key == f.is
            || key == f.is_not
            || key == w.set
            || key == w.increment
            || key == w.decrement
            || key == w.connect
            || key == w.disconnect
            || key == w.connect_by
            || key == t.transaction.isolation
            || t.nested.writes.iter().any(|k| k == key)
            || t.nested.rekeys.iter().any(|k| k == key)
            || t.nested
                .payloads
                .iter()
                .any(|p| p.key == key || p.data.iter().any(|d| d == key))
        {
            return true;
        }
        if self.ents.iter().any(|e| {
            e.status_field.as_deref() == Some(key)
                || e.nums.iter().any(|n| n == key)
                || e.times.iter().any(|tm| tm == key)
                || e.tags.iter().any(|tg| tg == key)
                || e.generated.iter().any(|g| g == key)
                || e.set_later.iter().any(|s| s == key)
                || e.rels.iter().any(|(r, _)| r == key)
        }) {
            return true;
        }
        let schema = &self.p.schema;
        for (model_idx, m) in schema.models.iter().enumerate() {
            let is_promised = self
                .model_entity
                .get(model_idx)
                .and_then(|e| *e)
                .is_some_and(|e| self.ents[e].promised);
            if m.fields.iter().any(|field| {
                (field.name == key
                    && (field.id
                        || field.unique
                        || field.updated_at
                        || field.relation.is_some()
                        || schema.models.iter().any(|other| other.name == field.ty)
                        || (is_promised
                            && (matches!(
                                field.ty.as_str(),
                                "Int" | "BigInt" | "Float" | "Decimal" | "DateTime"
                            ) || schema.enum_def(&field.ty).is_some()))))
                    || field.relation_fields.iter().any(|fk| fk == key)
            }) {
                return true;
            }
            for compound in &m.block_keys {
                if compound.iter().any(|f| f == key) || compound.join("_") == key {
                    return true;
                }
            }
        }
        false
    }
    /// Whether `v` may live inside a `Value::CondObj`: no DB reachability, no
    /// code (`Func`/`Instance`/`Class`), no `Mutable`, and no `Sql` fragment.
    fn is_clean_cond_value(&mut self, v: &Value<'a>) -> bool {
        !self.value_reaches_db_in_ctx(v)
            && !self.has_summary_arg(v)
            && !value_contains(v, &|x| {
                matches!(
                    x,
                    Value::Func(_)
                        | Value::Instance(_)
                        | Value::Class(_)
                        | Value::Mutable(_)
                        | Value::Sql(_)
                        | Value::SummaryArg
                )
            })
    }
    /// If every property in every leaf object of `ext` has a non-sensitive key
    /// and a plain (non-DB-reaching, non-mutable, non-SQL, non-conditional)
    /// value, returns the distinct keys so `eval_object` can record them as
    /// `Unknown` without branching (#100).
    fn non_sensitive_spread_keys(&mut self, ext: &CondObj<'a>) -> Option<Vec<String>> {
        let mut objs = Vec::new();
        ext.visit_leaves(&mut |leaf| {
            if let CondLeaf::Obj(o) = leaf {
                objs.push(o.clone());
            }
        });
        let mut keys = Vec::new();
        for o in objs {
            if o.opaque {
                return None;
            }
            for (k, v) in &o.props {
                if self.is_sensitive_key(k)
                    || value_contains(v, &|x| matches!(x, Value::CondObj(_)))
                    || !self.is_clean_cond_value(v)
                {
                    return None;
                }
                if !keys.contains(k) {
                    keys.push(k.clone());
                }
            }
        }
        Some(keys)
    }
    /// Builds a `Value::CondObj` from two pure branch values when both are
    /// statically-known spreadable values (at least one `Obj`, no DB access,
    /// no `Mutable`, no code or `Sql` values, within `MAX_COND_LEAVES`).
    fn make_cond_obj(
        &mut self,
        cond: ICond,
        span: oxc_span::Span,
        tv: &Value<'a>,
        ev: &Value<'a>,
    ) -> Option<Value<'a>> {
        if !self.is_clean_cond_value(tv) || !self.is_clean_cond_value(ev) {
            return None;
        }
        let left = CondObj::as_spread_value(tv)?;
        let right = CondObj::as_spread_value(ev)?;
        if !left.has_obj() && !right.has_obj() {
            return None;
        }
        if left.leaf_count() + right.leaf_count() > MAX_COND_LEAVES {
            return None;
        }
        let site = self.site(span);
        Some(Value::CondObj(Rc::new(CondObj::Branch {
            cond: strip_elapsed(cond),
            site,
            then: left,
            otherwise: right,
        })))
    }
    /// After a spread of something unknown, every earlier property may have
    /// been overridden: each is now either its value or anything.
    fn overridable(&mut self, obj: &mut Obj<'a>) {
        let props = std::mem::take(&mut obj.props);
        obj.props = props
            .into_iter()
            .map(|(k, v)| {
                if self.pure == 0 {
                    self.make_dirty(&v);
                }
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
        let test_has_arg = self.has_summary_arg(&test);
        let cond = self.to_cond(&test);
        let then_prim_syms = self.typeof_primitive_syms(&c.test, true);
        let else_prim_syms = self.typeof_primitive_syms(&c.test, false);
        let mut tv = Value::Unknown;
        let then = self.capture(|x| {
            let saved = x.narrow_primitive_syms(&then_prim_syms);
            tv = x.eval_forward(&c.consequent, awaited);
            for (sym, old) in saved {
                x.frame_mut().locals.insert(sym, old);
            }
        });
        let mut ev = Value::Unknown;
        let otherwise = self.capture(|x| {
            let saved = x.narrow_primitive_syms(&else_prim_syms);
            ev = x.eval_forward(&c.alternate, awaited);
            for (sym, old) in saved {
                x.frame_mut().locals.insert(sym, old);
            }
        });
        if !then.is_empty() || !otherwise.is_empty() {
            let site = self.site(c.span);
            self.emit(IOp::If {
                cond,
                site,
                then,
                otherwise,
            });
            let merged = self.merge(tv, ev);
            return if test_has_arg {
                match merged {
                    Value::Unknown => Value::SummaryArg,
                    Value::Mutable(id) => {
                        self.taint_summary_arg_mutable(id);
                        Value::Mutable(id)
                    }
                    other => other,
                }
            } else {
                merged
            };
        }
        if !test_has_arg
            && !tv.same(&ev)
            && let Some(cond_obj) = self.make_cond_obj(cond.clone(), c.span, &tv, &ev)
        {
            return cond_obj;
        }
        if !test_has_arg
            && let (Some(tcs), Some(ecs)) = (CondStr::from_value(&tv), CondStr::from_value(&ev))
            && let Some(branch) = CondStr::branch(cond.clone(), tcs, ecs, MAX_COND_LEAVES)
        {
            return match branch.as_ref() {
                CondStr::Leaf(s) => Value::Str(s.clone()),
                _ => Value::CondStr(branch),
            };
        }
        if !test_has_arg && !matches!(cond, ICond::Opaque) {
            let tv_guarded = matches!(tv, Value::Decimal(_))
                && !self.value_reaches_db_in_ctx(&tv)
                && !self.has_summary_arg(&tv)
                && !self.value_has_sql(&tv);
            let ev_guarded = matches!(ev, Value::Decimal(_))
                && !self.value_reaches_db_in_ctx(&ev)
                && !self.has_summary_arg(&ev)
                && !self.value_has_sql(&ev);
            let prim_of = |v: &Value<'a>| match v {
                Value::Decimal(inner) => match inner.as_ref() {
                    Value::Name(n) if self.primitive_names.contains(n) => Some(n.clone()),
                    _ => None,
                },
                _ => None,
            };
            if tv_guarded && matches!(ev, Value::Null | Value::Undefined) {
                let prim = prim_of(&tv);
                return Value::Guarded {
                    cond,
                    value: Rc::new(tv),
                    fallback: Rc::new(ev),
                    prim,
                };
            }
            if ev_guarded && matches!(tv, Value::Null | Value::Undefined) {
                let prim = prim_of(&ev);
                return Value::Guarded {
                    cond: cond.not(),
                    value: Rc::new(ev),
                    fallback: Rc::new(tv),
                    prim,
                };
            }
        }
        let merged = self.merge(tv, ev);
        if test_has_arg {
            match merged {
                Value::Unknown => Value::SummaryArg,
                Value::Mutable(id) => {
                    self.taint_summary_arg_mutable(id);
                    Value::Mutable(id)
                }
                other => other,
            }
        } else {
            merged
        }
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
        match (&a, &b) {
            (
                Value::Null | Value::Undefined,
                Value::Guarded {
                    cond,
                    value,
                    fallback,
                    prim,
                },
            )
            | (
                Value::Guarded {
                    cond,
                    value,
                    fallback,
                    prim,
                },
                Value::Null | Value::Undefined,
            ) if matches!(fallback.as_ref(), Value::Null | Value::Undefined) => {
                return Value::Guarded {
                    cond: ICond::And(vec![ICond::Opaque, cond.clone()]),
                    value: value.clone(),
                    fallback: fallback.clone(),
                    prim: prim.clone(),
                };
            }
            _ => {}
        }
        // Both sides code known exactly (`cond ? this.card : this.bank`):
        // exactly one of them, each followed as an alternative (#66).
        if let Some(alts) = callee_set(&[a.clone(), b.clone()]) {
            return alts;
        }
        let has_sql = self.value_has_sql(&a) || self.value_has_sql(&b);
        if self.value_reaches_db_in_ctx(&a) || self.value_reaches_db_in_ctx(&b) {
            let mut alts = vec![a, b];
            if has_sql {
                alts.push(Value::Sql(Rc::new(Sql {
                    text: String::new(),
                    params: Vec::new(),
                    dynamic: true,
                })));
            }
            Value::Reaching(Rc::new(alts))
        } else if let Some(m) = self.merge_mutables(&a, &b) {
            if has_sql && let Value::Mutable(id) = m {
                self.process_db.sql_containers.insert(id);
            }
            if (self.has_summary_arg(&a) || self.has_summary_arg(&b))
                && let Value::Mutable(id) = m
            {
                self.taint_summary_arg_mutable(id);
            }
            m
        } else if has_sql {
            Value::Sql(Rc::new(Sql {
                text: String::new(),
                params: Vec::new(),
                dynamic: true,
            }))
        } else if self.has_summary_arg(&a) || self.has_summary_arg(&b) {
            Value::SummaryArg
        } else {
            let has_ref = |v: &Value<'_>| {
                value_contains(v, &|x| {
                    matches!(x, Value::Row(_) | Value::Time(_) | Value::Decimal(_))
                })
            };
            if has_ref(&a) || has_ref(&b) {
                let mut flat = Vec::new();
                for v in [a, b] {
                    match v {
                        Value::OneOf(alts) => flat.extend(alts.iter().cloned()),
                        other => flat.push(other),
                    }
                }
                if flat.len() <= 8 {
                    Value::OneOf(Rc::new(flat))
                } else {
                    if self.pure == 0 {
                        for v in &flat {
                            self.make_dirty(v);
                        }
                    }
                    Value::Unknown
                }
            } else {
                Value::Unknown
            }
        }
    }
    fn eval_logical(&mut self, l: &'a LogicalExpression<'a>, awaited: bool) -> Value<'a> {
        let left = self.eval(&l.left);
        if l.operator == LogicalOperator::Coalesce
            && matches!(
                left,
                Value::Db(_)
                    | Value::AmbientCtx(_)
                    | Value::Delegate(..)
                    | Value::Bool(_)
                    | Value::Num(_)
                    | Value::Str(_)
                    | Value::Decimal(_)
                    | Value::Array(_)
                    | Value::Object(_)
                    | Value::Func(_)
                    | Value::Class(_)
                    | Value::Enum(_)
            )
        {
            return left;
        }
        let rhs_prim_syms = match l.operator {
            LogicalOperator::And => self.typeof_primitive_syms(&l.left, true),
            LogicalOperator::Or => self.typeof_primitive_syms(&l.left, false),
            LogicalOperator::Coalesce => Vec::new(),
        };
        let mut right = Value::Unknown;
        let ops = self.capture(|x| {
            let saved = x.narrow_primitive_syms(&rhs_prim_syms);
            right = x.eval_forward(&l.right, awaited);
            for (sym, old) in saved {
                x.frame_mut().locals.insert(sym, old);
            }
        });
        // As a value, `a || b` is one of its operands: exactly which ones
        // when each is code known exactly (`this.override ?? this.bank`, #66).
        let chosen = match l.operator {
            LogicalOperator::And => None,
            _ => fallback_set(&left, &right),
        };
        let reaching = (self.value_reaches_db_in_ctx(&left)
            || self.value_reaches_db_in_ctx(&right))
        .then(|| {
            if left.same(&right) {
                if matches!(left, Value::Reaching(_)) {
                    left.clone()
                } else {
                    Value::Reaching(Rc::new(vec![left.clone()]))
                }
            } else {
                Value::Reaching(Rc::new(vec![left.clone(), right.clone()]))
            }
        });
        let lc = self.to_cond(&left);
        let rc = self.to_cond(&right);
        let site = self.site(l.span);
        match l.operator {
            LogicalOperator::And => {
                let no_ops = ops.is_empty();
                self.emit_branch(lc.clone(), site, ops);
                if let Some(reaching) = reaching {
                    return reaching;
                }
                if let Some(m) = self.merge_mutables(&left, &right) {
                    if (self.has_summary_arg(&left) || self.has_summary_arg(&right))
                        && let Value::Mutable(id) = m
                    {
                        self.taint_summary_arg_mutable(id);
                    }
                    return m;
                }
                if no_ops {
                    if let Value::Bool(true) = left {
                        return right;
                    }
                    if let Value::Bool(false) = left {
                        return Value::Bool(false);
                    }
                    if !self.has_summary_arg(&left)
                        && let Some(cond_obj) =
                            self.make_cond_obj(lc.clone(), l.span, &right, &Value::Bool(false))
                    {
                        return cond_obj;
                    }
                }
                if self.has_summary_arg(&left) || self.has_summary_arg(&right) {
                    return Value::SummaryArg;
                }
                if !self.plain_data(&right) {
                    return Value::OneOf(Rc::new(vec![Value::Bool(false), right]));
                }
                Value::Cond(ICond::And(vec![lc, rc]))
            }
            LogicalOperator::Or => {
                self.emit_branch(lc.clone().not(), site, ops);
                match &left {
                    Value::Undefined | Value::Null | Value::Bool(false) => return right,
                    Value::Bool(true)
                    | Value::Array(_)
                    | Value::Object(_)
                    | Value::Func(_)
                    | Value::Class(_)
                    | Value::Enum(_)
                    | Value::Db(_)
                    | Value::Delegate(..) => return left,
                    Value::Str(s) if !s.is_empty() => return left,
                    Value::Num(n) if *n != 0.0 && !n.is_nan() => return left,
                    Value::Instance(i) if i.fields.is_some() || i.container => return left,
                    Value::CondObj(c) if c.all_objs_present() => return left,
                    _ => {}
                }
                if let Some(chosen) = chosen {
                    return chosen;
                }
                if let Some(reaching) = reaching {
                    return reaching;
                }
                if let Some(m) = self.merge_mutables(&left, &right) {
                    if (self.has_summary_arg(&left) || self.has_summary_arg(&right))
                        && let Value::Mutable(id) = m
                    {
                        self.taint_summary_arg_mutable(id);
                    }
                    return m;
                }
                if self.has_summary_arg(&left) || self.has_summary_arg(&right) {
                    return Value::SummaryArg;
                }
                if !self.plain_data(&left) || !self.plain_data(&right) {
                    return Value::OneOf(Rc::new(vec![left, right]));
                }
                Value::Cond(ICond::Or(vec![lc, rc]))
            }
            LogicalOperator::Coalesce => {
                let no_ops = ops.is_empty();
                self.emit_branch(ICond::Opaque, site, ops);
                match left {
                    Value::Null | Value::Undefined => right,
                    // `paid._sum.amount ?? 0` or `paid._sum.amount ?? new Decimal(0)`:
                    // the sum, 0 over no rows, as the IR's aggregate counts it.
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
                    Value::Name(ref n)
                        if matches!(n.root, ops::Root::Bind(b) if self.binds[b].kind == BindKind::Aggregate)
                            && n.path.len() == 2
                            && n.path[0] == self.p.data.sum_key()
                            && matches!(
                                &right,
                                Value::Decimal(d)
                                    if matches!(d.as_ref(), Value::Num(z) if *z == 0.0)
                                        || matches!(d.as_ref(), Value::Str(s) if s == "0")
                            ) =>
                    {
                        Value::Decimal(Rc::new(Value::Name(Name {
                            root: n.root.clone(),
                            path: Vec::new(),
                        })))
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
                    Value::CondObj(ref c) if c.all_objs_present() => left,
                    Value::CondObj(ref c)
                        if no_ops && !c.has_falsy() && self.is_clean_cond_value(&right) =>
                    {
                        if let Some(fb) = CondObj::as_spread_value(&right)
                            && let Some(next) = c.replace_nullish(&fb, MAX_COND_LEAVES)
                        {
                            Value::CondObj(Rc::new(next))
                        } else {
                            self.merge(left, right)
                        }
                    }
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
            if !self.summarizing.is_empty() {
                let tag_reaches = self.expr_reaches_db_in_ctx(&t.tag, false);
                let expr_reaches = t
                    .quasi
                    .expressions
                    .iter()
                    .any(|e| self.expr_reaches_db_in_ctx(e, false));
                if tag_reaches || expr_reaches {
                    return Value::Reaching(Rc::new(Vec::new()));
                }
            }
            return Value::Unknown;
        }
        let start = self.block.len();
        let mut text = String::new();
        let mut params = Vec::new();
        let mut invalid_escape = false;
        for (i, quasi) in t.quasi.quasis.iter().enumerate() {
            match quasi.value.cooked.as_ref().and_then(|c| c.as_str()) {
                Some(cooked) => text.push_str(cooked),
                None => invalid_escape = true,
            }
            if let Some(e) = t.quasi.expressions.get(i) {
                params.push(self.eval(e));
                text.push_str(&format!("${}", params.len()));
            }
        }
        let dynamic = invalid_escape
            || t.quasi
                .expressions
                .iter()
                .zip(&params)
                .any(|(e, v)| self.value_has_sql(v) || self.p.data.is_fragment(e));
        let data = self.p.data;
        let value = match data.tagged(self, &t.tag, t.span, text, params.clone(), dynamic) {
            Some(v) => v,
            None => {
                let (tag, tag_recv) = if let Some(m) = strip_parens(&t.tag).as_member_expression() {
                    let recv = self.eval(m.object());
                    let tag = match m {
                        oxc_ast::ast::MemberExpression::StaticMemberExpression(s) => {
                            let prop = s.property.name.as_str();
                            let res = self.member(&recv, prop);
                            self.maybe_getter_havoc(&recv, Some(prop), &res, s.span);
                            res
                        }
                        oxc_ast::ast::MemberExpression::ComputedMemberExpression(c) => {
                            let key = self.eval(&c.expression);
                            self.eval_computed_member(c, recv.clone(), key)
                        }
                        oxc_ast::ast::MemberExpression::PrivateFieldExpression(p) => {
                            let key = format!("#{}", p.field.name);
                            let res = self.member(&recv, &key);
                            self.maybe_getter_havoc(&recv, Some(&key), &res, p.span);
                            res
                        }
                    };
                    (tag, Some(recv))
                } else {
                    (self.eval(&t.tag), None)
                };
                if self.pure == 0 {
                    self.make_dirty(&tag);
                    if let Some(ref recv) = tag_recv {
                        self.make_dirty(recv);
                    }
                    for p in &params {
                        self.make_dirty(p);
                    }
                }
                self.note_lost_tagged(&tag, &params);
                if self.value_reaches_db_in_ctx(&tag)
                    || params.iter().any(|p| self.value_reaches_db_in_ctx(p))
                {
                    self.mark_sites(&t.tag);
                    for e in &t.quasi.expressions {
                        self.mark_sites(e);
                    }
                    self.havoc_all(
                        t.span,
                        "tagged template whose tag or interpolated value reaches the database: anything may happen to tracked rows here",
                    );
                }
                if !self.summarizing.is_empty() && params.iter().any(|p| self.has_summary_arg(p)) {
                    Value::SummaryArg
                } else {
                    Value::Unknown
                }
            }
        };
        self.detach_unawaited(start, awaited, false, t.span);
        value
    }
    /// Whether `class` is a self-contained plain data class (no superclass,
    /// no accessors/computed keys, no dynamic/proto writes, and constructor
    /// body contains only pure throw guards and static `this.<field> = <expr>`
    /// assignments).
    pub(crate) fn is_plain_data_class(&mut self, class: ClassRef<'a>) -> bool {
        if class.class.heritage.is_some()
            || class.class.declare
            || self.class_reaches_db(class, class, false)
            || self.writes.builtin_proto_written
            || self.writes.symbol_tampered
            || self.writes.accessor("__proto__")
            || self.writes.accessor("prototype")
            || self.writes.this_any.iter().any(|c| c.key() == class.key())
            || !class
                .class
                .decorators
                .iter()
                .all(|d| super::super::writes::is_nestjs_metadata_decorator(self.p, class.file, d))
        {
            return false;
        }
        for el in &class.class.body.body {
            match el {
                ClassElement::PropertyDefinition(p) => {
                    if !matches!(
                        p.key,
                        PropertyKey::StaticIdentifier(_) | PropertyKey::StringLiteral(_)
                    ) || !p.decorators.iter().all(|d| {
                        super::super::writes::is_nestjs_metadata_decorator(self.p, class.file, d)
                    }) {
                        return false;
                    }
                    let Some(name) = super::key_name(&p.key) else {
                        return false;
                    };
                    if matches!(name.as_str(), "__proto__" | "prototype" | "constructor") {
                        return false;
                    }
                    if !p.r#static
                        && let Some(v) = &p.value
                        && (expr_has_side_effect(v)
                            || matches!(
                                strip_parens(v),
                                Expression::ArrowFunctionExpression(_)
                                    | Expression::FunctionExpression(_)
                                    | Expression::ClassExpression(_)
                            ))
                    {
                        return false;
                    }
                }
                ClassElement::MethodDefinition(m)
                    if m.kind == MethodDefinitionKind::Constructor =>
                {
                    if !m.decorators.is_empty() || m.value.params.rest.is_some() {
                        return false;
                    }
                    if let Some(body) = &m.value.body {
                        for stmt in &body.statements {
                            if !is_plain_data_ctor_stmt(stmt) {
                                return false;
                            }
                        }
                    }
                }
                ClassElement::MethodDefinition(m) if m.kind == MethodDefinitionKind::Method => {
                    if !matches!(
                        m.key,
                        PropertyKey::StaticIdentifier(_) | PropertyKey::StringLiteral(_)
                    ) {
                        return false;
                    }
                }
                _ => return false,
            }
        }
        true
    }

    fn eval_plain_data_class_fields(
        &mut self,
        class: ClassRef<'a>,
        ctor: Option<&'a oxc_ast::ast::Function<'a>>,
        args: &[Value<'a>],
        fields: &mut HashMap<String, Value<'a>>,
    ) {
        // 1. Evaluate non-static property initializers first (JS initialization order).
        for el in &class.class.body.body {
            if let ClassElement::PropertyDefinition(p) = el
                && !p.r#static
                && let Some(name) = super::key_name(&p.key)
                && let Some(init) = &p.value
            {
                let v = self.eval_pure_this(class.file, init, Value::Unknown);
                fields.insert(name, v);
            }
        }
        let Some(ctor) = ctor else {
            return;
        };
        let Some(body) = &ctor.body else {
            return;
        };
        if body.statements.is_empty() {
            return;
        }
        // 2. Bind constructor parameters in a pure frame and evaluate each
        //    `this.<field> = <expr>` assignment.
        let frame = super::super::Frame {
            file: class.file,
            locals: HashMap::new(),
            env: None,
            this: Value::Unknown,
            via: Rc::new(Vec::new()),
            exit: 0,
            returns: Vec::new(),
            func: 0,
            breakables: Vec::new(),
            home: Some(class),
        };
        self.frames.push(frame);
        self.pure += 1;
        for (i, param) in ctor.params.items.iter().enumerate() {
            let v = args.get(i).cloned().unwrap_or(Value::Undefined);
            let v = match &param.initializer {
                Some(init) if matches!(v, Value::Undefined) => self.eval(init),
                _ => v,
            };
            self.bind_pattern(&param.pattern, v);
        }
        for stmt in &body.statements {
            if let Statement::ExpressionStatement(es) = stmt
                && let Expression::AssignmentExpression(a) = strip_parens(&es.expression)
                && a.operator == AssignmentOperator::Assign
                && let AssignmentTarget::StaticMemberExpression(m) = &a.left
                && matches!(strip_parens(&m.object), Expression::ThisExpression(_))
            {
                let v = self.eval(&a.right);
                fields.insert(m.property.name.as_str().to_owned(), v);
            }
        }
        self.pure -= 1;
        self.frames.pop();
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
            let args = self.eval_args(&n.arguments);
            let mut reaching = Vec::new();
            if self.callee_class_reaches_db(&callee) {
                reaching.push(callee);
            }
            for a in args {
                if self.value_reaches_db_in_ctx(&a) {
                    reaching.push(a);
                }
            }
            return if reaching.is_empty() {
                Value::Unknown
            } else {
                Value::Reaching(Rc::new(reaching))
            };
        }
        if matches!(callee, Value::DecimalCtor) {
            return self.decimal_of(&n.arguments);
        }
        // At module level only a project class is built (its arguments are
        // evaluated without running calls).
        let args = self.eval_args(&n.arguments);
        if !matches!(callee, Value::Class(_)) {
            self.note_lost_new(n, &callee, &args);
        }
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
                            && (self.pure == 0 || !self.summarizing.is_empty())
                        {
                            let prev_file = self.frames.last().map(|f| f.file);
                            if self.pure == 0 && prev_file == Some(ctor_class.file) {
                                v = self.with_default(v, init);
                            } else {
                                let dv = self.eval_pure_this(ctor_class.file, init, Value::Unknown);
                                if matches!(v, Value::Undefined) {
                                    v = dv;
                                } else if self.value_reaches_db_in_ctx(&dv) {
                                    v = self.merge(v, dv);
                                }
                            }
                        }
                        if param.accessibility.is_some() || param.readonly {
                            prop_params[i] = true;
                            for id in param.pattern.get_binding_identifiers() {
                                fields.insert(id.name.as_str().to_owned(), v.clone());
                            }
                        } else if self.value_reaches_db_in_ctx(&v) {
                            non_prop_db = true;
                        }
                    }
                    for (i, arg) in args.iter().enumerate() {
                        if !prop_params.get(i).copied().unwrap_or(false)
                            && self.value_reaches_db_in_ctx(arg)
                        {
                            non_prop_db = true;
                        }
                    }
                    if let Some(body) = &ctor.body {
                        ctor_has_body = !body.statements.is_empty();
                    }
                } else if args.iter().any(|a| self.value_reaches_db_in_ctx(a)) {
                    non_prop_db = true;
                }
                if !non_prop_db && self.pure == 0 && self.is_plain_data_class(class) {
                    let mut data_fields = fields.clone();
                    self.eval_plain_data_class_fields(
                        class,
                        ctor_found.map(|(_, c)| c),
                        &args,
                        &mut data_fields,
                    );
                    if data_fields.values().all(|v| self.is_plain_value(v)) {
                        fields = data_fields;
                    }
                }
                let inst = Value::Instance(Rc::new(Instance {
                    class,
                    fields: Some(fields.clone()),
                    container: false,
                }));
                if self.pure == 0 {
                    if !self.summarizing.is_empty()
                        && (ctor_has_body || ctor_found.is_none())
                        && args.iter().any(|a| self.has_summary_arg(a))
                    {
                        self.summary_lost = true;
                    }
                    if non_prop_db {
                        let db_arg = args
                            .iter()
                            .find(|a| self.value_reaches_db_in_ctx(a))
                            .cloned()
                            .unwrap_or(Value::Reaching(Rc::new(Vec::new())));
                        for arg in &args {
                            self.taint_mutables_in(arg, &db_arg);
                        }
                        if ctor_has_body || ctor_found.is_none() {
                            for arg in &args {
                                if self.value_reaches_db_in_ctx(arg) {
                                    self.mark_value_sites(arg);
                                }
                            }
                            self.havoc_all(
                                n.span,
                                "passes database access to a constructor whose body the extractor does not execute: anything may happen to tracked rows here",
                            );
                        }
                        return Value::Reaching(Rc::new(vec![inst, db_arg]));
                    } else if ctor_has_body && let Some((ctor_class, ctor)) = ctor_found {
                        let ctor_fn = super::member::class_method(
                            ctor_class,
                            ctor,
                            inst.clone(),
                            Some("constructor"),
                        );
                        if self.value_reaches_db_in_ctx(&ctor_fn) {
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
                    let mut chain_risky = class.class.declare
                        || ctor_has_body
                        || (ctor_found.is_none() && class.class.heritage.is_some());
                    if !chain_risky {
                        let mut cur = Some(class);
                        for _ in 0..32 {
                            let Some(c) = cur else { break };
                            if c.class.declare
                                || !c.class.decorators.iter().all(|d| {
                                    super::super::writes::is_nestjs_metadata_decorator(
                                        self.p, c.file, d,
                                    )
                                })
                            {
                                chain_risky = true;
                                break;
                            }
                            for el in &c.class.body.body {
                                let init = match el {
                                    ClassElement::PropertyDefinition(p) if !p.r#static => {
                                        p.value.as_ref()
                                    }
                                    ClassElement::AccessorProperty(p) if !p.r#static => {
                                        p.value.as_ref()
                                    }
                                    _ => None,
                                };
                                if init.is_some_and(expr_has_side_effect) {
                                    chain_risky = true;
                                    break;
                                }
                            }
                            if chain_risky {
                                break;
                            }
                            if c.class.heritage.is_some() {
                                match self.super_class(c) {
                                    Some(parent) => cur = Some(parent),
                                    None => {
                                        chain_risky = true;
                                        break;
                                    }
                                }
                            } else {
                                break;
                            }
                        }
                    }
                    if chain_risky {
                        for arg in &args {
                            self.make_dirty(arg);
                        }
                    }
                } else if !self.summarizing.is_empty() && non_prop_db {
                    return Value::Reaching(Rc::new(vec![inst]));
                }
                inst
            }
            _ => {
                if self.pure == 0 {
                    for arg in &args {
                        self.make_dirty(arg);
                    }
                }
                let db = args.iter().any(|a| self.value_reaches_db_in_ctx(a));
                let reaches_callee = self.callee_class_reaches_db(&callee);
                if db || reaches_callee {
                    let db_arg = args
                        .iter()
                        .find(|a| self.value_reaches_db_in_ctx(a))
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
                } else if self.pure == 0
                    && ["Map", "Set", "WeakMap", "WeakSet"]
                        .iter()
                        .any(|g| self.is_global(&n.callee, g))
                {
                    let id = self.fresh_id();
                    if args.iter().any(|a| self.value_reaches_db_or_class(a)) {
                        self.taint_class_mutable(id);
                    }
                    if !self.summarizing.is_empty() && args.iter().any(|a| self.has_summary_arg(a))
                    {
                        self.summary_arg_containers.insert(id);
                    }
                    Value::Mutable(id)
                } else if !self.summarizing.is_empty() {
                    let arg_has_summary = args.iter().any(|a| self.has_summary_arg(a));
                    let mut_ids = super::bind::collect_mutable_ids_dedup(&args);
                    if mut_ids.len() >= 2 {
                        let first = mut_ids[0];
                        for &other in &mut_ids[1..] {
                            self.link_mutable_pair(first, other);
                        }
                    }
                    if arg_has_summary {
                        for &id in &mut_ids {
                            self.taint_summary_arg_mutable(id);
                        }
                    }
                    if self.is_global(&n.callee, "Proxy")
                        && (arg_has_summary || args.iter().any(|a| self.value_has_risky_func(a)))
                    {
                        self.summary_lost = true;
                        for &id in &mut_ids {
                            self.taint_summary_escaped_mutable(id);
                        }
                        Value::SummaryArg
                    } else if arg_has_summary
                        && [
                            "String",
                            "Number",
                            "Boolean",
                            "Array",
                            "Object",
                            "URL",
                            "URLSearchParams",
                            "Error",
                            "TypeError",
                            "RangeError",
                            "SyntaxError",
                            "ReferenceError",
                            "URIError",
                            "EvalError",
                            "AggregateError",
                        ]
                        .iter()
                        .any(|g| self.is_global(&n.callee, g))
                    {
                        Value::SummaryArg
                    } else {
                        for &id in &mut_ids {
                            self.taint_summary_escaped_mutable(id);
                        }
                        Value::Unknown
                    }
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
            Value::Class(c) => {
                if self.include_classes_in_ctx() {
                    self.class_reaches_db_or_class(*c, *c, false)
                } else {
                    self.class_reaches_db(*c, *c, false)
                }
            }
            Value::OneOf(alts) => {
                let alts = alts.clone();
                alts.iter().any(|a| self.callee_class_reaches_db(a))
            }
            Value::Mutable(id) if self.process_db.class_containers.contains(id) => true,
            other => self.value_reaches_db_in_ctx(other),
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
                let reaches = self.expr_reaches_db_in_ctx(init, false);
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
        if let Some(pre) = self.pre_eval_args.take() {
            return pre;
        }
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
                                if self.pure == 0 {
                                    self.make_dirty(item);
                                }
                                acc = self.merge_spread_tail(acc, item.clone());
                            }
                            spread_tail = Some((first, acc));
                        }
                        other => {
                            if self.pure == 0 {
                                self.make_dirty(&other);
                            }
                            let idx = out.len();
                            let elem = if self.value_reaches_db_in_ctx(&other) {
                                Value::Reaching(Rc::new(vec![other]))
                            } else if self.has_summary_arg(&other) {
                                Value::SummaryArg
                            } else {
                                Value::Unknown
                            };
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
                        if self.pure == 0 {
                            self.make_dirty(&v);
                        }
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
        let has_arg = self.has_summary_arg(&prev) || self.has_summary_arg(&next);
        let mut collect = |x: &mut Self, v: Value<'a>| match v {
            Value::Reaching(inner) => {
                if inner.is_empty() {
                    alts.push(Value::Reaching(inner));
                } else {
                    alts.extend(inner.iter().cloned());
                }
            }
            other if x.value_reaches_db_in_ctx(&other) => alts.push(other),
            _ => {}
        };
        collect(self, prev);
        collect(self, next);
        if !alts.is_empty() {
            Value::Reaching(Rc::new(alts))
        } else if has_arg {
            Value::SummaryArg
        } else {
            Value::Unknown
        }
    }
}

enum SpreadEval<'a> {
    Value(Value<'a>),
    Closed(ClosedSpread<'a>),
}

#[derive(Clone)]
struct ClosedSpread<'a> {
    entries: Vec<(String, Value<'a>, bool)>,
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

fn expr_mentions_this_or_mutates(e: &Expression<'_>) -> bool {
    struct Check {
        bad: bool,
    }
    impl<'a> oxc_ast_visit::Visit<'a> for Check {
        fn visit_this_expression(&mut self, _: &oxc_ast::ast::ThisExpression) {
            self.bad = true;
        }
        fn visit_assignment_expression(&mut self, _: &oxc_ast::ast::AssignmentExpression<'a>) {
            self.bad = true;
        }
        fn visit_update_expression(&mut self, _: &oxc_ast::ast::UpdateExpression<'a>) {
            self.bad = true;
        }
        fn visit_unary_expression(&mut self, it: &oxc_ast::ast::UnaryExpression<'a>) {
            if it.operator == UnaryOperator::Delete {
                self.bad = true;
            } else {
                oxc_ast_visit::walk::walk_unary_expression(self, it);
            }
        }
        fn visit_function(&mut self, _: &oxc_ast::ast::Function<'a>, _: oxc_semantic::ScopeFlags) {
            self.bad = true;
        }
        fn visit_arrow_function_expression(
            &mut self,
            _: &oxc_ast::ast::ArrowFunctionExpression<'a>,
        ) {
            self.bad = true;
        }
    }
    let mut c = Check { bad: false };
    oxc_ast_visit::Visit::visit_expression(&mut c, e);
    c.bad
}

fn is_plain_data_ctor_stmt(stmt: &Statement<'_>) -> bool {
    match stmt {
        Statement::IfStatement(i) if i.alternate.is_none() => {
            if expr_mentions_this_or_mutates(&i.test) || expr_has_side_effect(&i.test) {
                return false;
            }
            let throw_stmt = match &i.consequent {
                Statement::ThrowStatement(t) => Some(t),
                Statement::BlockStatement(b) => match b.body.as_slice() {
                    [Statement::ThrowStatement(t)] => Some(t),
                    _ => None,
                },
                _ => None,
            };
            throw_stmt.is_some_and(|t| !expr_mentions_this_or_mutates(&t.argument))
        }
        Statement::ExpressionStatement(es) => {
            let Expression::AssignmentExpression(a) = strip_parens(&es.expression) else {
                return false;
            };
            if a.operator != AssignmentOperator::Assign {
                return false;
            }
            let AssignmentTarget::StaticMemberExpression(m) = &a.left else {
                return false;
            };
            if !matches!(strip_parens(&m.object), Expression::ThisExpression(_)) {
                return false;
            }
            let prop = m.property.name.as_str();
            !matches!(prop, "__proto__" | "prototype" | "constructor")
                && !expr_mentions_this_or_mutates(&a.right)
        }
        _ => false,
    }
}
