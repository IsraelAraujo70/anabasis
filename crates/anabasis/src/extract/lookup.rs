//! Constant lookup tables (#44): `OUTCOME_STATUS[outcome]`,
//! `NEXT_STEPS[step.type]`.
//!
//! A module-level object whose values are plain data (strings, numbers,
//! booleans, arrays and objects of them) is a table. Indexed by a literal it
//! folds to that key's value, as any object does. Indexed by a value the IR
//! does not hold (an input, a field of a read), the run is split on the key:
//! the rest of the block runs once per key of the table, under an opaque
//! `if`, with every lookup by that same key folded to the chosen key's value.
//! So two lookups by the same key, and a later test of what they returned,
//! stay tied to each other instead of each being "any value".
//!
//! A table may also map keys to code (#66): strategy objects, functions,
//! instances. In each branch the lookup is that key's strategy, so a call
//! on it runs that one, and the strategies are alternatives of the IR.
//!
//! A TypeScript type is no promise at run time: unless the database
//! guarantees the key (a required enum field of a read, or a status, whose
//! every value the table has), one more branch is the key missing from the
//! table, where every lookup by it is `undefined`.
//!
//! A `case` or a `===` on a string narrows an input (#123): in the branch
//! where the test holds, the same path in the code (`body.status`) is that
//! string, so a lookup by it is that key's value and a write of it writes
//! that status. The narrowing holds for that path as written, in that
//! function and outside any loop entered since, until the first thing that
//! may run code (a call, `new`, `await`, an assignment, the end of a
//! statement), and only while the path still evaluates to the input it was
//! tested as: not for a copy with a default, an optional chain on a row, or
//! a property something may write or a getter defines. In practice: the
//! arguments of the branch's first call, as in `case X: return
//! this.move(id, body.status)`.

use std::collections::HashMap;
use std::rc::Rc;

use oxc_ast::ast::{
    ArrayExpressionElement, ArrowFunctionBody, BinaryOperator, CallExpression,
    ComputedMemberExpression, Expression, ObjectPropertyKind, Statement,
};
use oxc_semantic::SymbolId;

use super::interp::strip_parens;
use super::ops::{BindId, ICond, IOp, Name, Root};
use super::value::{FuncKind, Value};
use super::{Extractor, Frame};

/// What a run is split on: the key's value.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) enum ChoiceKey {
    Name(Name),
    Status(BindId),
}

/// Which key the current branch took.
#[derive(Debug, Clone)]
pub(crate) enum Choice {
    Key(String),
    /// None of these keys.
    Miss(Rc<Vec<String>>),
}

/// Splits are nested at most this deep, on tables of at most this many keys;
/// past that a lookup by an unknown key is an unknown value, as before.
const MAX_DEPTH: u32 = 3;
const MAX_KEYS: usize = 16;
/// `for ... of` over a constant array is unrolled up to this length.
pub(crate) const MAX_UNROLL: usize = 16;

#[derive(Default)]
pub(crate) struct Choices {
    pub chosen: HashMap<ChoiceKey, Choice>,
    /// Input-parameter `ChoiceKey::Name` entries whose value is folded directly
    /// to `Value::Str(k)` on the matching split branch while not dirtied and at
    /// the split's loop depth.
    pub chosen_fold: HashMap<ChoiceKey, (String, u32)>,
    pub depth: u32,
    /// The paths the enclosing tests narrowed, innermost last.
    pub narrowed: Vec<Narrowing>,
    /// Counts what may run code (a call, `new`, `await`, an assignment,
    /// the end of a statement): a narrowing holds only until the next one.
    pub epoch: u64,
}

/// `root.a.b` (a binding and static properties) is the string `is` in the
/// frame `frame`, at loop depth `loops`, while it evaluates to `name` and
/// nothing has run since the branch began (`epoch`).
#[derive(Debug, Clone)]
pub(crate) struct Narrowing {
    symbol: SymbolId,
    path: Vec<String>,
    name: Name,
    frame: usize,
    loops: u32,
    epoch: u64,
    is: String,
}

/// A split the statement asks for: the key, the table's keys, and whether
/// the key may miss the table.
struct Split {
    at: oxc_span::Span,
    key: ChoiceKey,
    keys: Vec<String>,
    miss: bool,
}

