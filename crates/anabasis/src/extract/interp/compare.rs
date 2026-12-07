//! Operators, comparisons, time and decimal arithmetic, and branch conditions.

use std::rc::Rc;

use oxc_ast::ast::{Argument, BinaryOperator, CallExpression, Expression};
use oxc_span::Span;

use super::super::ops::{self, ICond, IVal, Name};
use super::super::value::{TPart, TimeLin, Value};
use super::super::{BindId, BindKind, Extractor};
use crate::ir::CmpOp;

impl<'p, 'a> Extractor<'p, 'a> {
    pub(super) fn binary(
        &self,
        op: BinaryOperator,
        left: &Value<'a>,
        right: &Value<'a>,
    ) -> Value<'a> {
        use BinaryOperator as B;
        let equality = match op {
            B::StrictEquality => Some((true, false)),
            B::Equality => Some((false, false)),
            B::StrictInequality => Some((true, true)),
            B::Inequality => Some((false, true)),
            _ => None,
        };
        if let Some((strict, negated)) = equality
            && let Some(equal) = super::lookup::const_equal(left, right, strict)
        {
            return Value::Bool(equal != negated);
        }
        match op {
            // `<` and `===` on a Decimal.js object compare its text or its
            // reference, not its number: nothing the model can say.
            B::StrictEquality
            | B::Equality
            | B::StrictInequality
            | B::Inequality
            | B::GreaterThan
            | B::GreaterEqualThan
            | B::LessThan
            | B::LessEqualThan
                if self.has_summary_arg(left) || self.has_summary_arg(right) =>
            {
                Value::SummaryArg
            }
            B::StrictEquality
            | B::Equality
            | B::StrictInequality
            | B::Inequality
            | B::GreaterThan
            | B::GreaterEqualThan
            | B::LessThan
            | B::LessEqualThan
                if self.is_decimal(left) || self.is_decimal(right) =>
            {
                Value::Cond(ICond::Opaque)
            }
            B::StrictEquality => Value::Cond(self.equality(left, right, true)),
            B::Equality => Value::Cond(self.equality(left, right, false)),
            B::StrictInequality => Value::Cond(self.equality(left, right, true).not()),
            B::Inequality => Value::Cond(self.equality(left, right, false).not()),
            B::GreaterThan | B::GreaterEqualThan | B::LessThan | B::LessEqualThan => {
                match count_comparison(op, left, right) {
                    ICond::Opaque => {
                        let op = match op {
                            B::GreaterThan => CmpOp::Gt,
                            B::GreaterEqualThan => CmpOp::Ge,
                            B::LessThan => CmpOp::Lt,
                            _ => CmpOp::Le,
                        };
                        Value::Cond(self.num_cmp(left, op, right))
                    }
                    cond => Value::Cond(cond),
                }
            }
            B::Addition => match (left, right) {
                (Value::Num(a), Value::Num(b)) => Value::Num(a + b),
                (Value::Str(a), Value::Str(b)) => Value::Str(format!("{a}{b}")),
                (Value::Str(_) | Value::Template(_), _)
                | (_, Value::Str(_) | Value::Template(_)) => Value::Template(Rc::new(vec![
                    TPart::Value(left.clone()),
                    TPart::Value(right.clone()),
                ]))
                .flatten_template(),
                _ if self.has_summary_arg(left) || self.has_summary_arg(right) => Value::SummaryArg,
                _ => Value::Unknown,
            },
            B::Multiplication => match (left, right) {
                (Value::Num(a), Value::Num(b)) => Value::Num(a * b),
                _ if self.has_summary_arg(left) || self.has_summary_arg(right) => Value::SummaryArg,
                _ => Value::Unknown,
            },
            _ if self.has_summary_arg(left) || self.has_summary_arg(right) => Value::SummaryArg,
            _ => Value::Unknown,
        }
    }
    /// `left op right` where one side is a time: `+` and `-` stay times, and a
    /// comparison of the clock with a time field of a read (`Date.now() <
    /// job.leasedAt.getTime() + LEASE_MS`, in any arrangement) is a wait. A
    /// comparison of times the model does not follow is opaque and not
    /// covered.
    pub(super) fn time_binary(
        &mut self,
        op: BinaryOperator,
        left: &Value<'a>,
        right: &Value<'a>,
        span: Span,
    ) -> Value<'a> {
        use BinaryOperator as B;
        let lin = |v: &Value<'a>| match v {
            Value::Time(t) => (**t).clone(),
            Value::Num(n) if n.fract() == 0.0 && n.abs() < 1e15 => TimeLin::constant(*n as i64),
            _ => TimeLin::lost(),
        };
        let (l, r) = (lin(left), lin(right));
        let op = match op {
            B::Addition => return Value::Time(Rc::new(l.plus(&r, 1))),
            B::Subtraction => return Value::Time(Rc::new(l.plus(&r, -1))),
            B::GreaterThan => CmpOp::Gt,
            B::GreaterEqualThan => CmpOp::Ge,
            B::LessThan => CmpOp::Lt,
            B::LessEqualThan => CmpOp::Le,
            // Whether a time field holds an instant at all: not tracked.
            B::StrictEquality | B::Equality | B::StrictInequality | B::Inequality
                if matches!(left, Value::Null | Value::Undefined)
                    || matches!(right, Value::Null | Value::Undefined) =>
            {
                return Value::Cond(ICond::Opaque);
            }
            B::StrictEquality | B::Equality | B::StrictInequality | B::Inequality => {
                return self.time_opaque(span, "compares times for equality");
            }
            _ => return Value::Time(Rc::new(TimeLin::lost())),
        };
        // `l op r` is `d op 0`, with d = l - r.
        let mut d = l.plus(&r, -1);
        let mut op = op;
        if d.lost {
            return self.time_opaque(
                span,
                "computes a time in a way the extractor does not follow",
            );
        }
        if d.nan {
            return self.time_opaque(
                span,
                "reads a time field that may hold no instant through `?.` with no `?? 0` (NaN, every comparison false)",
            );
        }
        if d.now == -1 {
            d = TimeLin::constant(0).plus(&d, -1);
            op = op.flipped();
        }
        let stamp = match (&d.stamp, d.now) {
            (Some((name, -1)), 1) => name.clone(),
            _ => {
                return self.time_opaque(
                    span,
                    "compares times other than the clock against one time field of a read",
                );
            }
        };
        if d.epoch != Some(self.clock) {
            return self.time_opaque(
                span,
                "reads the clock before a database statement that runs before this comparison",
            );
        }
        let tracked = match &stamp.root {
            ops::Root::Bind(b) => self.binds[*b].entity.is_some_and(
                |e| matches!(stamp.path.as_slice(), [f] if self.ents[e].times.contains(f)),
            ),
            ops::Root::Param(_) => false,
        };
        if !tracked || self.dirty.contains(&stamp) || self.changed(&stamp) {
            return self.time_opaque(
                span,
                "compares the clock with a time that is not a lease's field of a read",
            );
        }
        // now - stamp + k op 0: now - stamp op -k.
        let c = -d.k;
        let elapsed = |ms: i64| ICond::Elapsed {
            stamp: stamp.clone(),
            ms,
        };
        Value::Cond(match op {
            CmpOp::Ge => elapsed(c),
            CmpOp::Gt => elapsed(c + 1),
            CmpOp::Lt => elapsed(c).not(),
            CmpOp::Le => elapsed(c + 1).not(),
            CmpOp::Eq | CmpOp::Ne => unreachable!("equality returned above"),
        })
    }
    fn time_opaque(&mut self, span: Span, why: &str) -> Value<'a> {
        self.uncover(
            span,
            format!("{why}: the model does not follow it, and takes both branches"),
        );
        Value::Cond(ICond::Opaque)
    }
    /// `a === b` as a condition.
    /// A read returns `null` for a missing row, so `=== undefined` never holds.
    pub(crate) fn equality(&self, left: &Value<'a>, right: &Value<'a>, strict: bool) -> ICond {
        // Two Decimal.js objects are equal only when they are the same object.
        if self.is_decimal(left) || self.is_decimal(right) {
            return ICond::Opaque;
        }
        if let Some(cond) = self.outcome_test(left, right, strict) {
            return cond;
        }
        match (left, right) {
            (Value::Status(bind), Value::Str(s)) | (Value::Str(s), Value::Status(bind)) => {
                ICond::Status {
                    bind: *bind,
                    negated: false,
                    states: self.valid_states(*bind, std::slice::from_ref(s)),
                }
            }
            (Value::Count(bind), Value::Num(n)) | (Value::Num(n), Value::Count(bind))
                if *n == 0.0 =>
            {
                ICond::Matched(*bind).not()
            }
            (Value::Tally { list, states }, Value::Num(n))
            | (Value::Num(n), Value::Tally { list, states })
                if *n == 0.0 =>
            {
                some_of(*list, states).not()
            }
            (Value::Row(r), Value::Null) | (Value::Null, Value::Row(r)) => {
                ICond::Matched(r.bind).not()
            }
            (Value::Row(r), Value::Undefined) | (Value::Undefined, Value::Row(r)) if !strict => {
                ICond::Matched(r.bind).not()
            }
            _ => self.num_cmp(left, CmpOp::Eq, right),
        }
    }
    /// `answer === 'PAID'`, `event.status !== undefined`: a test of what a
    /// provider said, either way round.
    fn outcome_test(&self, left: &Value<'a>, right: &Value<'a>, strict: bool) -> Option<ICond> {
        let word = |v: &Value<'a>| match v {
            Value::Name(n) if self.callback_outcome.as_ref() == Some(n) => Some(n.clone()),
            Value::Name(n)
                if n.path.is_empty()
                    && matches!(n.root, ops::Root::Bind(b) if self.binds[b].kind == BindKind::Answer) =>
            {
                Some(n.clone())
            }
            _ => None,
        };
        let (name, other) = match (word(left), word(right)) {
            (Some(n), None) => (n, right),
            (None, Some(n)) => (n, left),
            _ => return None,
        };
        let outcomes = match other {
            Value::Str(s) => vec![Some(s.clone())],
            Value::Undefined if strict => vec![None],
            // `== null` and `== undefined` both hold for no answer.
            Value::Undefined | Value::Null if !strict => vec![None],
            _ => return None,
        };
        Some(ICond::Outcome {
            value: name,
            negated: false,
            outcomes,
        })
    }
    /// `left op right` on integers, when the project tracks numeric fields
    /// and both sides are integers the IR can name (not two literals).
    pub(crate) fn num_cmp(&self, left: &Value<'a>, op: CmpOp, right: &Value<'a>) -> ICond {
        // A tracked enum field of a read against one of its values.
        if matches!(op, CmpOp::Eq | CmpOp::Ne) {
            for (field, label) in [(left, right), (right, left)] {
                if let (Some(IVal::Name(n)), Value::Str(s)) = (self.num_val(field), label)
                    && let Some(values) = self.enum_field_of(&n)
                {
                    return if values.contains(s) && !self.is_other_label_of(&n, s) {
                        ICond::Cmp {
                            left: IVal::Name(n),
                            op,
                            right: IVal::Label(s.clone()),
                        }
                    } else {
                        ICond::Opaque
                    };
                }
            }
        }
        // Equality is kept only against a literal or a tracked field: two
        // inputs compared for equality are as often strings as numbers.
        let anchored = |v: &IVal| match v {
            // A sum is a number, never a string.
            IVal::Int(_) | IVal::Dec(_) | IVal::Plus(_) | IVal::Minus(_) | IVal::Label(_) => true,
            IVal::Name(n) => matches!(n.root, ops::Root::Bind(b) if self.binds[b].entity.is_some()),
            IVal::Unknown | IVal::Now | IVal::Null => false,
        };
        match (self.num_val(left), self.num_val(right)) {
            // An enum field is compared only with its own values (above).
            (Some(IVal::Name(n)), _) | (_, Some(IVal::Name(n)))
                if self.enum_field_of(&n).is_some() =>
            {
                ICond::Opaque
            }
            (Some(l), Some(r))
                if !matches!(
                    (&l, &r),
                    (IVal::Int(_) | IVal::Dec(_), IVal::Int(_) | IVal::Dec(_))
                ) && (!matches!(op, CmpOp::Eq | CmpOp::Ne) || anchored(&l) || anchored(&r)) =>
            {
                ICond::Cmp {
                    left: l,
                    op,
                    right: r,
                }
            }
            _ => ICond::Opaque,
        }
    }
    /// The values of the tracked enum field a name is, when it is one: a
    /// field of a read of an entity.
    pub(crate) fn enum_field_of(&self, name: &Name) -> Option<&Vec<String>> {
        let ops::Root::Bind(b) = name.root else {
            return None;
        };
        let e = self.binds[b].entity?;
        match name.path.as_slice() {
            [field] => self.ents[e].enums.get(field),
            _ => None,
        }
    }
    fn is_other_label_of(&self, name: &Name, s: &str) -> bool {
        let ops::Root::Bind(b) = name.root else {
            return false;
        };
        let Some(e) = self.binds[b].entity else {
            return false;
        };
        match name.path.as_slice() {
            [field] => self.ents[e].other_labels.get(field).map(String::as_str) == Some(s),
            _ => false,
        }
    }
    /// The integer a value is, as the IR can name it: a literal, an input
    /// (or a field of an element of a list the IR does not track), or a
    /// tracked numeric field of a read. `None` for anything else.
    pub(crate) fn num_val(&self, v: &Value<'a>) -> Option<IVal> {
        if !self.track_nums {
            return None;
        }
        match v {
            Value::Num(n) if n.fract() == 0.0 && n.abs() < 1e15 => Some(IVal::Int(*n as i64)),
            // `10.5`, as JavaScript prints it: what Decimal.js makes of it.
            Value::Num(n) => match crate::ir::parse_decimal(&format!("{n}")) {
                Some(crate::ir::Val::Dec { dec }) => Some(IVal::Dec(dec)),
                _ => None,
            },
            Value::Number(v) => Some(v.clone()),
            // A Decimal made from a decimal string or a number is that number.
            Value::Decimal(inner) => match &**inner {
                Value::Str(s) => match crate::ir::parse_decimal(s) {
                    Some(crate::ir::Val::Int(n)) => Some(IVal::Int(n)),
                    Some(crate::ir::Val::Dec { dec }) => Some(IVal::Dec(dec)),
                    _ => None,
                },
                other => self.num_val(other),
            },
            // A field of an input handed to code the extractor cannot follow
            // may be an object it changed in place (a `Decimal`, a `Date`):
            // it still names its row, but not a number.
            Value::Name(name)
                if (!self.primitive_names.contains(name) && self.dirty.contains(name))
                    || self.changed(name) =>
            {
                None
            }
            Value::Name(name) => match &name.root {
                ops::Root::Param(_) => Some(IVal::Name(name.clone())),
                // The number a `count` or `aggregate` returned.
                ops::Root::Bind(b)
                    if self.binds[*b].kind == BindKind::Aggregate && name.path.is_empty() =>
                {
                    Some(IVal::Name(name.clone()))
                }
                ops::Root::Bind(b) => match self.binds[*b].entity {
                    Some(e) => match name.path.as_slice() {
                        [field] if self.ents[e].nums.contains(field) => {
                            Some(IVal::Name(name.clone()))
                        }
                        _ => None,
                    },
                    None if self.binds[*b].kind == BindKind::Element => {
                        Some(IVal::Name(name.clone()))
                    }
                    None => None,
                },
            },
            _ => None,
        }
    }
    /// A Decimal.js value made from `x` (the data-access library's Decimal
    /// class): the value `x`, with Decimal.js methods.
    pub(crate) fn decimal_of(&mut self, args: &'a [Argument<'a>]) -> Value<'a> {
        let args = self.eval_args(args);
        match args.into_iter().next() {
            Some(v @ (Value::Num(_) | Value::Str(_) | Value::Name(_) | Value::Number(_))) => {
                Value::Decimal(Rc::new(v))
            }
            Some(Value::Decimal(inner)) => Value::Decimal(inner),
            _ => Value::Unknown,
        }
    }
    /// A Decimal.js object: one made in the code, or a tracked `Decimal`
    /// field of a read.
    fn is_decimal(&self, v: &Value<'a>) -> bool {
        matches!(v, Value::Decimal(_)) || self.is_decimal_field(v)
    }
    /// A tracked `Decimal` field of a read (`wallet.balance`): a Decimal.js
    /// value.
    pub(super) fn is_decimal_field(&self, v: &Value<'a>) -> bool {
        let Value::Name(name) = v else { return false };
        let ops::Root::Bind(b) = name.root else {
            return false;
        };
        match (self.binds[b].entity, name.path.as_slice()) {
            (Some(e), [field]) => self.ents[e].decimals.contains(field),
            _ => false,
        }
    }
    /// A method of a Decimal.js value: the comparisons are tests on the
    /// number; anything else (`.plus`, `.mul`, `.toFixed`) is a value the
    /// extractor does not follow.
    pub(super) fn decimal_method(
        &mut self,
        call: &'a CallExpression<'a>,
        number: Value<'a>,
        object_expr: &'a Expression<'a>,
        prop: &str,
    ) -> Value<'a> {
        // With no decimal field tracked, the models have no NaN, which a
        // Decimal.js test may meet (`isFinite`, or `gt` and `lte` both
        // false): such a test says nothing they can hold.
        let is_test = matches!(
            prop,
            "gt" | "greaterThan"
                | "gte"
                | "greaterThanOrEqualTo"
                | "lt"
                | "lessThan"
                | "lte"
                | "lessThanOrEqualTo"
                | "eq"
                | "equals"
                | "isZero"
                | "isFinite"
                | "isNaN"
        );
        if is_test && self.ents.iter().all(|e| e.decimals.is_empty()) {
            self.eval_args(&call.arguments);
            return Value::Cond(ICond::Opaque);
        }
        let op = match prop {
            "gt" | "greaterThan" => Some(CmpOp::Gt),
            "gte" | "greaterThanOrEqualTo" => Some(CmpOp::Ge),
            "lt" | "lessThan" => Some(CmpOp::Lt),
            "lte" | "lessThanOrEqualTo" => Some(CmpOp::Le),
            "eq" | "equals" => Some(CmpOp::Eq),
            // `isNegative` and `isPositive` stay opaque: Decimal.js says
            // `-0` is negative, and the model has one zero.
            "plus" | "add" | "minus" | "sub" | "negated" | "neg" => {
                let args = self.eval_args(&call.arguments);
                let decimal = |v: &Value<'a>| match v {
                    Value::Str(_) | Value::Num(_) | Value::Name(_) => {
                        Value::Decimal(Rc::new(v.clone()))
                    }
                    other => other.clone(),
                };
                let a = self.num_val(&Value::Decimal(Rc::new(number.clone())));
                let b = match (prop, args.as_slice()) {
                    ("negated" | "neg", []) => Some(IVal::Int(0)),
                    (_, [arg]) => self.num_val(&decimal(arg)),
                    _ => None,
                };
                return match (a, b) {
                    (Some(a), Some(b)) if a != IVal::Unknown && b != IVal::Unknown => {
                        let sum = match prop {
                            "plus" | "add" => IVal::Plus(Box::new([a, b])),
                            "minus" | "sub" => IVal::Minus(Box::new([a, b])),
                            _ => IVal::Minus(Box::new([b, a])),
                        };
                        Value::Decimal(Rc::new(Value::Number(sum)))
                    }
                    _ => Value::Unknown,
                };
            }
            // Only NaN is not equal to itself (`isFinite` also rules out
            // the infinities, which a column cannot hold).
            "isFinite" | "isNaN" => {
                self.eval_args(&call.arguments);
                let Some(v) = self.num_val(&Value::Decimal(Rc::new(number))) else {
                    return Value::Cond(ICond::Opaque);
                };
                let finite = ICond::Cmp {
                    left: v.clone(),
                    op: CmpOp::Eq,
                    right: v,
                };
                return Value::Cond(if prop == "isNaN" {
                    finite.not()
                } else {
                    finite
                });
            }
            "isZero" => {
                self.eval_args(&call.arguments);
                return Value::Cond(self.num_cmp(&number, CmpOp::Eq, &Value::Num(0.0)));
            }
            "toFixed" if !self.writes.writes_builtin("toFixed") => {
                let args = self.eval_args(&call.arguments);
                if !args.iter().any(|a| self.value_reaches_db_in_ctx(a))
                    && matches!(
                        args.as_slice(),
                        [Value::Num(n)] if n.fract() == 0.0 && *n >= 2.0 && *n <= 20.0
                    )
                    && self
                        .num_val(&Value::Decimal(Rc::new(number.clone())))
                        .is_some()
                {
                    return Value::Decimal(Rc::new(number));
                }
                return Value::Unknown;
            }
            "toString" if call.arguments.is_empty() && !self.writes.writes_builtin("toString") => {
                if self
                    .num_val(&Value::Decimal(Rc::new(number.clone())))
                    .is_some()
                {
                    return Value::Decimal(Rc::new(number));
                }
                return Value::Unknown;
            }
            _ => None,
        };
        let Some(op) = op else {
            self.receiver_handed_out(&number, prop);
            return self.unknown_call_with_recv(call, Some((object_expr, prop)), Some(&number));
        };
        let args = self.eval_args(&call.arguments);
        match args.as_slice() {
            [arg] => {
                // An argument is a Decimal, a decimal string or a number.
                let arg = match arg {
                    Value::Str(_) => Value::Decimal(Rc::new(arg.clone())),
                    other => other.clone(),
                };
                Value::Cond(self.num_cmp(&number, op, &arg))
            }
            _ => Value::Cond(ICond::Opaque),
        }
    }
    pub(super) fn valid_states(&self, bind: usize, states: &[String]) -> Vec<String> {
        let Some(entity) = self.binds[bind].entity else {
            return Vec::new();
        };
        states
            .iter()
            .filter(|s| self.ents[entity].states.contains(s))
            .cloned()
            .collect()
    }
    /// What a value means as a branch condition.
    pub(crate) fn to_cond(&self, v: &Value<'a>) -> ICond {
        match v {
            Value::Cond(c) => c.clone(),
            Value::Guarded { cond, .. } => cond.clone(),
            Value::Row(r) => ICond::Matched(r.bind),
            Value::Count(bind) => ICond::Matched(*bind),
            Value::Tally { list, states } => some_of(*list, states),
            _ => ICond::Opaque,
        }
    }
}