impl<'p, 'a> Extractor<'p, 'a> {
    /// Runs `stmts` (the rest of a block, from the statement that looks up a
    /// table) split on the first lookup by an unknown key. Returns false,
    /// having run nothing, when there is none.
    pub(crate) fn exec_split(&mut self, stmts: &'a [Statement<'a>]) -> bool {
        if self.choices.depth >= MAX_DEPTH {
            return false;
        }
        let Some(first) = stmts.first() else {
            return false;
        };
        let mut lookups = Vec::new();
        self.stmt_lookups(first, &mut lookups);
        let split = lookups
            .into_iter()
            .find_map(|c| self.split_of(c))
            .or_else(|| self.stmt_call_split(first));
        let Some(split) = split else {
            return false;
        };
        let mut alternatives: Vec<Choice> = split.keys.iter().cloned().map(Choice::Key).collect();
        if split.miss {
            alternatives.push(Choice::Miss(Rc::new(split.keys.clone())));
        }
        self.choices.depth += 1;
        // Each branch starts from the same locals; a binding that outlives
        // the block (`var`) ends as any of the values the branches left.
        let before = self.frame().locals.clone();
        let before_dirty = self.dirty.clone();
        let before_db_props = self.process_db.written_props.clone();
        let before_db_any = self.process_db.written_any_prop;
        let before_non_db_props = self.process_db.non_db_written_props.clone();
        let before_non_db_any = self.process_db.non_db_written_any_prop;
        let before_epoch = self.process_db.written_epoch;
        let clock = self.clock;
        let mut latest = clock;
        let mut merged_dirty = before_dirty.clone();
        let mut merged_db_props = before_db_props.clone();
        let mut merged_db_any = before_db_any;
        let mut merged_non_db_props = before_non_db_props.clone();
        let mut merged_non_db_any = before_non_db_any;
        let mut max_epoch = before_epoch;
        let mut after: Vec<HashMap<oxc_semantic::SymbolId, Value<'a>>> = Vec::new();
        let branches: Vec<Vec<IOp>> = alternatives
            .into_iter()
            .map(|choice| {
                // The branches are alternatives: each starts from the same
                // locals, dirty/write state, and clock.
                self.frame_mut().locals = before.clone();
                self.dirty = before_dirty.clone();
                self.process_db.written_props = before_db_props.clone();
                self.process_db.written_any_prop = before_db_any;
                self.process_db.non_db_written_props = before_non_db_props.clone();
                self.process_db.non_db_written_any_prop = before_non_db_any;
                self.process_db.written_epoch = before_epoch;
                self.clock = clock;
                let fold_inserted = if let (ChoiceKey::Name(n), Choice::Key(k)) =
                    (&split.key, &choice)
                    && matches!(n.root, Root::Param(_))
                    && !self.dirty.contains(n)
                    && !self.changed(n)
                {
                    self.choices
                        .chosen_fold
                        .insert(split.key.clone(), (k.clone(), self.loops));
                    true
                } else {
                    false
                };
                self.choices.chosen.insert(split.key.clone(), choice);
                let ops = self.capture(|x| x.exec_seq(stmts));
                self.choices.chosen.remove(&split.key);
                if fold_inserted {
                    self.choices.chosen_fold.remove(&split.key);
                }
                after.push(self.frame().locals.clone());
                merged_dirty.extend(self.dirty.iter().cloned());
                merged_db_props.extend(self.process_db.written_props.iter().cloned());
                merged_db_any |= self.process_db.written_any_prop;
                merged_non_db_props.extend(self.process_db.non_db_written_props.iter().cloned());
                merged_non_db_any |= self.process_db.non_db_written_any_prop;
                max_epoch = max_epoch.max(self.process_db.written_epoch);
                latest = latest.max(self.clock);
                ops
            })
            .collect();
        self.dirty = merged_dirty;
        self.process_db.written_props = merged_db_props;
        self.process_db.written_any_prop = merged_db_any;
        self.process_db.non_db_written_props = merged_non_db_props;
        self.process_db.non_db_written_any_prop = merged_non_db_any;
        self.process_db.written_epoch = max_epoch;
        let mut merged = after.pop().unwrap_or_default();
        for locals in after {
            let symbols: Vec<_> = merged.keys().chain(locals.keys()).copied().collect();
            for symbol in symbols {
                let a = merged.get(&symbol).cloned().unwrap_or(Value::Undefined);
                let b = locals.get(&symbol).cloned().unwrap_or(Value::Undefined);
                let v = self.merge(a, b);
                merged.insert(symbol, v);
            }
        }
        self.frame_mut().locals = merged;
        self.clock = latest;
        self.choices.depth -= 1;
        if branches.iter().all(Vec::is_empty) {
            return true;
        }
        let site = self.site(split.at);
        let mut chain = branches;
        let mut rest = chain.pop().unwrap_or_default();
        while let Some(then) = chain.pop() {
            rest = vec![IOp::If {
                cond: ICond::Opaque,
                site: site.clone(),
                then,
                otherwise: rest,
            }];
        }
        self.block.extend(rest);
        true
    }

    /// If `v` is an un-mutated input `Name` whose run was split on a table key,
    /// fold it to that chosen string literal on the matching split branch.
    pub(crate) fn chosen_str(&self, v: Value<'a>) -> Value<'a> {
        if self.choices.chosen_fold.is_empty() {
            return v;
        }
        if let Value::Name(ref n) = v
            && matches!(n.root, Root::Param(_))
            && !self.dirty.contains(n)
            && !self.changed(n)
            && let Some((k, loops)) = self.choices.chosen_fold.get(&ChoiceKey::Name(n.clone()))
            && self.loops == *loops
        {
            return Value::Str(k.clone());
        }
        v
    }

    /// The value of `table[key]` under the current choices, when `key` is a
    /// value the run was split on.
    pub(crate) fn chosen_lookup(&self, table: &Value<'a>, key: &Value<'a>) -> Option<Value<'a>> {
        let choice = self.choices.chosen.get(&choice_key(key)?)?;
        let Value::Object(obj) = table else {
            return None;
        };
        match choice {
            Choice::Key(k) => Some(obj.get(k)),
            Choice::Miss(missed)
                if !obj.opaque && obj.props.iter().all(|(k, _)| missed.contains(k)) =>
            {
                Some(Value::Missing)
            }
            Choice::Miss(_) => None,
        }
    }

    /// What `operand === test` narrows where it holds, `operand` having
    /// evaluated to `value`: an input (a name off a parameter of the
    /// process), written as a path no code writes a property of, tested
    /// against a string.
    pub(crate) fn narrowing(
        &self,
        operand: &'a Expression<'a>,
        value: &Value<'a>,
        test: &Value<'a>,
    ) -> Option<Narrowing> {
        let (Value::Name(name), Value::Str(is)) = (value, test) else {
            return None;
        };
        if !matches!(name.root, Root::Param(_)) {
            return None;
        }
        let (symbol, path) = self.path_of(strip_parens(operand))?;
        if path
            .iter()
            .any(|p| self.writes.writes_field(p) || self.writes.accessor(p))
        {
            return None;
        }
        Some(Narrowing {
            symbol,
            path,
            name: name.clone(),
            frame: self.frames.len(),
            loops: self.loops,
            epoch: 0,
            is: is.clone(),
        })
    }

    /// What `if (test)` narrows in each branch: `x === 'A'` its consequent,
    /// `x !== 'A'` its alternate.
    pub(crate) fn test_narrowing(
        &mut self,
        test: &'a Expression<'a>,
    ) -> (Option<Narrowing>, Option<Narrowing>) {
        let Expression::BinaryExpression(b) = strip_parens(test) else {
            return (None, None);
        };
        if !pure_shape(&b.left) || !pure_shape(&b.right) {
            return (None, None);
        }
        let (left, right) = self.silently(|x| (x.eval(&b.left), x.eval(&b.right)));
        let n = self
            .narrowing(&b.left, &left, &right)
            .or_else(|| self.narrowing(&b.right, &right, &left));
        match b.operator {
            BinaryOperator::StrictEquality => (n, None),
            BinaryOperator::StrictInequality => (None, n),
            _ => (None, None),
        }
    }

    /// Runs `f` in the branch where `narrowing` holds.
    pub(crate) fn with_narrowing<T>(
        &mut self,
        narrowing: Option<Narrowing>,
        f: impl FnOnce(&mut Self) -> T,
    ) -> T {
        let Some(mut n) = narrowing else {
            return f(self);
        };
        // Nothing has run between the test and the start of its branch.
        n.epoch = self.choices.epoch;
        self.choices.narrowed.push(n);
        let out = f(self);
        self.choices.narrowed.pop();
        out
    }

    /// `v`, the value of `e`, or the string a test narrowed `e` to.
    pub(crate) fn narrowed(&self, e: &'a Expression<'a>, v: Value<'a>) -> Value<'a> {
        if self.choices.narrowed.is_empty() {
            return v;
        }
        let Value::Name(name) = &v else {
            return v;
        };
        let Some((symbol, path)) = self.path_of(e) else {
            return v;
        };
        let frame = self.frames.len();
        match self.choices.narrowed.iter().rev().find(|n| {
            n.symbol == symbol
                && n.path == path
                && n.frame == frame
                && n.loops == self.loops
                && n.epoch == self.choices.epoch
                && n.name == *name
        }) {
            Some(n) => Value::Str(n.is.clone()),
            None => v,
        }
    }

    /// Something that may run code (and change an input) has run.
    pub(crate) fn may_have_run(&mut self) {
        self.choices.epoch += 1;
    }

    /// `root.a.b`: a binding of the current file and static properties
    /// (unwrapping compile-time TypeScript casts, which have no runtime effect).
    fn path_of(&self, e: &'a Expression<'a>) -> Option<(SymbolId, Vec<String>)> {
        match strip_parens(e) {
            Expression::Identifier(id) => Some((self.symbol_of(self.file(), id)?, Vec::new())),
            Expression::StaticMemberExpression(s) if !s.optional => {
                let (symbol, mut path) = self.path_of(&s.object)?;
                path.push(s.property.name.as_str().to_owned());
                Some((symbol, path))
            }
            _ => None,
        }
    }

    /// Peeks one call level into small synchronous helper calls in `stmt` to
    /// find a table lookup `TABLE[param]` whose argument is an unsplit key, so
    /// the caller block splits on that key before entering the helper.
    fn stmt_call_split(&mut self, stmt: &'a Statement<'a>) -> Option<Split> {
        // Keep callee-peek splits shallow (avoid multiplicative nesting across
        // unrelated helper calls) and only when the return value is used.
        if self.choices.depth > 0
            || !matches!(
                stmt,
                Statement::VariableDeclaration(_)
                    | Statement::IfStatement(_)
                    | Statement::SwitchStatement(_)
                    | Statement::ReturnStatement(_)
            )
        {
            return None;
        }
        let mut calls = Vec::new();
        self.stmt_calls(stmt, &mut calls);
        calls.into_iter().find_map(|call| self.call_split_of(call))
    }

    fn call_split_of(&mut self, call: &'a CallExpression<'a>) -> Option<Split> {
        if call.arguments.len() < 2 || call.arguments.len() > 6 || !pure_shape(&call.callee) {
            return None;
        }
        let mut arg_exprs = Vec::with_capacity(call.arguments.len());
        for arg in &call.arguments {
            let e = arg.as_expression()?;
            if !pure_shape(e) {
                return None;
            }
            arg_exprs.push(e);
        }
        // Only peek into helpers that combine a splittable key with a tracked
        // row status (e.g. transition classifiers), checking arguments first
        // under `pure` mode so we never resolve callees for ordinary calls.
        let args: Vec<Value<'a>> = self.silently(|x| {
            x.pure += 1;
            let args = arg_exprs.iter().map(|e| x.eval(e)).collect();
            x.pure -= 1;
            args
        });
        if !args.iter().any(|a| matches!(a, Value::Status(_)))
            || !args.iter().any(|a| choice_key(a).is_some())
        {
            return None;
        }
        let callee = self.silently(|x| {
            x.pure += 1;
            let c = x.eval(&call.callee);
            x.pure -= 1;
            c
        });
        let Value::Func(func) = callee else {
            return None;
        };
        let (params, stmts, arrow_expr) = match func.kind {
            FuncKind::Function(f) if !f.r#async => {
                let body = f.body.as_ref()?;
                if body.statements.len() > 24 {
                    return None;
                }
                (&f.params, body.statements.as_slice(), None)
            }
            FuncKind::Arrow(a) if !a.r#async => match &a.body {
                ArrowFunctionBody::FunctionBody(body) => {
                    if body.statements.len() > 24 {
                        return None;
                    }
                    (&a.params, body.statements.as_slice(), None)
                }
                other => (&a.params, &[][..], other.as_expression()),
            },
            _ => return None,
        };
        let mut param_syms: Vec<(usize, SymbolId)> = Vec::new();
        let scoping = self.p.files[func.file].semantic.scoping();
        for (idx, param) in params.items.iter().enumerate() {
            if param.initializer.is_some() {
                continue;
            }
            let Some(id) = param.pattern.get_binding_identifier() else {
                continue;
            };
            let Some(sym) = id.symbol_id.get() else {
                continue;
            };
            if scoping.get_resolved_references(sym).any(|r| r.is_write()) {
                continue;
            }
            param_syms.push((idx, sym));
        }
        if param_syms.is_empty() {
            return None;
        }
        let exit = self.fresh_id();
        let via = self.frame().via.clone();
        self.frames.push(Frame {
            file: func.file,
            locals: HashMap::new(),
            env: func.env.clone(),
            this: func.this.clone(),
            via,
            exit,
            returns: Vec::new(),
            func: self.frame().func,
            breakables: Vec::new(),
            home: func.home,
        });
        let mut lookups = Vec::new();
        for s in stmts {
            self.stmt_lookups(s, &mut lookups);
        }
        if let Some(expr) = arrow_expr {
            self.expr_lookups(expr, &mut lookups);
        }
        if lookups.is_empty() {
            self.frames.pop();
            return None;
        }
        let found = lookups.into_iter().find_map(|c| {
            if !pure_shape(&c.object) {
                return None;
            }
            let Expression::Identifier(id) = strip_parens(&c.expression) else {
                return None;
            };
            let sym = self.symbol_of(func.file, id)?;
            let (param_idx, _) = param_syms.iter().find(|(_, s)| *s == sym)?;
            let caller_idx = param_idx.checked_sub(func.bound.len())?;
            let arg_val = args.get(caller_idx)?;
            let key = choice_key(arg_val)?;
            if self.choices.chosen.contains_key(&key) {
                return None;
            }
            let table = self.silently(|x| x.eval(&c.object));
            let Value::Object(obj) = &table else {
                return None;
            };
            if obj.opaque || obj.props.is_empty() || !obj.props.iter().all(|(_, v)| entry(v)) {
                return None;
            }
            let mut keys: Vec<String> = Vec::new();
            for (k, _) in &obj.props {
                if !keys.contains(k) {
                    keys.push(k.clone());
                }
            }
            if keys.len() > MAX_KEYS {
                return None;
            }
            let miss = !self.key_is_covered(&key, &keys);
            Some(Split {
                at: call.span,
                key,
                keys,
                miss,
            })
        });
        self.frames.pop();
        found
    }

    fn stmt_calls(&mut self, stmt: &'a Statement<'a>, out: &mut Vec<&'a CallExpression<'a>>) {
        match stmt {
            Statement::ExpressionStatement(s) => self.expr_calls(&s.expression, out),
            Statement::VariableDeclaration(d) => {
                for decl in &d.declarations {
                    if let Some(init) = &decl.init {
                        self.expr_calls(init, out);
                    }
                }
            }
            Statement::ReturnStatement(s) => {
                if let Some(e) = &s.argument {
                    self.expr_calls(e, out);
                }
            }
            Statement::IfStatement(s) => self.expr_calls(&s.test, out),
            Statement::SwitchStatement(s) => self.expr_calls(&s.discriminant, out),
            _ => {}
        }
    }

    fn expr_calls(&mut self, e: &'a Expression<'a>, out: &mut Vec<&'a CallExpression<'a>>) {
        match e {
            Expression::CallExpression(c) => {
                self.expr_calls(&c.callee, out);
                for a in &c.arguments {
                    if let Some(arg) = a.as_expression() {
                        self.expr_calls(arg, out);
                    }
                }
                out.push(c);
            }
            Expression::AwaitExpression(a) => self.expr_calls(&a.argument, out),
            Expression::ParenthesizedExpression(p) => self.expr_calls(&p.expression, out),
            Expression::TSAsExpression(t) => self.expr_calls(&t.expression, out),
            Expression::TSSatisfiesExpression(t) => self.expr_calls(&t.expression, out),
            Expression::TSNonNullExpression(t) => self.expr_calls(&t.expression, out),
            Expression::TSTypeAssertion(t) => self.expr_calls(&t.expression, out),
            Expression::TSInstantiationExpression(t) => self.expr_calls(&t.expression, out),
            Expression::StaticMemberExpression(s) => self.expr_calls(&s.object, out),
            Expression::ComputedMemberExpression(c) => {
                self.expr_calls(&c.object, out);
                self.expr_calls(&c.expression, out);
            }
            Expression::BinaryExpression(b) => {
                self.expr_calls(&b.left, out);
                self.expr_calls(&b.right, out);
            }
            Expression::LogicalExpression(l) => {
                self.expr_calls(&l.left, out);
                self.expr_calls(&l.right, out);
            }
            Expression::UnaryExpression(u) => self.expr_calls(&u.argument, out),
            Expression::AssignmentExpression(a) => self.expr_calls(&a.right, out),
            Expression::ConditionalExpression(c) => {
                self.expr_calls(&c.test, out);
                self.expr_calls(&c.consequent, out);
                self.expr_calls(&c.alternate, out);
            }
            _ => {}
        }
    }

    fn split_of(&mut self, c: &'a ComputedMemberExpression<'a>) -> Option<Split> {
        if !pure_shape(&c.object) || !pure_shape(&c.expression) {
            return None;
        }
        let (table, key) = self.silently(|x| (x.eval(&c.object), x.eval(&c.expression)));
        let key = choice_key(&key)?;
        if self.choices.chosen.contains_key(&key) {
            return None;
        }
        let Value::Object(obj) = &table else {
            return None;
        };
        if obj.opaque || obj.props.is_empty() || !obj.props.iter().all(|(_, v)| entry(v)) {
            return None;
        }
        let mut keys: Vec<String> = Vec::new();
        for (k, _) in &obj.props {
            if !keys.contains(k) {
                keys.push(k.clone());
            }
        }
        if keys.len() > MAX_KEYS {
            return None;
        }
        let miss = !self.key_is_covered(&key, &keys);
        Some(Split {
            at: c.span,
            key,
            keys,
            miss,
        })
    }

    /// Whether the database guarantees the key is one of `keys`.
    fn key_is_covered(&self, key: &ChoiceKey, keys: &[String]) -> bool {
        match key {
            // A nullable status column may hold null, which no table has.
            ChoiceKey::Status(bind) if self.whole_row(*bind) => {
                self.binds[*bind].entity.is_some_and(|e| {
                    let ent = &self.ents[e];
                    let required = ent.status_field.as_ref().is_some_and(|f| {
                        self.p.schema.models[ent.model]
                            .field(f)
                            .is_some_and(|f| !f.optional)
                    });
                    required && ent.states.iter().all(|s| keys.contains(s))
                })
            }
            ChoiceKey::Name(name) => match (&name.root, name.path.as_slice()) {
                (Root::Bind(bind), [field]) if self.whole_row(*bind) => {
                    self.binds[*bind].entity.is_some_and(|e| {
                        let schema = &self.p.schema;
                        schema.models[self.ents[e].model]
                            .field(field)
                            .is_some_and(|f| {
                                !f.optional
                                    && !f.list
                                    && schema.enum_def(&f.ty).is_some_and(|d| {
                                        d.values.iter().all(|(v, _)| keys.contains(v))
                                    })
                            })
                    })
                }
                _ => false,
            },
            ChoiceKey::Status(_) => false,
        }
    }

    /// The read (or the read a loop element comes from) carries every field:
    /// a `select` that leaves the field out is a value of `undefined`, which
    /// a cast lets the code index with.
    fn whole_row(&self, bind: BindId) -> bool {
        let info = &self.binds[bind];
        info.whole_row && info.source.is_none_or(|s| self.binds[s].whole_row)
    }

    /// Evaluates without keeping anything it emitted. Only for expressions
    /// of `pure_shape`, which emit nothing.
    fn silently<T>(&mut self, f: impl FnOnce(&mut Self) -> T) -> T {
        let awaited = std::mem::replace(&mut self.awaited, false);
        let mut out = None;
        self.capture(|x| out = Some(f(x)));
        self.awaited = awaited;
        out.expect("ran")
    }

    /// The lookups `stmt` evaluates itself (not those of nested blocks or
    /// functions, which split when they run), innermost first.
    fn stmt_lookups(
        &mut self,
        stmt: &'a Statement<'a>,
        out: &mut Vec<&'a ComputedMemberExpression<'a>>,
    ) {
        match stmt {
            Statement::ExpressionStatement(s) => self.expr_lookups(&s.expression, out),
            Statement::VariableDeclaration(d) => {
                for d in &d.declarations {
                    if let Some(init) = &d.init {
                        self.expr_lookups(init, out);
                    }
                }
            }
            Statement::ReturnStatement(s) => {
                if let Some(e) = &s.argument {
                    self.expr_lookups(e, out);
                }
            }
            Statement::ThrowStatement(s) => self.expr_lookups(&s.argument, out),
            Statement::IfStatement(s) => self.expr_lookups(&s.test, out),
            Statement::SwitchStatement(s) => self.expr_lookups(&s.discriminant, out),
            Statement::ForOfStatement(s) => self.expr_lookups(&s.right, out),
            _ => {}
        }
    }

    fn expr_lookups(
        &mut self,
        e: &'a Expression<'a>,
        out: &mut Vec<&'a ComputedMemberExpression<'a>>,
    ) {
        match e {
            Expression::ComputedMemberExpression(c) => {
                self.expr_lookups(&c.object, out);
                self.expr_lookups(&c.expression, out);
                out.push(c);
            }
            Expression::StaticMemberExpression(s) => self.expr_lookups(&s.object, out),
            Expression::CallExpression(c) => {
                self.expr_lookups(&c.callee, out);
                for a in &c.arguments {
                    if let Some(e) = a.as_expression() {
                        self.expr_lookups(e, out);
                    }
                }
            }
            Expression::NewExpression(n) => {
                for a in &n.arguments {
                    if let Some(e) = a.as_expression() {
                        self.expr_lookups(e, out);
                    }
                }
            }
            Expression::AwaitExpression(a) => self.expr_lookups(&a.argument, out),
            Expression::ParenthesizedExpression(p) => self.expr_lookups(&p.expression, out),
            Expression::TSAsExpression(t) => self.expr_lookups(&t.expression, out),
            Expression::TSSatisfiesExpression(t) => self.expr_lookups(&t.expression, out),
            Expression::TSNonNullExpression(t) => self.expr_lookups(&t.expression, out),
            Expression::TSTypeAssertion(t) => self.expr_lookups(&t.expression, out),
            Expression::TSInstantiationExpression(t) => self.expr_lookups(&t.expression, out),
            Expression::ConditionalExpression(c) => {
                self.expr_lookups(&c.test, out);
                // A test the extractor decides picks the side that runs.
                let taken = if pure_shape(&c.test) {
                    match self.silently(|x| x.eval(&c.test)) {
                        Value::Bool(b) => Some(b),
                        _ => None,
                    }
                } else {
                    None
                };
                if taken != Some(false) {
                    self.expr_lookups(&c.consequent, out);
                }
                if taken != Some(true) {
                    self.expr_lookups(&c.alternate, out);
                }
            }
            Expression::LogicalExpression(l) => {
                self.expr_lookups(&l.left, out);
                self.expr_lookups(&l.right, out);
            }
            Expression::BinaryExpression(b) => {
                self.expr_lookups(&b.left, out);
                self.expr_lookups(&b.right, out);
            }
            Expression::UnaryExpression(u) => self.expr_lookups(&u.argument, out),
            Expression::AssignmentExpression(a) => self.expr_lookups(&a.right, out),
            Expression::SequenceExpression(s) => {
                for e in &s.expressions {
                    self.expr_lookups(e, out);
                }
            }
            Expression::ObjectExpression(o) => {
                for p in &o.properties {
                    match p {
                        ObjectPropertyKind::ObjectProperty(p) => self.expr_lookups(&p.value, out),
                        ObjectPropertyKind::SpreadProperty(s) => {
                            self.expr_lookups(&s.argument, out)
                        }
                        ObjectPropertyKind::MethodProperty(_) => {}
                    }
                }
            }
            Expression::ArrayExpression(a) => {
                for element in &a.elements {
                    match element {
                        ArrayExpressionElement::SpreadElement(s) => {
                            self.expr_lookups(&s.argument, out)
                        }
                        other => {
                            if let Some(e) = other.as_expression() {
                                self.expr_lookups(e, out);
                            }
                        }
                    }
                }
            }
            Expression::TemplateLiteral(t) => {
                for e in &t.expressions {
                    self.expr_lookups(e, out);
                }
            }
            Expression::ChainExpression(c) => {
                if let Some(oxc_ast::ast::MemberExpression::ComputedMemberExpression(m)) =
                    c.expression.as_member_expression()
                {
                    self.expr_lookups(&m.object, out);
                    self.expr_lookups(&m.expression, out);
                    out.push(m);
                }
            }
            _ => {}
        }
    }
}

/// The key a run can be split on.
fn choice_key(key: &Value<'_>) -> Option<ChoiceKey> {
    match key {
        Value::Name(n) => Some(ChoiceKey::Name(n.clone())),
        Value::Status(b) => Some(ChoiceKey::Status(*b)),
        _ => None,
    }
}

/// Data a table may hold: nothing that runs or reaches the database.
fn plain(v: &Value<'_>) -> bool {
    fn walk(v: &Value<'_>, seen: &mut std::collections::HashSet<(u8, usize)>) -> bool {
        match v {
            Value::Str(_) | Value::Num(_) | Value::Bool(_) | Value::Null | Value::Undefined => true,
            Value::Array(items) => {
                if !seen.insert((0, Rc::as_ptr(items) as usize)) {
                    return true;
                }
                items.iter().all(|item| walk(item, seen))
            }
            Value::Object(o) => {
                if !seen.insert((1, Rc::as_ptr(o) as usize)) {
                    return true;
                }
                !o.opaque && o.props.iter().all(|(_, v)| walk(v, seen))
            }
            _ => false,
        }
    }
    walk(v, &mut std::collections::HashSet::new())
}

/// What a table may map a key to: data, or code the run follows once the
/// key is chosen (a strategy object, a function, an instance: #66).
fn entry(v: &Value<'_>) -> bool {
    plain(v)
        || matches!(
            v,
            Value::Func(_) | Value::Instance(_) | Value::Class(_) | Value::Object(_)
        )
}