impl<'a> Value<'a> {
    /// Merges adjacent text in a template; a template of only text is a string.
    fn flatten_template(self) -> Value<'a> {
        let Value::Template(parts) = self else {
            return self;
        };
        let mut out: Vec<TPart<'a>> = Vec::new();
        for part in parts.iter() {
            let pieces: Vec<TPart<'a>> = match part {
                TPart::Value(Value::Str(s)) => vec![TPart::Text(s.clone())],
                TPart::Value(Value::Num(n)) => vec![TPart::Text(n.to_string())],
                TPart::Value(Value::Template(inner)) => inner.iter().cloned().collect(),
                other => vec![other.clone()],
            };
            for piece in pieces {
                match (out.last_mut(), piece) {
                    (Some(TPart::Text(prev)), TPart::Text(next)) => prev.push_str(&next),
                    (_, piece) => out.push(piece),
                }
            }
        }
        if let [TPart::Text(s)] = out.as_slice() {
            return Value::Str(s.clone());
        }
        Value::Template(Rc::new(out))
    }
}

fn count_comparison<'a>(op: BinaryOperator, left: &Value<'a>, right: &Value<'a>) -> ICond {
    use BinaryOperator as B;
    // Normalize to `count <op> n`.
    // What "at least one" is for the counted value: a write matched, or
    // some listed row has one of the statuses.
    let some = |v: &Value<'a>| match v {
        Value::Count(b) => Some(ICond::Matched(*b)),
        Value::Tally { list, states } => Some(some_of(*list, states)),
        _ => None,
    };
    let (some, op, n) = match (left, right) {
        (counted, Value::Num(n)) if some(counted).is_some() => {
            (some(counted).expect("checked"), op, *n)
        }
        (Value::Num(n), counted) if some(counted).is_some() => {
            let flipped = match op {
                B::GreaterThan => B::LessThan,
                B::GreaterEqualThan => B::LessEqualThan,
                B::LessThan => B::GreaterThan,
                B::LessEqualThan => B::GreaterEqualThan,
                other => other,
            };
            (some(counted).expect("checked"), flipped, *n)
        }
        _ => return ICond::Opaque,
    };
    match (op, n) {
        (B::GreaterThan, 0.0) | (B::GreaterEqualThan, 1.0) => some,
        (B::LessThan, 1.0) | (B::LessEqualThan, 0.0) => some.not(),
        _ => ICond::Opaque,
    }
}