/// An expression whose evaluation runs nothing: literals, names, property
/// accesses and operators on them.
pub(crate) fn pure_shape(e: &Expression<'_>) -> bool {
    match e {
        Expression::Identifier(_)
        | Expression::StringLiteral(_)
        | Expression::NumericLiteral(_)
        | Expression::BooleanLiteral(_)
        | Expression::NullLiteral(_) => true,
        Expression::StaticMemberExpression(s) => pure_shape(&s.object),
        Expression::ComputedMemberExpression(c) => {
            pure_shape(&c.object) && pure_shape(&c.expression)
        }
        Expression::ParenthesizedExpression(p) => pure_shape(&p.expression),
        Expression::TSAsExpression(t) => pure_shape(&t.expression),
        Expression::TSSatisfiesExpression(t) => pure_shape(&t.expression),
        Expression::TSNonNullExpression(t) => pure_shape(&t.expression),
        Expression::TSTypeAssertion(t) => pure_shape(&t.expression),
        Expression::TSInstantiationExpression(t) => pure_shape(&t.expression),
        Expression::UnaryExpression(u) => pure_shape(&u.argument),
        Expression::BinaryExpression(b) => pure_shape(&b.left) && pure_shape(&b.right),
        Expression::LogicalExpression(l) => pure_shape(&l.left) && pure_shape(&l.right),
        _ => false,
    }
}