/// "Some listed row has its status in `states`"; opaque for a predicate the
/// extractor could not read.
fn some_of(list: BindId, states: &Option<Vec<String>>) -> ICond {
    match states {
        Some(states) => ICond::Some {
            list,
            states: states.clone(),
        },
        None => ICond::Opaque,
    }
}

/// The statuses for which a predicate over one row holds, when it tests
/// nothing but that row's status.
pub(super) fn predicate_states(
    cond: &ICond,
    element: BindId,
    all: &[String],
) -> Option<Vec<String>> {
    let not = |s: Vec<String>| all.iter().filter(|x| !s.contains(x)).cloned().collect();
    match cond {
        ICond::Status {
            bind,
            negated,
            states,
        } if *bind == element => {
            let states: Vec<String> = all.iter().filter(|x| states.contains(x)).cloned().collect();
            Some(if *negated { not(states) } else { states })
        }
        ICond::Not(c) => predicate_states(c, element, all).map(not),
        ICond::And(cs) => cs.iter().try_fold(all.to_vec(), |acc, c| {
            let s = predicate_states(c, element, all)?;
            Some(acc.into_iter().filter(|x| s.contains(x)).collect())
        }),
        ICond::Or(cs) => cs.iter().try_fold(Vec::new(), |mut acc: Vec<String>, c| {
            for x in predicate_states(c, element, all)? {
                if !acc.contains(&x) {
                    acc.push(x);
                }
            }
            Some(acc)
        }),
        _ => None,
    }
}