/// `a === b` (or `==`) when both sides are constants; `None` otherwise.
pub(crate) fn const_equal(left: &Value<'_>, right: &Value<'_>, strict: bool) -> Option<bool> {
    use Value as V;
    Some(match (left, right) {
        (V::Str(a), V::Str(b)) => a == b,
        (V::Num(a), V::Num(b)) => a == b,
        (V::Bool(a), V::Bool(b)) => a == b,
        (V::Null, V::Null) | (V::Undefined, V::Undefined) => true,
        (V::Null, V::Undefined) | (V::Undefined, V::Null) => !strict,
        (V::Str(_) | V::Num(_) | V::Bool(_), V::Null | V::Undefined)
        | (V::Null | V::Undefined, V::Str(_) | V::Num(_) | V::Bool(_)) => false,
        // A missing key is never one of the table's values; it may be
        // `undefined` or not.
        (V::Missing, V::Str(_) | V::Num(_) | V::Bool(_) | V::Null)
        | (V::Str(_) | V::Num(_) | V::Bool(_) | V::Null, V::Missing)
            if strict =>
        {
            false
        }
        // Mixed types: strict is false; loose may coerce.
        (V::Str(_) | V::Num(_) | V::Bool(_), V::Str(_) | V::Num(_) | V::Bool(_)) if strict => false,
        _ => return None,
    })
}
