//! Statements and expressions: the symbolic run of one entry point.

use std::collections::{BTreeSet, HashMap};

use super::BindId;
use std::rc::Rc;

use oxc_ast::ast::{
    Argument, ArrayExpressionElement, ArrowFunctionBody, ArrowFunctionExpression, BinaryOperator,
    BindingPattern, CallExpression, CatchClause, ChainElement, ClassElement, ConditionalExpression,
    Expression, ForOfStatement, ForStatementLeft, Function, IdentifierReference, LogicalExpression,
    LogicalOperator, MemberExpression, MethodDefinitionKind, NewExpression, ObjectExpression,
    ObjectMethodKind, ObjectPropertyKind, PropertyKey, Statement, SwitchStatement, TSType,
    TSTypeAnnotation, TSTypeName, TaggedTemplateExpression, TemplateLiteral, TryStatement,
    UnaryOperator, VariableDeclaration,
};
use oxc_semantic::SymbolId;
use oxc_span::{GetSpan, Span};

use super::ops::{self, ICond, IOp, IVal, Name};
use super::value::{
    ClassRef, Func, FuncKind, Handle, Instance, Obj, RowVal, Sql, TPart, TimeLin, Unresolved, Value,
};
use super::{BindKind, BreakKind, Breakable, Extractor, Frame};
use crate::ir::{CmpOp, Isolation};
use crate::project::{Export, FileId, ImportName};

impl<'p, 'a> Extractor<'p, 'a> {
    // ----- statements -------------------------------------------------------

    pub(crate) fn exec_block(&mut self, stmts: &'a [Statement<'a>]) {
        for stmt in stmts {
            if let Statement::FunctionDeclaration(f) = stmt {
                self.bind_function_decl(f);
            }
        }
        self.exec_seq(stmts);
    }

    /// Runs statements in order; at a statement that looks up a constant
    /// table by an unknown key, the rest runs once per key (`lookup`).
    pub(crate) fn exec_seq(&mut self, stmts: &'a [Statement<'a>]) {
        for i in 0..stmts.len() {
            if self.exec_split(&stmts[i..]) {
                return;
            }
            self.exec(&stmts[i]);
        }
    }

    /// Runs `f` with an empty block and returns what it emitted.
    pub(crate) fn capture(&mut self, f: impl FnOnce(&mut Self)) -> Vec<IOp> {
        let saved = std::mem::take(&mut self.block);
        let settled = std::mem::take(&mut self.settled);
        f(self);
        self.settled = settled;
        std::mem::replace(&mut self.block, saved)
    }

    fn exec(&mut self, stmt: &'a Statement<'a>) {
        self.exec_statement(stmt);
        // A statement that holds others ends with the last of them.
        if !matches!(
            stmt,
            Statement::BlockStatement(_)
                | Statement::IfStatement(_)
                | Statement::SwitchStatement(_)
        ) {
            self.may_have_run();
        }
    }

    fn exec_statement(&mut self, stmt: &'a Statement<'a>) {
        match stmt {
            Statement::ExpressionStatement(s) => {
                self.eval(&s.expression);
            }
            Statement::VariableDeclaration(d) => self.exec_var_decl(d),
            Statement::BlockStatement(b) => self.exec_block(&b.body),
            Statement::IfStatement(s) => {
                let test = match self.eval(&s.test) {
                    Value::AmbientCtx(_) => Value::Bool(true),
                    test => test,
                };
                // A test on constants runs one side only.
                if let Value::Bool(b) = test {
                    if b {
                        self.exec(&s.consequent);
                    } else if let Some(alt) = &s.alternate {
                        self.exec(alt);
                    }
                    return;
                }
                let cond = self.to_cond(&test);
                let (on_then, on_else) = self.test_narrowing(&s.test);
                let then = self.capture(|x| x.with_narrowing(on_then, |x| x.exec(&s.consequent)));
                let otherwise = self.capture(|x| {
                    if let Some(alt) = &s.alternate {
                        x.with_narrowing(on_else, |x| x.exec(alt));
                    }
                });
                if !then.is_empty() || !otherwise.is_empty() {
                    let site = self.site(s.span);
                    self.emit(IOp::If {
                        cond,
                        site,
                        then,
                        otherwise,
                    });
                }
            }
            Statement::ReturnStatement(s) => {
                let value = match &s.argument {
                    Some(e) => {
                        // The caller awaits what is returned.
                        self.awaited = true;
                        self.eval(e)
                    }
                    None => Value::Undefined,
                };
                let frame = self.frame_mut();
                frame.returns.push(value);
                let exit = frame.exit;
                self.emit(IOp::Exit(exit));
            }
            Statement::ThrowStatement(s) => {
                self.eval(&s.argument);
                let site = self.site(s.span);
                self.emit(IOp::Throw { site });
            }
            Statement::SwitchStatement(s) => self.exec_switch(s),
            Statement::ForOfStatement(s) => self.exec_for_of(s),
            Statement::BreakStatement(b) => {
                let label = b.label.as_ref().map(|l| l.name.as_str());
                let target = self.frame().breakables.iter().rev().find(|t| t.takes_break(label));
                if let Some(exit) = target.map(|t| t.exit) {
                    self.emit(IOp::Exit(exit));
                }
            }
            Statement::ContinueStatement(c) => {
                let label = c.label.as_ref().map(|l| l.name.as_str());
                let target = self.frame().breakables.iter().rev().find(|t| t.takes_continue(label));
                if let Some(exit) = target.map(|t| t.exit) {
                    self.emit(IOp::Exit(exit));
                }
            }
            // A labeled loop or switch takes every label in front of it
            // (`a: b: for`); any other labeled statement is a block that only
            // `break label` leaves.
            Statement::LabeledStatement(l) => {
                let mut labels = vec![l.label.name.as_str().to_owned()];
                let mut body = &l.body;
                while let Statement::LabeledStatement(inner) = body {
                    labels.push(inner.label.name.as_str().to_owned());
                    body = &inner.body;
                }
                match body {
                    Statement::ForOfStatement(_) | Statement::SwitchStatement(_) => {
                        self.labels = labels;
                        self.exec(body);
                    }
                    body => {
                        let exit = self.fresh_id();
                        self.frame_mut().breakables.push(Breakable {
                            exit,
                            kind: BreakKind::Block,
                            labels,
                        });
                        let ops = self.capture(|x| x.exec(body));
                        self.frame_mut().breakables.pop();
                        let site = self.site(body.span());
                        self.block.extend(ops::eliminate_exits(ops, exit, &site));
                    }
                }
            }
            Statement::TryStatement(t) => self.exec_try(stmt, t),
            Statement::FunctionDeclaration(_)
            | Statement::EmptyStatement(_)
            | Statement::DebuggerStatement(_)
            | Statement::TSTypeAliasDeclaration(_)
            | Statement::TSInterfaceDeclaration(_)
            | Statement::TSEnumDeclaration(_)
            | Statement::TSNamespaceDeclaration(_)
            | Statement::TSExternalModuleDeclaration(_)
            | Statement::TSGlobalDeclaration(_)
            | Statement::TSImportEqualsDeclaration(_) => {}
            Statement::ForStatement(_)
            | Statement::ForInStatement(_)
            | Statement::WhileStatement(_)
            | Statement::DoWhileStatement(_) => self.unsupported_stmt(
                stmt,
                "a loop the extractor does not model (only `for ... of` is): anything may happen to tracked rows here",
            ),
            _ => self.unsupported_stmt(
                stmt,
                "a statement the extractor does not model: anything may happen to tracked rows here",
            ),
        }
    }

    fn unsupported_stmt(&mut self, stmt: &'a Statement<'a>, why: &str) {
        if self.stmt_reaches_db(stmt, true) {
            self.havoc_all(stmt.span(), why);
        }
        // A `return` in it returns some value the run did not see (#66
        // review): the function's result is not only what the rest returns.
        if returns_in(stmt) {
            self.frame_mut().returns.push(Value::Unknown);
        }
    }

    fn exec_var_decl(&mut self, decl: &'a VariableDeclaration<'a>) {
        for d in &decl.declarations {
            self.pending_name = name_hint(&d.id);
            let value = match &d.init {
                Some(init) => self.eval(init),
                None => Value::Undefined,
            };
            self.pending_name = None;
            self.bind_pattern(&d.id, value);
        }
    }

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
                if !ops.is_empty() {
                    let site = self.site(default.span());
                    self.emit(IOp::If {
                        cond: ICond::Opaque,
                        site,
                        then: ops,
                        otherwise: Vec::new(),
                    });
                }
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
    fn missing_may_throw(&mut self, object: &Value<'a>, span: Span) {
        if matches!(object, Value::Missing) {
            let site = self.site(span);
            self.emit(IOp::If {
                cond: ICond::Opaque,
                site: site.clone(),
                then: vec![IOp::Throw { site }],
                otherwise: Vec::new(),
            });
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
        // One of several values, some an object something may change: as
        // such an object.
        if let Value::OneOf(alts) = &value
            && alts.iter().any(|a| {
                matches!(a, Value::Object(_) | Value::Array(_))
                    && (self.escapes(file, symbol, nesting(a)) || self.object_may_change(a))
            })
        {
            return if self.value_reaches_db(&value) {
                Value::Reaching(Rc::new(vec![value]))
            } else {
                Value::Unknown
            };
        }
        match &value {
            Value::Object(_) | Value::Array(_) if self.escapes(file, symbol, nesting(&value)) => {
                if self.value_reaches_db(&value) {
                    Value::Reaching(Rc::new(vec![value]))
                } else {
                    Value::Unknown
                }
            }
            Value::Object(_) if self.object_may_change(&value) => {
                if self.value_reaches_db(&value) {
                    Value::Reaching(Rc::new(vec![value]))
                } else {
                    Value::Unknown
                }
            }
            Value::Name(_) | Value::Row(_) if self.written_through(file, symbol) => {
                self.make_dirty(&value);
                Value::Unknown
            }
            _ => value,
        }
    }

    /// Whether code may give this object a property it is read for: some
    /// property it holds, or the status, is written in memory somewhere.
    fn object_may_change(&self, value: &Value<'a>) -> bool {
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

    fn bind_function_decl(&mut self, f: &'a Function<'a>) {
        let Some(symbol) = f.id.as_ref().and_then(|id| id.symbol_id.get()) else {
            return;
        };
        let func = Func {
            home: None,
            bound: Vec::new(),
            file: self.file(),
            kind: FuncKind::Function(f),
            this: Value::Unknown,
            lexical_via: Some(self.frame().via.clone()),
            name: f.id.as_ref().map(|id| id.name.as_str().to_owned()),
        };
        self.frame_mut()
            .locals
            .insert(symbol, Value::Func(Rc::new(func)));
    }

    fn exec_switch(&mut self, s: &'a SwitchStatement<'a>) {
        let labels = std::mem::take(&mut self.labels);
        let disc = self.eval(&s.discriminant);
        let exit = self.fresh_id();
        self.frame_mut().breakables.push(Breakable {
            exit,
            kind: BreakKind::Switch,
            labels,
        });
        let mut arms = Vec::new();
        for i in 0..s.cases.len() {
            let case = &s.cases[i];
            let mut narrowing = None;
            let cond = case.test.as_ref().map(|t| {
                let test = self.eval(t);
                narrowing = self.narrowing(&s.discriminant, &disc, &test);
                self.equality(&disc, &test, true)
            });
            let body = self.capture(|x| {
                x.with_narrowing(narrowing, |x| {
                    // Fall through into the following cases until a case
                    // that always leaves: what follows it never runs.
                    for next in &s.cases[i..] {
                        x.exec_block(&next.consequent);
                        if matches!(
                            next.consequent.last(),
                            Some(
                                Statement::ReturnStatement(_)
                                    | Statement::ThrowStatement(_)
                                    | Statement::BreakStatement(_)
                                    | Statement::ContinueStatement(_)
                            )
                        ) {
                            break;
                        }
                    }
                })
            });
            let site = self.site(case.span);
            let body = ops::eliminate_exits(body, exit, &site);
            arms.push((cond, site, body));
        }
        self.frame_mut().breakables.pop();
        let mut chain = arms
            .iter()
            .find(|(cond, _, _)| cond.is_none())
            .map(|(_, _, body)| body.clone())
            .unwrap_or_default();
        for (cond, site, body) in arms.into_iter().rev() {
            let Some(cond) = cond else { continue };
            chain = vec![IOp::If {
                cond,
                site,
                then: body,
                otherwise: chain,
            }];
        }
        self.block.extend(chain);
    }

    fn exec_for_of(&mut self, s: &'a ForOfStatement<'a>) {
        self.loops += 1;
        self.exec_for_of_body(s);
        self.loops -= 1;
    }

    fn exec_for_of_body(&mut self, s: &'a ForOfStatement<'a>) {
        let labels = std::mem::take(&mut self.labels);
        let source = self.eval(&s.right);
        // A constant array: one body per element, in order. A `break` or
        // `continue` ends its iteration, and the iterations after it may run
        // or not: more runs than the code has, never fewer.
        if let Value::Array(items) = &source
            && items.len() <= super::lookup::MAX_UNROLL
            && let ForStatementLeft::VariableDeclaration(d) = &s.left
            && let Some(d) = d.declarations.first()
        {
            let mut iterations = Vec::new();
            for item in items.iter() {
                self.bind_pattern(&d.id, item.clone());
                let exit = self.fresh_id();
                self.frame_mut().breakables.push(Breakable {
                    exit,
                    kind: BreakKind::Loop,
                    labels: labels.clone(),
                });
                // Every iteration is later than what came before it.
                self.clock += 1;
                let body = self.capture(|x| x.exec(&s.body));
                self.frame_mut().breakables.pop();
                iterations.push((body, exit));
            }
            // An iteration that may exit (`break`, or `continue` on the
            // last element) may end the loop: what follows it is optional.
            let site = self.site(s.span);
            let mut rest: Vec<IOp> = Vec::new();
            for (body, exit) in iterations.into_iter().rev() {
                if ops::block_may_exit(&body, exit) && !rest.is_empty() {
                    rest = vec![IOp::If {
                        cond: ICond::Opaque,
                        site: site.clone(),
                        then: rest,
                        otherwise: Vec::new(),
                    }];
                }
                let mut seq = ops::eliminate_exits(body, exit, &site);
                seq.extend(rest);
                rest = seq;
            }
            self.clock += 1;
            self.block.extend(rest);
            return;
        }
        let (source_bind, entity, has_status, nums) = match &source {
            Value::Rows {
                bind,
                entity,
                has_status,
                nums,
            } => (Some(*bind), Some(*entity), *has_status, nums.clone()),
            _ => (None, None, false, Rc::default()),
        };
        let pattern = match &s.left {
            ForStatementLeft::VariableDeclaration(d) => d.declarations.first().map(|d| &d.id),
            _ => None,
        };
        let base = match pattern {
            Some(BindingPattern::BindingIdentifier(id)) => Some(id.name.as_str().to_owned()),
            _ if source_bind.is_none() => Some("each".to_owned()),
            _ => None,
        };
        let bind = self.new_bind(BindKind::Element, entity, base, source_bind);
        let element = match entity {
            Some(entity) => Value::Row(Rc::new(RowVal {
                bind,
                entity,
                row: ops::IRow::All,
                has_status,
                nums,
            })),
            None => Value::Name(Name::bind(bind)),
        };
        if let Some(pattern) = pattern {
            self.bind_pattern(pattern, element);
        }
        let exit = self.fresh_id();
        self.frame_mut().breakables.push(Breakable {
            exit,
            kind: BreakKind::Loop,
            labels,
        });
        // A clock read before the loop is older than every iteration but the
        // first, and one in the body older than what follows the loop.
        self.clock += 1;
        let body = self.capture(|x| x.exec(&s.body));
        self.clock += 1;
        self.frame_mut().breakables.pop();
        let site = self.site(s.span);
        let body = ops::eliminate_exits(body, exit, &site);
        if !body.is_empty() {
            self.emit(IOp::ForEach {
                source: source_bind,
                bind,
                site,
                body,
            });
        }
    }

    fn exec_try(&mut self, stmt: &'a Statement<'a>, t: &'a TryStatement<'a>) {
        if t.handler
            .as_ref()
            .and_then(|h| h.param.as_ref())
            .is_some_and(|p| has_default(&p.pattern))
        {
            // A default in the catch parameter runs code when the catch
            // does; neither rule below reads it.
            self.unsupported_stmt(
                stmt,
                "try/catch whose catch parameter has a default value: anything may happen to tracked rows here",
            );
            return;
        }
        let handler_db = t
            .handler
            .as_ref()
            .is_some_and(|h| h.body.body.iter().any(|s| self.stmt_reaches_db(s, false)));
        let finalizer_db = t
            .finalizer
            .as_ref()
            .is_some_and(|f| f.body.iter().any(|s| self.stmt_reaches_db(s, false)));
        let rethrows = t.handler.as_ref().is_none_or(|h| {
            matches!(h.body.body.last(), Some(Statement::ThrowStatement(_)))
                && !super::taint::leaves_early(&h.body.body)
        }) && t
            .finalizer
            .as_ref()
            .is_none_or(|f| !super::taint::leaves_early(&f.body));
        if !handler_db && !finalizer_db && rethrows {
            // A catch that only rethrows (and a finally that touches nothing)
            // gives the database the same history as the block alone.
            self.exec_block(&t.block.body);
            return;
        }
        let block_db = t.block.body.iter().any(|s| self.stmt_reaches_db(s, false));
        let finalizer_plain = t
            .finalizer
            .as_ref()
            .is_none_or(|f| !finalizer_db && !super::taint::leaves_early(&f.body));
        if let Some(handler) = &t.handler
            && !block_db
            && !super::taint::leaves_early(&t.block.body)
            && !declares_var(&t.block.body)
            && !declares_var(&handler.body.body)
            && finalizer_plain
        {
            self.exec_catch_path(t, handler);
            return;
        }
        if let Some(handler) = &t.handler
            && !declares_var(&t.block.body)
            && !declares_var(&handler.body.body)
            && finalizer_plain
            && self.exec_catch_around_db(t, handler)
        {
            return;
        }
        self.unsupported_stmt(
            stmt,
            "try/catch around database work, around a transaction that asks a provider or makes a counted call (both stay after its rollback), or with a `var` (in the `try` or the catch) or a `finally` the extractor does not follow: anything may happen to tracked rows here",
        );
    }

    /// A `try` around database work: the catch is taken from every place
    /// an exception can leave the `try`, a transaction it leaves rolled back
    /// (`ops::route_to_catch`). What the `try` assigns to outer locals is
    /// already unknown afterwards (`binding_value`), so the catch sees no
    /// value from it. `false` when the rule does not apply; nothing is
    /// emitted then.
    fn exec_catch_around_db(
        &mut self,
        t: &'a TryStatement<'a>,
        handler: &'a CatchClause<'a>,
    ) -> bool {
        let nested = self.tries > 0;
        self.tries += 1;
        let body = self.capture(|x| x.exec_block(&t.block.body));
        self.tries -= 1;
        let caught = self.capture(|x| {
            if let Some(param) = &handler.param {
                x.bind_pattern(&param.pattern, Value::Unknown);
            }
            x.exec_block(&handler.body.body);
        });
        let site = self.site(handler.span);
        let after = self.fresh_id();
        let catch = self.fresh_id();
        let Some(mut routed) = ops::route_to_catch(body, &caught, &site, after, catch, nested)
        else {
            return false;
        };
        self.block.append(&mut routed);
        if let Some(f) = &t.finalizer {
            self.exec_block(&f.body);
        }
        true
    }

    /// A `try` that reaches no database statement and does not leave early
    /// (`return`, `break`, `continue`, which would skip what follows only
    /// when the catch is not taken): only its other calls (a
    /// provider, a parser) can throw into the catch, so the catch is one more
    /// path from where the `try` began, taken or not. What the `try` emits
    /// (tests, throws, returns) leaves the IR: a throw in it goes to the
    /// catch, and the catch may run before any of it. Locals it assigns are
    /// already unknown: a local assigned after its declaration always is
    /// (`binding_value`), so the catch never sees a value the `try` set. A
    /// `var` the `try` declares, visible after it whether or not its
    /// initializer ran, keeps the rule from applying (`declares_var`).
    fn exec_catch_path(&mut self, t: &'a TryStatement<'a>, handler: &'a CatchClause<'a>) {
        self.capture(|x| x.exec_block(&t.block.body));
        let then = self.capture(|x| {
            if let Some(param) = &handler.param {
                x.bind_pattern(&param.pattern, Value::Unknown);
            }
            x.exec_block(&handler.body.body);
        });
        if !then.is_empty() {
            let site = self.site(handler.span);
            self.emit(IOp::If {
                cond: ICond::Opaque,
                site,
                then,
                otherwise: Vec::new(),
            });
        }
        if let Some(f) = &t.finalizer {
            self.exec_block(&f.body);
        }
    }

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
                for element in &a.elements {
                    match element {
                        ArrayExpressionElement::SpreadElement(s) => match self.eval(&s.argument) {
                            Value::Array(inner) => items.extend(inner.iter().cloned()),
                            _ => known = false,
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
                    Value::Unknown
                }
            }
            Expression::ObjectExpression(o) => self.eval_object(o),
            Expression::ArrowFunctionExpression(f) => self.closure(FuncKind::Arrow(f), true),
            Expression::FunctionExpression(f) => self.closure(FuncKind::Function(f), false),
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
                    // `x ??= await f()`: f may or may not run.
                    let mut value = Value::Unknown;
                    let then = self.capture(|x| value = x.eval(&a.right));
                    if !then.is_empty() {
                        let site = self.site(a.span);
                        self.emit(IOp::If {
                            cond: ICond::Opaque,
                            site,
                            then,
                            otherwise: Vec::new(),
                        });
                    }
                    return Value::Unknown;
                }
                self.eval(&a.right)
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
            _ => Value::Unknown,
        }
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
                            obj.props.push(("__proto__".into(), value));
                        }
                        Some(key) => obj.props.push((key, value)),
                        None => {
                            obj.props.clear();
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
                    _ => {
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
                        obj.props.clear();
                        obj.opaque = true;
                        obj.absent.clear();
                    }
                },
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
        Value::Func(Rc::new(Func {
            home: None,
            bound: Vec::new(),
            file: self.file(),
            kind,
            this,
            lexical_via,
            name: None,
        }))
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
                if !ops.is_empty() {
                    self.emit(IOp::If {
                        cond: lc.clone(),
                        site,
                        then: ops,
                        otherwise: Vec::new(),
                    });
                }
                if let Some(reaching) = reaching {
                    return reaching;
                }
                Value::Cond(ICond::And(vec![lc, rc]))
            }
            LogicalOperator::Or => {
                if !ops.is_empty() {
                    self.emit(IOp::If {
                        cond: lc.clone().not(),
                        site,
                        then: ops,
                        otherwise: Vec::new(),
                    });
                }
                if let Some(chosen) = chosen {
                    return chosen;
                }
                if let Some(reaching) = reaching {
                    return reaching;
                }
                Value::Cond(ICond::Or(vec![lc, rc]))
            }
            LogicalOperator::Coalesce => {
                if !ops.is_empty() {
                    self.emit(IOp::If {
                        cond: ICond::Opaque,
                        site,
                        then: ops,
                        otherwise: Vec::new(),
                    });
                }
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
                    // Never nullish.
                    Value::Str(_)
                    | Value::Num(_)
                    | Value::Bool(_)
                    | Value::Template(_)
                    | Value::Array(_)
                    | Value::Object(_)
                    | Value::Func(_)
                    | Value::Instance(_)
                    | Value::Class(_)
                    | Value::Enum(_)
                    | Value::Db(_)
                    | Value::Delegate(..) => left,
                    // Some of several known values: each nullish one
                    // gives way to the right side.
                    Value::OneOf(_) if chosen.is_some() => chosen.unwrap_or(Value::Unknown),
                    // A read finds no row, a property is missing: either side.
                    other => self.merge(other, right),
                }
            }
        }
    }

    fn binary(&self, op: BinaryOperator, left: &Value<'a>, right: &Value<'a>) -> Value<'a> {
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
                _ => Value::Unknown,
            },
            B::Multiplication => match (left, right) {
                (Value::Num(a), Value::Num(b)) => Value::Num(a * b),
                _ => Value::Unknown,
            },
            _ => Value::Unknown,
        }
    }

    /// `left op right` where one side is a time: `+` and `-` stay times, and a
    /// comparison of the clock with a time field of a read (`Date.now() <
    /// job.leasedAt.getTime() + LEASE_MS`, in any arrangement) is a wait. A
    /// comparison of times the model does not follow is opaque and not
    /// covered.
    fn time_binary(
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
        if !tracked {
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
                    return if values.contains(s) {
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
            Value::Name(name) if self.dirty.contains(name) => None,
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
    fn is_decimal_field(&self, v: &Value<'a>) -> bool {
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
    fn decimal_method(
        &mut self,
        call: &'a CallExpression<'a>,
        number: Value<'a>,
        object_expr: &'a Expression<'a>,
        prop: &'a str,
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
            _ => None,
        };
        let Some(op) = op else {
            self.receiver_handed_out(&number, prop);
            return self.unknown_call(call, Some((object_expr, prop)));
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

    fn valid_states(&self, bind: usize, states: &[String]) -> Vec<String> {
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
            Value::Row(r) => ICond::Matched(r.bind),
            Value::Count(bind) => ICond::Matched(*bind),
            Value::Tally { list, states } => some_of(*list, states),
            _ => ICond::Opaque,
        }
    }

    fn eval_tagged(&mut self, t: &'a TaggedTemplateExpression<'a>, awaited: bool) -> Value<'a> {
        if self.pure > 0 {
            return Value::Unknown;
        }
        let start = self.block.len();
        let value = self.eval_tagged_inner(t);
        self.detach_unawaited(start, awaited, t.span);
        value
    }

    fn eval_tagged_inner(&mut self, t: &'a TaggedTemplateExpression<'a>) -> Value<'a> {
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
        if let Some(v) = data.tagged(self, &t.tag, t.span, text, params, dynamic) {
            return v;
        }
        self.eval(&t.tag);
        Value::Unknown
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
                if let Some(ctor) = constructor(class) {
                    for (i, param) in ctor.params.items.iter().enumerate() {
                        if param.accessibility.is_some() || param.readonly {
                            for id in param.pattern.get_binding_identifiers() {
                                let v = args.get(i).cloned().unwrap_or(Value::Undefined);
                                fields.insert(id.name.as_str().to_owned(), v);
                            }
                        }
                    }
                }
                Value::Instance(Rc::new(Instance {
                    class,
                    fields: Some(fields),
                    container: false,
                }))
            }
            _ => {
                let db = args.iter().any(|a| self.value_reaches_db(a));
                if db {
                    self.havoc_all(
                        n.span,
                        "passes database access to a constructor the extractor cannot follow: anything may happen to tracked rows here",
                    );
                }
                Value::Unknown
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

    pub(crate) fn eval_args(&mut self, args: &'a [Argument<'a>]) -> Vec<Value<'a>> {
        args.iter()
            .map(|a| match a {
                Argument::SpreadElement(s) => {
                    self.eval(&s.argument);
                    Value::Unknown
                }
                other => other
                    .as_expression()
                    .map_or(Value::Unknown, |e| self.eval(e)),
            })
            .collect()
    }

    fn eval_member(&mut self, m: &'a MemberExpression<'a>) -> Value<'a> {
        match m {
            MemberExpression::StaticMemberExpression(s) => {
                let object = self.eval(&s.object);
                if !s.optional {
                    self.missing_may_throw(&object, s.span);
                }
                self.member(&object, s.property.name.as_str())
            }
            MemberExpression::ComputedMemberExpression(c) => {
                let object = self.eval(&c.object);
                if !c.optional {
                    self.missing_may_throw(&object, c.span);
                }
                let key = self.eval(&c.expression);
                if let Some(v) = self.chosen_lookup(&object, &key) {
                    return v;
                }
                match key {
                    Value::Str(key) => self.member(&object, &key),
                    Value::Num(n) => match &object {
                        Value::Array(items) if n >= 0.0 && n.fract() == 0.0 => {
                            items.get(n as usize).cloned().unwrap_or(Value::Undefined)
                        }
                        reaching @ Value::Reaching(_) => reaching.clone(),
                        Value::OneOf(alts) => self.unsure(alts),
                        _ => Value::Unknown,
                    },
                    _ => match object {
                        Value::Db(h) | Value::DbDynamic(h, None) => {
                            Value::DbDynamic(self.here(h), None)
                        }
                        Value::Delegate(h, model) => Value::DbDynamic(h, Some(model)),
                        Value::DbDynamic(h, model) => Value::DbDynamic(h, model),
                        reaching @ Value::Reaching(_) => reaching,
                        Value::OneOf(alts) => self.unsure(&alts),
                        // Some element, unknown which.
                        Value::Array(items)
                            if self.value_reaches_db(&Value::Array(items.clone())) =>
                        {
                            Value::Reaching(items)
                        }
                        _ => Value::Unknown,
                    },
                }
            }
            MemberExpression::PrivateFieldExpression(p) => {
                let object = self.eval(&p.object);
                self.member(&object, &format!("#{}", p.field.name))
            }
        }
    }

    /// `object.key`, without running anything.
    pub(crate) fn member(&mut self, object: &Value<'a>, key: &str) -> Value<'a> {
        match object {
            Value::Object(o) => o.get(key),
            Value::Array(items) if key == "length" => Value::Num(items.len() as f64),
            Value::Rows { bind, entity, .. } if key == "length" => Value::Tally {
                list: *bind,
                states: Some(self.ents[*entity].states.clone()),
            },
            Value::Filtered { list, states } if key == "length" => Value::Tally {
                list: *list,
                states: states.clone(),
            },
            Value::Name(n) => {
                if self.writes.writes(key) || self.changed(&n.child(key)) {
                    return Value::Unknown;
                }
                Value::Name(n.child(key))
            }
            Value::Row(r) => {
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
            Value::Instance(inst) => self.instance_member(inst, key),
            Value::AmbientCtx(tx) => self.ambient_member(*tx, key),
            Value::Class(class) => self.static_member(*class, key),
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
            _ => Value::Unknown,
        }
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
                            && m.key.is_specific_static_name(key) =>
                    {
                        return Value::Func(Rc::new(Func {
                            bound: Vec::new(),
                            file: c.file,
                            kind: FuncKind::Function(&m.value),
                            this: Value::Instance(inst.clone()),
                            lexical_via: None,
                            name: Some(format!("{}.{key}", c.name())),
                            home: Some(c),
                        }));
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
                            && self.field_written(key, inst.class)
                        {
                            let absent = prop.optional || self.optional(c.file, &prop.decorators);
                            return maybe_absent(self.value_of_type(c.file, ty), absent);
                        }
                        if inst.fields.is_none()
                            && let Some(ty) = &prop.type_annotation
                        {
                            let v = self.injected(
                                c.file,
                                &prop.decorators,
                                Some(ty),
                                c,
                                inst.container.then_some(inst.class),
                                true,
                            );
                            let absent = prop.optional || self.optional(c.file, &prop.decorators);
                            return maybe_absent(v, absent);
                        }
                        let v = match &prop.value {
                            Some(init) => {
                                let v = self.eval_pure_this(
                                    c.file,
                                    init,
                                    Value::Instance(inst.clone()),
                                );
                                match v {
                                    Value::Object(_) | Value::Array(_) => {
                                        if self.value_reaches_db(&v) {
                                            Value::Reaching(Rc::new(vec![v]))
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
                    if is_property && named && self.field_written(key, inst.class) {
                        let absent = param.optional || self.optional(c.file, &param.decorators);
                        return match &param.type_annotation {
                            Some(ty) => maybe_absent(self.value_of_type(c.file, ty), absent),
                            None => Value::Unknown,
                        };
                    }
                    if is_property && named {
                        let v = self.injected(
                            c.file,
                            &param.decorators,
                            param.type_annotation.as_deref(),
                            c,
                            inst.container.then_some(inst.class),
                            false,
                        );
                        let absent = param.optional || self.optional(c.file, &param.decorators);
                        return maybe_absent(v, absent);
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
    fn field_written(&mut self, key: &str, class: ClassRef<'a>) -> bool {
        if self.writes.writes_field(key) {
            return true;
        }
        let marked = self.writes.this_any.clone();
        marked
            .into_iter()
            .any(|m| self.descends(class, m) || self.descends(m, class))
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
        if self.field_written(key, class) && !self.value_reaches_db(&v) {
            Value::Unknown
        } else {
            v
        }
    }

    fn static_member(&mut self, class: ClassRef<'a>, key: &str) -> Value<'a> {
        for element in &class.class.body.body {
            match element {
                ClassElement::MethodDefinition(m)
                    if m.r#static && m.key.is_specific_static_name(key) =>
                {
                    return Value::Func(Rc::new(Func {
                        bound: Vec::new(),
                        file: class.file,
                        kind: FuncKind::Function(&m.value),
                        this: Value::Class(class),
                        lexical_via: None,
                        name: Some(format!("{}.{key}", class.name())),
                        home: Some(class),
                    }));
                }
                ClassElement::PropertyDefinition(p)
                    if p.r#static && p.key.is_specific_static_name(key) =>
                {
                    let v = match &p.value {
                        Some(init) => self.eval_pure(class.file, init),
                        None => Value::Unknown,
                    };
                    // Anything may change a shared object or array.
                    let v = match v {
                        Value::Object(_) | Value::Array(_) => {
                            if self.value_reaches_db(&v) {
                                Value::Reaching(Rc::new(vec![v]))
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
        {
            let v = self.eval_pure_this(class.file, e, this.clone());
            if !matches!(v, Value::Unknown) {
                return v;
            }
        }
        let getter = Value::Func(Rc::new(Func {
            file: class.file,
            kind: FuncKind::Function(f),
            this,
            lexical_via: None,
            name: None,
            home: Some(class),
            bound: Vec::new(),
        }));
        if self.value_reaches_db(&getter) {
            Value::Reaching(Rc::new(vec![getter]))
        } else {
            Value::Unknown
        }
    }

    pub(crate) fn super_class(&mut self, class: ClassRef<'a>) -> Option<ClassRef<'a>> {
        let heritage = class.class.heritage.as_ref()?;
        let Expression::Identifier(id) = &heritage.expression else {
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

    /// The project file and symbol that declare what `id` names, following
    /// imports; `None` for anything from a package.
    pub(crate) fn declaration(
        &self,
        file: FileId,
        id: &IdentifierReference<'a>,
    ) -> Option<(FileId, SymbolId)> {
        let symbol = self.symbol_of(file, id)?;
        self.declaration_of(file, symbol, 0)
    }

    pub(crate) fn declaration_of(
        &self,
        file: FileId,
        symbol: SymbolId,
        depth: u32,
    ) -> Option<(FileId, SymbolId)> {
        self.declaration_in(file, symbol, depth, false)
    }

    /// `declaration`, following `export * from` re-exports too (a barrel
    /// file): the name is the one binding exactly one of them provides.
    fn declaration_through_barrels(
        &self,
        file: FileId,
        id: &IdentifierReference<'a>,
    ) -> Option<(FileId, SymbolId)> {
        let symbol = self.symbol_of(file, id)?;
        self.declaration_in(file, symbol, 0, true)
    }

    fn declaration_in(
        &self,
        file: FileId,
        symbol: SymbolId,
        depth: u32,
        stars: bool,
    ) -> Option<(FileId, SymbolId)> {
        if depth > 16 {
            return None;
        }
        let Some(import) = self.p.files[file].imports.get(&symbol) else {
            return Some((file, symbol));
        };
        let target = self.p.resolve(file, &import.specifier)?;
        let name = match &import.name {
            ImportName::Named(n) => n.clone(),
            ImportName::Default => "default".into(),
            ImportName::Namespace => return None,
        };
        self.exported_declaration(target, &name, depth + 1, stars)
    }

    fn exported_declaration(
        &self,
        file: FileId,
        name: &str,
        depth: u32,
        stars: bool,
    ) -> Option<(FileId, SymbolId)> {
        if depth > 16 {
            return None;
        }
        match self.p.files[file].exports.get(name) {
            Some(Export::Local(symbol)) => self.declaration_in(file, *symbol, depth + 1, stars),
            Some(Export::From { specifier, name }) => {
                let target = self.p.resolve(file, specifier)?;
                let name = match name {
                    ImportName::Named(n) => n.clone(),
                    ImportName::Default => "default".into(),
                    ImportName::Namespace => return None,
                };
                self.exported_declaration(target, &name, depth + 1, stars)
            }
            // Through `export *`: every star the file has must resolve, and
            // each either surely lacks the name or gives one binding for
            // it; one that cannot be followed (a package, a namespace, an
            // `export ... from` a package) may be what the name is, so
            // nothing is (review round 2).
            None if stars && name != "default" => {
                let mut found: Vec<(FileId, SymbolId)> = Vec::new();
                for specifier in &self.p.files[file].star_exports {
                    let target = self.p.resolve(file, specifier)?;
                    if self.surely_lacks(target, name, depth + 1) {
                        continue;
                    }
                    let d = self.exported_declaration(target, name, depth + 1, stars)?;
                    if !found.contains(&d) {
                        found.push(d);
                    }
                }
                match found.as_slice() {
                    [one] => Some(*one),
                    _ => None,
                }
            }
            None => None,
        }
    }

    /// Whether module `file` exports no `name`: not itself, and through
    /// none of its `export *` (each resolving to a project file).
    fn surely_lacks(&self, file: FileId, name: &str, depth: u32) -> bool {
        let source = &self.p.files[file];
        depth <= 16
            && !source.exports.contains_key(name)
            && source.star_exports.iter().all(|s| {
                self.p
                    .resolve(file, s)
                    .is_some_and(|t| self.surely_lacks(t, name, depth + 1))
            })
    }

    /// Whether a class is the data-access client or extends it.
    pub(crate) fn extends_client(&mut self, class: ClassRef<'a>) -> bool {
        let Some(heritage) = &class.class.heritage else {
            return false;
        };
        let Expression::Identifier(id) = &heritage.expression else {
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

    /// The name an identifier was imported under, if it is an import that
    /// does not resolve to a project file.
    fn imported_name(&self, file: FileId, id: &IdentifierReference<'a>) -> Option<String> {
        let symbol = self.symbol_of(file, id)?;
        let import = self.p.files[file].imports.get(&symbol)?;
        if self.p.resolve(file, &import.specifier).is_some() {
            return None;
        }
        match &import.name {
            ImportName::Named(n) => Some(n.clone()),
            _ => None,
        }
    }

    // ----- names ------------------------------------------------------------

    pub(crate) fn symbol_of(&self, file: FileId, id: &IdentifierReference<'a>) -> Option<SymbolId> {
        let scoping = self.p.files[file].semantic.scoping();
        scoping.get_reference(id.reference_id.get()?).symbol_id()
    }

    pub(crate) fn lookup(&mut self, id: &IdentifierReference<'a>) -> Value<'a> {
        self.lookup_in(self.file(), id)
    }

    pub(crate) fn lookup_in(&mut self, file: FileId, id: &IdentifierReference<'a>) -> Value<'a> {
        let Some(symbol) = self.symbol_of(file, id) else {
            return match id.name.as_str() {
                "undefined" => Value::Undefined,
                _ => Value::Unknown,
            };
        };
        for frame in self.frames.iter().rev() {
            if frame.file == file
                && let Some(v) = frame.locals.get(&symbol)
            {
                return v.clone();
            }
        }
        let scoping = self.p.files[file].semantic.scoping();
        if scoping.symbol_scope_id(symbol) == scoping.root_scope_id() {
            return self.module_value(file, symbol);
        }
        Value::Unknown
    }

    pub(crate) fn module_value(&mut self, file: FileId, symbol: SymbolId) -> Value<'a> {
        let key = (file, symbol);
        if let Some(v) = self.module_values.get(&key) {
            return v.clone();
        }
        if !self.module_pending.insert(key) {
            return Value::Unknown;
        }
        let value = self.compute_module_value(file, symbol);
        self.module_pending.remove(&key);
        self.module_values.insert(key, value.clone());
        value
    }

    fn compute_module_value(&mut self, file: FileId, symbol: SymbolId) -> Value<'a> {
        if let Some(import) = self.p.files[file].imports.get(&symbol).cloned() {
            return match self.p.resolve(file, &import.specifier) {
                Some(target) => match &import.name {
                    ImportName::Named(name) => self.export_value(target, name, 0),
                    ImportName::Default => self.export_value(target, "default", 0),
                    ImportName::Namespace => Value::Unknown,
                },
                None => self.external_import(&import.specifier, &import.name),
            };
        }
        let semantic = &self.p.files[file].semantic;
        let node = semantic.symbol_declaration(symbol);
        match node.kind() {
            oxc_ast::AstKind::Function(f) => Value::Func(Rc::new(Func {
                home: None,
                bound: Vec::new(),
                file,
                kind: FuncKind::Function(f),
                this: Value::Unknown,
                lexical_via: None,
                name: f.id.as_ref().map(|id| id.name.as_str().to_owned()),
            })),
            oxc_ast::AstKind::Class(class) => Value::Class(ClassRef { file, class }),
            oxc_ast::AstKind::VariableDeclarator(d) => {
                let named =
                    d.id.get_binding_identifier()
                        .is_some_and(|id| id.symbol_id.get() == Some(symbol));
                match (&d.init, named) {
                    (Some(init), true) => {
                        let v = self.eval_pure(file, init);
                        let v = self.binding_value(file, symbol, v);
                        match v {
                            Value::Func(f) if f.name.is_none() => Value::Func(Rc::new(Func {
                                home: None,
                                bound: Vec::new(),
                                file: f.file,
                                kind: f.kind,
                                this: f.this.clone(),
                                lexical_via: None,
                                name: d
                                    .id
                                    .get_binding_identifier()
                                    .map(|id| id.name.as_str().to_owned()),
                            })),
                            other => other,
                        }
                    }
                    _ => Value::Unknown,
                }
            }
            oxc_ast::AstKind::TSEnumDeclaration(e) => {
                let mut obj = Obj::default();
                for member in &e.body.members {
                    let name = member
                        .id
                        .static_name()
                        .as_str()
                        .unwrap_or_default()
                        .to_owned();
                    let value = match &member.initializer {
                        Some(Expression::StringLiteral(s)) => s
                            .value
                            .as_str()
                            .map_or(Value::Unknown, |v| Value::Str(v.to_owned())),
                        Some(Expression::NumericLiteral(n)) => Value::Num(n.value),
                        _ => Value::Unknown,
                    };
                    obj.props.push((name, value));
                }
                Value::Object(Rc::new(obj))
            }
            _ => Value::Unknown,
        }
    }

    /// What module `file` exports as `name`.
    pub(crate) fn export_value_of(&mut self, file: FileId, name: &str) -> Value<'a> {
        self.export_value(file, name, 0)
    }

    fn export_value(&mut self, file: FileId, name: &str, depth: u32) -> Value<'a> {
        if depth > 16 {
            return Value::Unknown;
        }
        match self.p.files[file].exports.get(name).cloned() {
            Some(Export::Local(symbol)) => self.module_value(file, symbol),
            Some(Export::From { specifier, name }) => match self.p.resolve(file, &specifier) {
                Some(target) => match name {
                    ImportName::Named(n) => self.export_value(target, &n, depth + 1),
                    ImportName::Default => self.export_value(target, "default", depth + 1),
                    ImportName::Namespace => Value::Unknown,
                },
                None => self.external_import(&specifier, &name),
            },
            None => {
                for specifier in self.p.files[file].star_exports.clone() {
                    if let Some(target) = self.p.resolve(file, &specifier) {
                        let v = self.export_value(target, name, depth + 1);
                        if !matches!(v, Value::Unknown) {
                            return v;
                        }
                    }
                }
                Value::Unknown
            }
        }
    }

    /// What a package import means to the extractor: an id generator of a
    /// known package, else whatever the data-access adapter says (its enums,
    /// its namespace), else nothing.
    fn external_import(&self, specifier: &str, name: &ImportName) -> Value<'a> {
        let ImportName::Named(name) = name else {
            return Value::Unknown;
        };
        if is_id_generator(specifier, name) {
            return Value::IdGenerator;
        }
        self.p.data.package_import(&self.p.schema, name)
    }

    /// Evaluates a module-level initializer: literals, objects, arrays,
    /// references and functions, but no calls.
    pub(crate) fn eval_pure(&mut self, file: FileId, e: &'a Expression<'a>) -> Value<'a> {
        self.eval_pure_this(file, e, Value::Unknown)
    }

    /// `eval_pure` for a class field initializer, where `this` is the instance.
    fn eval_pure_this(
        &mut self,
        file: FileId,
        e: &'a Expression<'a>,
        this: Value<'a>,
    ) -> Value<'a> {
        if let Expression::CallExpression(call) = e
            && let Some(m) = call.callee.as_member_expression()
            && m.object().is_specific_id("Object")
            && prop_name(m) == Some("freeze")
            && let Some(arg) = call.arguments.first().and_then(|a| a.as_expression())
        {
            return self.eval_pure_this(file, arg, this);
        }
        self.pure += 1;
        self.frames.push(Frame {
            file,
            locals: HashMap::new(),
            this,
            via: Rc::new(Vec::new()),
            exit: 0,
            returns: Vec::new(),
            func: 0,
            breakables: Vec::new(),
            home: None,
        });
        let saved = std::mem::take(&mut self.block);
        let v = self.eval(e);
        self.block = saved;
        self.frames.pop();
        self.pure -= 1;
        v
    }

    // ----- calls ------------------------------------------------------------

    pub(crate) fn eval_call(&mut self, call: &'a CallExpression<'a>, awaited: bool) -> Value<'a> {
        if self.pure > 0 {
            return Value::Unknown;
        }
        let start = self.block.len();
        let value = self.eval_call_inner(call);
        self.detach_unawaited(start, awaited, call.span);
        value
    }

    /// Statements started by a call whose promise is not awaited where it
    /// starts may run after whatever follows: their place in the order is
    /// not known.
    pub(crate) fn detach_unawaited(&mut self, start: usize, awaited: bool, span: Span) {
        // Statements an argument awaited ran before the call started.
        let start = start.max(self.settled.min(self.block.len()));
        if awaited || self.block.len() <= start {
            return;
        }
        let ops: Vec<IOp> = self.block.drain(start..).collect();
        if statements(&ops) == 0 {
            self.block.extend(ops);
            return;
        }
        self.havoc_all(
            span,
            "database work whose promise is not awaited where it starts: when it runs relative to what follows is not modeled, so anything may happen to tracked rows here",
        );
    }

    pub(crate) fn eval_call_inner(&mut self, call: &'a CallExpression<'a>) -> Value<'a> {
        let callee = strip_parens(&call.callee);
        if let Some(member) = callee.as_member_expression()
            && let Some(prop) = prop_name(member)
        {
            if matches!(member.object(), Expression::Super(_)) {
                return self.super_call(call, prop);
            }
            if prop == "getStore"
                && call.arguments.is_empty()
                && let Some(context) = self.ambient_context(member.object())
            {
                return context;
            }
            if member.object().is_specific_id("Object") && prop == "freeze" {
                return self
                    .eval_args(&call.arguments)
                    .into_iter()
                    .next()
                    .unwrap_or(Value::Undefined);
            }
            let object = self.eval(member.object());
            return self.call_method(call, object, member.object(), prop);
        }
        // `String(t)`, `Number(t)` of a time: one the model does not follow.
        if self.track_times
            && (self.is_global(callee, "String") || self.is_global(callee, "Number"))
        {
            let args = self.eval_args(&call.arguments);
            if args.iter().any(|a| matches!(a, Value::Time(_))) {
                return Value::Time(Rc::new(TimeLin::lost()));
            }
            return Value::Unknown;
        }
        let f = self.eval(callee);
        self.call_value(call, f)
    }

    fn call_method(
        &mut self,
        call: &'a CallExpression<'a>,
        object: Value<'a>,
        object_expr: &'a Expression<'a>,
        prop: &'a str,
    ) -> Value<'a> {
        if matches!(prop, "all" | "allSettled" | "race" | "any")
            && self.is_global(object_expr, "Promise")
        {
            return self.concurrent_call(call, prop);
        }
        if self.track_times && prop == "now" && self.is_global(object_expr, "Date") {
            self.eval_args(&call.arguments);
            return Value::Time(Rc::new(TimeLin::clock(self.clock)));
        }
        match &object {
            // A `Date` and the number it stands for are the same here.
            Value::Time(t) if matches!(prop, "getTime" | "valueOf") => {
                self.eval_args(&call.arguments);
                // `stamp?.getTime()` on a field that holds no instant is
                // `undefined`: NaN in arithmetic.
                let optional = call
                    .callee
                    .as_member_expression()
                    .is_some_and(|m| m.optional());
                Value::Time(Rc::new(TimeLin {
                    nan: t.nan || (optional && t.stamp.is_some()),
                    ..t.number()
                }))
            }
            // `toISOString()` and the like: a time the model does not follow,
            // which a comparison reports.
            Value::Time(_) => {
                self.receiver_handed_out(&object, prop);
                self.eval_args(&call.arguments);
                Value::Time(Rc::new(TimeLin::lost()))
            }
            Value::Reaching(alts) => {
                let alts = alts.clone();
                self.reaching_call(call, &alts)
            }
            Value::OneOf(alts) => {
                let alts = alts.clone();
                self.alternatives(call.span, &alts, |x, alt| match alt {
                    Value::Undefined | Value::Null => x.nullish_call(call),
                    alt => x.call_method(call, alt, object_expr, prop),
                })
            }
            Value::Namespace => {
                let data = self.p.data;
                match data.namespace_call(self, call, prop) {
                    Some(v) => v,
                    None => self.unknown_call(call, Some((object_expr, prop))),
                }
            }
            Value::Decimal(inner) => {
                let inner = (**inner).clone();
                self.decimal_method(call, inner, object_expr, prop)
            }
            Value::Name(_) if self.is_decimal_field(&object) => {
                self.decimal_method(call, object, object_expr, prop)
            }
            Value::Db(h) if !self.p.data.client_member(&self.p.schema, prop) => {
                let member = self.client_subclass_member(*h, prop);
                self.call_value(call, member)
            }
            Value::Db(h) => {
                let h = self.here(*h);
                let data = self.p.data;
                data.client_call(self, call, h, prop)
            }
            Value::AfterCommit(tx) => {
                let tx = *tx;
                let args = self.eval_args(&call.arguments);
                // A hook queued in a loop the transaction runs closes over
                // names that mean something only in that loop, and the loop
                // is gone when the hooks run (review round 2): not modeled.
                if self.loops > self.ambient_loops {
                    for arg in &args {
                        self.mark_value_sites(arg);
                    }
                    self.lost_queues.insert(tx);
                } else if prop == "push" && args.iter().all(|a| matches!(a, Value::Func(_))) {
                    for arg in args {
                        if let Value::Func(hook) = arg {
                            let ops = self.after_commit_run(&hook, call.span);
                            self.after_commit.entry(tx).or_default().push(ops);
                        }
                    }
                } else {
                    self.lost_queues.insert(tx);
                }
                Value::Unknown
            }
            Value::DbDynamic(_, model) => {
                let data = self.p.data;
                data.dynamic_call(self, call, *model)
            }
            Value::Func(f) if matches!(prop, "bind" | "call" | "apply") => {
                let f = f.clone();
                self.function_method(call, &f, prop)
            }
            Value::Delegate(h, model) => {
                let data = self.p.data;
                data.model_call(self, call, *h, *model, prop)
            }
            Value::Rows {
                bind,
                entity,
                has_status: true,
                nums,
            } if matches!(prop, "filter" | "some" | "every") => {
                let (bind, entity, nums) = (*bind, *entity, nums.clone());
                match self.row_predicate(call, bind, entity, nums) {
                    Some(states) => self.aggregate(prop, bind, entity, states),
                    None => self.unknown_call(call, Some((object_expr, prop))),
                }
            }
            Value::Array(items) if prop == "includes" => {
                let args = self.eval_args(&call.arguments);
                let states: Option<Vec<String>> = items
                    .iter()
                    .map(|i| i.as_str().map(str::to_owned))
                    .collect();
                match (args.first(), states) {
                    (Some(Value::Status(bind)), Some(states)) => Value::Cond(ICond::Status {
                        bind: *bind,
                        negated: false,
                        states: self.valid_states(*bind, &states),
                    }),
                    _ => Value::Cond(ICond::Opaque),
                }
            }
            Value::Unresolved(dep) => {
                let dep = dep.clone();
                self.eval_args(&call.arguments);
                if self.value_reaches_db(&object) {
                    self.call_havoc(call.span);
                    self.mark_implementations(&dep);
                    self.havoc_all(
                        call.span,
                        format!(
                            "calls `{}.{prop}` on an injected {}, and the extractor cannot tell which implementation runs: anything may happen to tracked rows here",
                            self.p.span_text(self.file(), object_expr.span()),
                            dep.name
                        ),
                    );
                }
                Value::Unknown
            }
            // `HANDLERS[key].handle()` by a key the table lacks (#66): the
            // receiver is `undefined` or a member of `Object.prototype`,
            // and neither has a method of a name no built-in has. It throws:
            // reading the method of `undefined` before the arguments run,
            // calling the `undefined` a built-in function lacks after.
            Value::Missing
                if !BUILTIN_MEMBERS.contains(&prop)
                    && !call.optional
                    && !strip_parens(&call.callee)
                        .as_member_expression()
                        .is_some_and(|m| m.optional()) =>
            {
                let site = self.site(call.span);
                let args = self.capture(|x| {
                    x.eval_args(&call.arguments);
                });
                if !args.is_empty() {
                    self.emit(IOp::If {
                        cond: ICond::Opaque,
                        site: site.clone(),
                        then: args,
                        otherwise: Vec::new(),
                    });
                }
                self.emit(IOp::Throw { site });
                Value::Unknown
            }
            Value::Instance(_) | Value::Class(_) | Value::Object(_) => {
                match self.member(&object, prop) {
                    f @ Value::Func(_) => self.call_value(call, f),
                    _ => {
                        self.receiver_handed_out(&object, prop);
                        self.unknown_call(call, Some((object_expr, prop)))
                    }
                }
            }
            _ => {
                self.receiver_handed_out(&object, prop);
                self.unknown_call(call, Some((object_expr, prop)))
            }
        }
    }

    /// A method the extractor does not follow runs with the object it is
    /// called on as `this`, and may change it (a method stored on a read:
    /// `row.patch = ...; row.patch()`), unless it is a built-in one that
    /// only reads and no code assigns a property of that name.
    fn receiver_handed_out(&mut self, object: &Value<'a>, prop: &str) {
        const READS_ONLY: [&str; 20] = [
            "at",
            "charAt",
            "concat",
            "endsWith",
            "getTime",
            "includes",
            "indexOf",
            "join",
            "lastIndexOf",
            "localeCompare",
            "padEnd",
            "padStart",
            "slice",
            "split",
            "startsWith",
            "toFixed",
            "toISOString",
            "toLowerCase",
            "toString",
            "toUpperCase",
        ];
        if READS_ONLY.contains(&prop) && !self.writes.writes(prop) {
            return;
        }
        if matches!(
            object,
            Value::Row(_) | Value::Name(_) | Value::Object(_) | Value::Time(_)
        ) {
            self.make_dirty(object);
        }
    }

    /// The statuses a predicate handed to `filter`, `some` or `every` on the
    /// rows of `findMany` `list` holds for, when it reaches no database and
    /// tests nothing but the row's status (`(job) => job.status === RUNNING`).
    fn row_predicate(
        &mut self,
        call: &'a CallExpression<'a>,
        list: BindId,
        entity: usize,
        nums: Rc<BTreeSet<String>>,
    ) -> Option<Vec<String>> {
        let [arg] = call.arguments.as_slice() else {
            return None;
        };
        let f = match self.eval(arg.as_expression()?) {
            Value::Func(f) => f,
            _ => return None,
        };
        if self.value_reaches_db(&Value::Func(f.clone())) {
            return None;
        }
        let element = self.new_bind(
            BindKind::Element,
            Some(entity),
            Some("each".into()),
            Some(list),
        );
        let row = Value::Row(Rc::new(RowVal {
            bind: element,
            entity,
            row: ops::IRow::All,
            has_status: true,
            nums,
        }));
        let before = self.block.len();
        let result = self.call_func(&f, vec![row], call.span);
        if self.block.len() != before {
            self.block.truncate(before);
            return None;
        }
        let cond = self.to_cond(&result);
        predicate_states(&cond, element, &self.ents[entity].states)
    }

    /// `filter`, `some` or `every` with a predicate that holds on `states`.
    fn aggregate(&self, prop: &str, list: BindId, entity: usize, states: Vec<String>) -> Value<'a> {
        match prop {
            "filter" => Value::Filtered {
                list,
                states: Some(states),
            },
            "some" => Value::Cond(ICond::Some { list, states }),
            // Every row holds it: none holds its negation.
            _ => Value::Cond(
                ICond::Some {
                    list,
                    states: self.ents[entity]
                        .states
                        .iter()
                        .filter(|s| !states.contains(s))
                        .cloned()
                        .collect(),
                }
                .not(),
            ),
        }
    }

    fn call_value(&mut self, call: &'a CallExpression<'a>, f: Value<'a>) -> Value<'a> {
        match f {
            Value::Reaching(alts) => self.reaching_call(call, &alts),
            Value::OneOf(alts) => self.alternatives(call.span, &alts, |x, alt| match alt {
                Value::Undefined | Value::Null => x.nullish_call(call),
                alt => x.call_value(call, alt),
            }),
            Value::DbDynamic(_, model) => {
                let data = self.p.data;
                data.dynamic_call(self, call, model)
            }
            Value::IdGenerator => {
                self.eval_args(&call.arguments);
                Value::RandomId
            }
            Value::Func(func) => {
                self.call_resolved(call.span, func.key());
                if let Some(wrapper) = self.wrapper_name(func.name.as_deref()) {
                    return self.wrapper_call(call, func, wrapper);
                }
                if self.ambient.is_none()
                    && self
                        .ambient_pending
                        .as_ref()
                        .is_some_and(|(work, _)| work.key() == func.key())
                {
                    // The ambient wrapper's own body runs its callback
                    // outside a transaction only to join one already
                    // open, and none is.
                    self.eval_args(&call.arguments);
                    return Value::Unknown;
                }
                let args = self.eval_args(&call.arguments);
                self.call_func(&func, args, call.span)
            }
            _ => {
                let callee_name = strip_parens(&call.callee)
                    .get_identifier_reference()
                    .map(|id| id.name.as_str());
                if let Some(wrapper) = self.wrapper_name(callee_name) {
                    return self.external_wrapper_call(call, wrapper);
                }
                self.unknown_call(call, None)
            }
        }
    }

    /// Runs `run` once per value of a `OneOf`, each as an alternative: the
    /// IR gets an `if` with an opaque condition per alternative but the last.
    /// The result is one of the values the alternatives returned.
    pub(crate) fn alternatives(
        &mut self,
        span: Span,
        alts: &[Value<'a>],
        mut run: impl FnMut(&mut Self, Value<'a>) -> Value<'a>,
    ) -> Value<'a> {
        let site = self.site(span);
        let mut branches = Vec::new();
        let mut values = Vec::new();
        for alt in alts {
            let mut value = Value::Unknown;
            let ops = self.capture(|x| value = run(x, alt.clone()));
            branches.push(ops);
            values.push(value);
        }
        if branches.iter().any(|b| !b.is_empty()) {
            let mut acc = branches.pop().unwrap_or_default();
            while let Some(then) = branches.pop() {
                acc = vec![IOp::If {
                    cond: ICond::Opaque,
                    site: site.clone(),
                    then,
                    otherwise: acc,
                }];
            }
            self.block.extend(acc);
        }
        let mut values = values.into_iter();
        let first = values.next().unwrap_or(Value::Unknown);
        values.fold(first, |acc, v| self.merge(acc, v))
    }

    /// The alternative of a `OneOf` callee (or receiver) that is `undefined`
    /// or `null`. Reading a method of it throws before the arguments run,
    /// calling it throws after; an optional call anywhere earlier in its
    /// chain (`get?.().run()`) skips it all. The IR takes each: it throws
    /// at once, or nothing runs, or the arguments run and then it throws
    /// (#66 review). Its value, where the run goes on, is `undefined`.
    fn nullish_call(&mut self, call: &'a CallExpression<'a>) -> Value<'a> {
        let site = self.site(call.span);
        let args = self.capture(|x| {
            x.eval_args(&call.arguments);
        });
        let mut after_args = args;
        after_args.push(IOp::Throw { site: site.clone() });
        self.emit(IOp::If {
            cond: ICond::Opaque,
            site: site.clone(),
            then: vec![IOp::Throw { site: site.clone() }],
            otherwise: vec![IOp::If {
                cond: ICond::Opaque,
                site,
                then: after_args,
                otherwise: Vec::new(),
            }],
        });
        Value::Undefined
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

    /// Some value of a `OneOf`, unknown which, where the interpreter cannot
    /// keep them apart: as any other value chosen at run time.
    fn unsure(&mut self, alts: &Rc<Vec<Value<'a>>>) -> Value<'a> {
        let v = Value::Reaching(alts.clone());
        if self.value_reaches_db(&v) {
            v
        } else {
            Value::Unknown
        }
    }

    /// The configured transaction wrapper this function is, if any.
    fn wrapper_name(&self, name: Option<&str>) -> Option<String> {
        let name = name?;
        let last = name.rsplit('.').next().unwrap_or(name);
        self.p
            .config
            .transactions
            .wrappers
            .iter()
            .find(|w| w.as_str() == name || w.as_str() == last)
            .cloned()
    }

    /// Inlines a configured wrapper, then files the transaction it opened
    /// under the wrapper's call site.
    fn wrapper_call(
        &mut self,
        call: &'a CallExpression<'a>,
        func: Rc<Func<'a>>,
        wrapper: String,
    ) -> Value<'a> {
        let args = self.eval_args(&call.arguments);
        if let Some((at, work)) = self.ambient_callback(&args) {
            let Some(store) = self.ambient_shape_ok(&func, func.bound.len() + at) else {
                for arg in &call.arguments {
                    if let Some(e) = arg.as_expression() {
                        self.mark_sites(e);
                    }
                }
                self.mark_value_sites(&Value::Func(func.clone()));
                let params = match func.kind {
                    FuncKind::Function(f) => &f.params,
                    FuncKind::Arrow(a) => &a.params,
                };
                for init in params.items.iter().filter_map(|p| p.initializer.as_deref()) {
                    self.mark_sites(init);
                }
                self.havoc_all(
                    call.span,
                    format!("the ambient wrapper `{wrapper}` is not `if (store.getStore()) return work(); return client.<open a transaction>((tx) => store.run(tx, work), options);`, nor that with a context `{{ client: tx, queue }}` and the queue's hooks run after the commit: anything may happen to tracked rows here"),
                );
                return Value::Unknown;
            };
            return self.ambient_wrapper_call(call, &func, args, &work, wrapper, store);
        }
        let start = self.block.len();
        let value = self.call_func(&func, args, call.span);
        let site = self.site(call.span);
        let opened: Vec<usize> = (start..self.block.len())
            .filter(|&i| matches!(self.block[i], IOp::Tx { .. }))
            .collect();
        if let [index] = opened.as_slice()
            && let IOp::Tx {
                site: tx_site,
                wrapper: tx_wrapper,
                ..
            } = &mut self.block[*index]
        {
            *tx_site = site;
            *tx_wrapper = Some(wrapper);
        }
        value
    }

    /// The callback of a call to a configured wrapper that is ambient: the
    /// project names ambient clients, and the callback takes no client.
    fn ambient_callback(&self, args: &[Value<'a>]) -> Option<(usize, Rc<Func<'a>>)> {
        if self.p.config.transactions.ambient.is_empty() {
            return None;
        }
        args.iter().enumerate().find_map(|(i, a)| match a {
            Value::Func(f) => {
                let params = match f.kind {
                    FuncKind::Function(func) => &func.params,
                    FuncKind::Arrow(arrow) => &arrow.params,
                };
                (params.items.is_empty() && params.rest.is_none()).then(|| (i, f.clone()))
            }
            _ => None,
        })
    }

    /// Whether `func` is an ambient wrapper in a shape modeled
    /// (`ambient_shape`), with its `work` parameter never reassigned and every
    /// `<store>` receiver one `new AsyncLocalStorage()` kept as a constant
    /// (the store the ambient clients read, which `anabasis.toml` vouches
    /// for): a module constant, or the static field of a helper class
    /// (`StoreRef`). The store gives what `getStore()` returns inside the
    /// transaction.
    fn ambient_shape_ok(&mut self, func: &Rc<Func<'a>>, work_at: usize) -> Option<AmbientStore> {
        let shape = ambient_shape(func, work_at, self.p.data)?;
        let file = func.file;
        let semantic = &self.p.files[file].semantic;
        let scoping = semantic.scoping();
        // `work` appears only where the shape put it: the join's `work()`
        // and `run`'s argument, nowhere else (an option, the receiver, an
        // assignment, a default parameter). The queue appears only in the
        // context and the loop, the result only where it is returned, and
        // the hook only where the loop calls it.
        let work = shape.work?;
        let uses = |symbol: SymbolId| scoping.get_resolved_reference_ids(symbol).len();
        if uses(work) != shape.stores.len()
            || shape
                .queue
                .as_ref()
                .is_some_and(|q| uses(q.symbol) != 2 || uses(q.hook) != 1)
            || shape.result.is_some_and(|r| uses(r) != 1)
        {
            return None;
        }
        // One store, declared once (here or in a module this file imports,
        // maybe through a barrel) and never reassigned, read only by
        // `getStore()` and entered only by this shape's `run`, wherever it
        // is imported: no other code (an interceptor, another wrapper) can
        // put a transaction in it, or anything else.
        let decls: Vec<Option<StoreRef>> = shape
            .stores
            .iter()
            .map(|s| self.store_ref(file, *s))
            .collect();
        let Some(Some(store)) = decls.first().cloned() else {
            return None;
        };
        if decls.iter().any(|d| d.as_ref() != Some(&store))
            || self.is_mutated(store.owner.0, store.owner.1)
            || !self.store_decl_ok(&store)
        {
            return None;
        }
        let context_ok =
            |sem: &oxc_semantic::Semantic<'_>, call| match (&shape.client_key, &shape.queue) {
                (Some(client), Some(queue)) => context_use_ok(sem, call, client, &queue.key, 0),
                _ => true,
            };
        let run_at = shape.stores.last()?.id().span;
        let owner = store.owner;
        let class_span = class_decl(&self.p.files[owner.0].semantic, owner.1).map(|c| c.span);
        let references = self.module_references(owner.0, owner.1)?;
        for (at, node) in references {
            let semantic = &self.p.files[at].semantic;
            let nodes = semantic.nodes();
            let id_span = nodes.kind(node).span();
            let member = nodes.parent_id(node);
            let oxc_ast::AstKind::StaticMemberExpression(m) = nodes.kind(member) else {
                return None;
            };
            if m.object.span() != id_span {
                return None;
            }
            // The `<store>.<method>` member: the constant's, or the class
            // field's (`<class>.<field>.<method>`); else a helper call.
            let store_member = match &store.field {
                None => member,
                Some(field) if m.property.name == field.as_str() => {
                    let outer = nodes.parent_id(member);
                    match nodes.kind(outer) {
                        oxc_ast::AstKind::StaticMemberExpression(o)
                            if o.object.span() == m.span =>
                        {
                            outer
                        }
                        _ => return None,
                    }
                }
                Some(field) => {
                    // `<class>.<helper>()`: the store's `getStore()`.
                    let call = nodes.parent_id(member);
                    let oxc_ast::AstKind::CallExpression(c) = nodes.kind(call) else {
                        return None;
                    };
                    if c.callee.span() != m.span
                        || !c.arguments.is_empty()
                        || self.store_helper(owner, &m.property.name).as_ref() != Some(field)
                        || !context_ok(semantic, call)
                    {
                        return None;
                    }
                    continue;
                }
            };
            let oxc_ast::AstKind::StaticMemberExpression(sm) = nodes.kind(store_member) else {
                return None;
            };
            let call = nodes.parent_id(store_member);
            let oxc_ast::AstKind::CallExpression(c) = nodes.kind(call) else {
                return None;
            };
            if c.callee.span() != sm.span {
                return None;
            }
            let allowed = match sm.property.name.as_str() {
                // Inside the class, a helper's own `return
                // <class>.<field>.getStore()` (`store_decl_ok` leaves no other
                // code there): its value is checked where the helper is called.
                "getStore" => {
                    c.arguments.is_empty()
                        && ((at == owner.0
                            && class_span.is_some_and(|s| s.contains_inclusive(c.span)))
                            || context_ok(semantic, call))
                }
                "run" => at == file && id_span == run_at,
                _ => false,
            };
            if !allowed {
                return None;
            }
        }
        Some(AmbientStore {
            store,
            joins: shape.joins,
            client_key: shape.client_key,
            queue_key: shape.queue.map(|q| q.key),
        })
    }

    /// The store a receiver of the wrapper's body names.
    fn store_ref(&self, file: FileId, receiver: StoreExpr<'_, 'a>) -> Option<StoreRef> {
        let owner = self.declaration_through_barrels(file, receiver.id())?;
        let field = match receiver {
            StoreExpr::Const(_) => None,
            StoreExpr::Field(_, field) => Some(field.to_owned()),
            StoreExpr::Helper(_, helper) => Some(self.store_helper(owner, helper)?),
        };
        Some(StoreRef { owner, field })
    }

    /// The field whose `getStore()` the static method `name` of the class
    /// `owner` returns, when that is all it does.
    fn store_helper(&self, owner: (FileId, SymbolId), name: &str) -> Option<String> {
        let semantic = &self.p.files[owner.0].semantic;
        class_decl(semantic, owner.1)?
            .body
            .body
            .iter()
            .find_map(|e| match e {
                ClassElement::MethodDefinition(m) if m.key.is_specific_static_name(name) => {
                    helper_field(m, semantic, owner.1)
                }
                _ => None,
            })
    }

    /// Whether a store is declared as `new AsyncLocalStorage()` (from
    /// `node:async_hooks`) and nothing else can reach it: a module binding,
    /// or the static field of a helper class with no decorator and no
    /// parent, whose other members are only helpers returning the field's
    /// `getStore()` (and an empty constructor).
    fn store_decl_ok(&self, store: &StoreRef) -> bool {
        let (file, symbol) = store.owner;
        let semantic = &self.p.files[file].semantic;
        // A second declaration of the name (a merged `namespace`) may add
        // or replace members the first one does not show.
        if semantic.scoping().symbol_redeclarations(symbol).len() > 1 {
            return false;
        }
        let Some(field) = &store.field else {
            return matches!(semantic.symbol_declaration(symbol).kind(),
                oxc_ast::AstKind::VariableDeclarator(d) if self.is_new_store(file, d.init.as_ref()));
        };
        let Some(class) = class_decl(semantic, symbol) else {
            return false;
        };
        if !class.decorators.is_empty() || class.heritage.is_some() {
            return false;
        }
        let mut fields = 0;
        for element in &class.body.body {
            let ok = match element {
                ClassElement::PropertyDefinition(p) => {
                    fields += 1;
                    p.r#static
                        && !p.declare
                        && p.decorators.is_empty()
                        && p.key.is_specific_static_name(field)
                        && self.is_new_store(file, p.value.as_ref())
                }
                ClassElement::MethodDefinition(m)
                    if m.kind == MethodDefinitionKind::Constructor =>
                {
                    m.value.params.items.is_empty()
                        && m.value.params.rest.is_none()
                        && m.decorators.is_empty()
                        && m.value
                            .body
                            .as_ref()
                            .is_some_and(|b| b.statements.is_empty())
                }
                ClassElement::MethodDefinition(m) => {
                    helper_field(m, semantic, symbol).as_ref() == Some(field)
                }
                _ => false,
            };
            if !ok {
                return false;
            }
        }
        fields == 1
    }

    /// `new AsyncLocalStorage()`, imported from `node:async_hooks`.
    fn is_new_store(&self, file: FileId, init: Option<&Expression<'a>>) -> bool {
        let Some(Expression::NewExpression(n)) = init.map(strip_parens) else {
            return false;
        };
        // `new AsyncLocalStorage({ defaultValue })` is never empty.
        let Expression::Identifier(c) = strip_parens(&n.callee) else {
            return false;
        };
        if !n.arguments.is_empty() {
            return false;
        }
        self.symbol_of(file, c)
            .and_then(|s| self.p.files[file].imports.get(&s))
            .is_some_and(|import| {
                matches!(
                    import.specifier.as_str(),
                    "node:async_hooks" | "async_hooks"
                ) && import.name == ImportName::Named("AsyncLocalStorage".into())
            })
    }

    /// Every value reference to the module binding `symbol` of `file`, in it
    /// and through every import of it, re-exports (barrel files) followed;
    /// `None` when some may escape this list (a namespace import or
    /// re-export, a load by `import()`, a direct `eval`).
    fn module_references(
        &self,
        file: FileId,
        symbol: SymbolId,
    ) -> Option<Vec<(FileId, oxc_semantic::NodeId)>> {
        let scoping = self.p.files[file].semantic.scoping();
        if scoping.symbol_scope_id(symbol) != scoping.root_scope_id()
            || super::escape::loads_unseen(self.p, file)
        {
            return None;
        }
        // A type reference is gone at run time.
        let refs = |at: FileId, s: SymbolId| {
            self.p.files[at]
                .semantic
                .scoping()
                .get_resolved_references(s)
                .filter(|r| r.is_value())
                .map(move |r| (at, r.node_id()))
                .collect::<Vec<_>>()
        };
        let mut out = refs(file, symbol);
        // Each module that exports the binding, and under which name.
        let mut exported: Vec<(FileId, String)> = self.p.files[file]
            .exports
            .iter()
            .filter(|(_, e)| matches!(e, Export::Local(s) if *s == symbol))
            .map(|(n, _)| (file, n.clone()))
            .collect();
        let mut next = 0;
        while let Some((from, name)) = exported.get(next).cloned() {
            next += 1;
            if exported.len() > 64 || (from != file && super::escape::loads_unseen(self.p, from)) {
                return None;
            }
            for (other, source) in self.p.files.iter().enumerate() {
                let mut found = Vec::new();
                for (as_name, e) in &source.exports {
                    if let Export::From { specifier, name: n } = e
                        && self.p.resolve(other, specifier) == Some(from)
                    {
                        match n {
                            ImportName::Namespace => return None,
                            ImportName::Named(n) if *n == name => found.push(as_name.clone()),
                            ImportName::Default if name == "default" => found.push(as_name.clone()),
                            _ => {}
                        }
                    }
                }
                if name != "default"
                    && source
                        .star_exports
                        .iter()
                        .any(|s| self.p.resolve(other, s) == Some(from))
                {
                    found.push(name.clone());
                }
                for n in found {
                    if !exported.contains(&(other, n.clone())) {
                        exported.push((other, n));
                    }
                }
                for (local, import) in &source.imports {
                    if self.p.resolve(other, &import.specifier) != Some(from) {
                        continue;
                    }
                    let imported = match &import.name {
                        ImportName::Named(n) => n.as_str(),
                        ImportName::Default => "default",
                        ImportName::Namespace => return None,
                    };
                    if imported == name {
                        out.extend(refs(other, *local));
                    }
                }
            }
        }
        Some(out)
    }

    /// What `<store>.getStore()` returns here: inside the ambient
    /// transaction whose wrapper keeps its context in `<store>`, that
    /// context; `None` elsewhere (an unknown call, as before). `<store>` is
    /// the module constant, or `<class>.<field>` (`this.<field>` in the
    /// class's static helper).
    fn ambient_context(&self, receiver: &Expression<'a>) -> Option<Value<'a>> {
        let (store, tx) = self.ambient_ctx.as_ref()?;
        let here = match strip_parens(receiver) {
            Expression::Identifier(id) => StoreRef {
                owner: self.declaration_through_barrels(self.file(), id)?,
                field: None,
            },
            Expression::StaticMemberExpression(m) => {
                let owner = match strip_parens(&m.object) {
                    Expression::Identifier(id) => {
                        self.declaration_through_barrels(self.file(), id)?
                    }
                    Expression::ThisExpression(_) => match &self.frame().this {
                        Value::Class(c) => (c.file, c.class.id.as_ref()?.symbol_id.get()?),
                        _ => return None,
                    },
                    _ => return None,
                };
                StoreRef {
                    owner,
                    field: Some(m.property.name.as_str().to_owned()),
                }
            }
            _ => return None,
        };
        if here != store.store {
            return None;
        }
        // With a queue, every use of the context in the project is one the
        // shape check allowed (`context_uses_ok`): no alias, no write.
        Some(match &store.client_key {
            None => Value::Db(Handle::Tx(*tx)),
            Some(_) => Value::AmbientCtx(*tx),
        })
    }

    /// A property of the context `getStore()` returned inside the ambient
    /// transaction `tx`.
    fn ambient_member(&self, tx: u32, key: &str) -> Value<'a> {
        match &self.ambient_ctx {
            Some((store, id)) if *id == tx => {
                if store.client_key.as_deref() == Some(key) {
                    Value::Db(Handle::Tx(tx))
                } else if store.queue_key.as_deref() == Some(key) {
                    Value::AfterCommit(tx)
                } else {
                    Value::Unknown
                }
            }
            _ => Value::Unknown,
        }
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
    fn client_subclass_member(&mut self, h: Handle, key: &str) -> Value<'a> {
        let lost = || Value::Reaching(Rc::new(vec![Value::Db(h)]));
        if self.p.data.client_member(&self.p.schema, key) {
            return Value::Unknown;
        }
        if self.writes.writes_field(key) {
            return lost();
        }
        let mut found = Vec::new();
        for file in 0..self.p.files.len() {
            let classes: Vec<&'a oxc_ast::ast::Class<'a>> = self.p.files[file]
                .semantic
                .nodes()
                .iter()
                .filter_map(|n| match n.kind() {
                    oxc_ast::AstKind::Class(c) => Some(c),
                    _ => None,
                })
                .collect();
            for class in classes {
                let class = ClassRef { file, class };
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
                                || (m.kind == MethodDefinitionKind::Constructor
                                    && m.value.params.items.iter().any(|p| {
                                        p.has_modifier()
                                            && p.pattern
                                                .get_binding_identifier()
                                                .is_some_and(|id| id.name == key)
                                    }))
                        }
                        ClassElement::PropertyDefinition(p) => p.key.is_specific_static_name(key),
                        ClassElement::AccessorProperty(p) => p.key.is_specific_static_name(key),
                        ClassElement::TSIndexSignature(_) => true,
                        _ => false,
                    };
                    if named {
                        found.push((class, element));
                    }
                }
            }
        }
        let [(class, ClassElement::MethodDefinition(m))] = found.as_slice() else {
            return if found.is_empty() {
                Value::Unknown
            } else {
                lost()
            };
        };
        if m.r#static
            || m.kind != MethodDefinitionKind::Method
            || m.value.body.is_none()
            || self.field_written(key, *class)
        {
            return lost();
        }
        Value::Func(Rc::new(Func {
            bound: Vec::new(),
            file: class.file,
            kind: FuncKind::Function(&m.value),
            this: Value::Db(h),
            lexical_via: None,
            name: Some(format!("{}.{key}", class.name())),
            home: Some(*class),
        }))
    }

    /// An ambient wrapper: inside an open ambient transaction it joins it;
    /// otherwise its body opens one through the client, and `work` runs in
    /// it with ambient clients sent there. The body's other paths (the
    /// branch that joins a transaction already open, which cannot be taken
    /// here) and its throws and returns leave the IR when they reach no
    /// database statement: dropping them only adds behaviours.
    fn ambient_wrapper_call(
        &mut self,
        call: &'a CallExpression<'a>,
        func: &Rc<Func<'a>>,
        args: Vec<Value<'a>>,
        work: &Rc<Func<'a>>,
        wrapper: String,
        store: AmbientStore,
    ) -> Value<'a> {
        if self.ambient.is_some() {
            // Joining is only the store's own transaction: another store
            // is empty here, and the wrapper would open a second
            // transaction on its own connection.
            if store.joins
                && self
                    .ambient_ctx
                    .as_ref()
                    .is_some_and(|(s, _)| s.store == store.store)
            {
                return self.call_func(work, Vec::new(), call.span);
            }
            self.mark_value_sites(&Value::Func(work.clone()));
            self.havoc_all(
                call.span,
                format!("the ambient wrapper `{wrapper}` inside a transaction it does not join (another store, or no `getStore()` join): it opens a second one on its own connection, so anything may happen to tracked rows here"),
            );
            return Value::Unknown;
        }
        let has_queue = store.queue_key.is_some();
        let saved = self.ambient_pending.replace((work.clone(), false));
        let saved_depth = self.ambient_body_depth.replace(self.frames.len() + 1);
        let saved_store = self.ambient_store.replace(store);
        let saved_opened = self.ambient_opened.take();
        let mut value = Value::Unknown;
        let mut body = self.capture(|x| value = x.call_func(func, args, call.span));
        let opened = self.ambient_pending.as_ref().is_some_and(|(_, o)| *o);
        let tx = std::mem::replace(&mut self.ambient_opened, saved_opened);
        self.ambient_pending = saved;
        self.ambient_body_depth = saved_depth;
        self.ambient_store = saved_store;
        if !opened {
            self.block.append(&mut body);
            for arg in &call.arguments {
                if let Some(e) = arg.as_expression() {
                    self.mark_sites(e);
                }
            }
            self.havoc_all(
                call.span,
                format!("the ambient wrapper `{wrapper}` opens no transaction the extractor can follow: anything may happen to tracked rows here"),
            );
            return Value::Unknown;
        }
        let site = self.site(call.span);
        let mut havocs = false;
        match ops::only_transaction(body) {
            Ok(IOp::Tx {
                isolation, body, ..
            }) => {
                havocs = ops::has_havoc(&body);
                self.emit(IOp::Tx {
                    isolation,
                    wrapper: Some(wrapper.clone()),
                    site,
                    body,
                });
            }
            Ok(other) => self.emit(other),
            Err(mut body) => self.block.append(&mut body),
        }
        if has_queue && let Some(tx) = tx {
            self.after_commit_hooks(call, tx, havocs, &wrapper);
        }
        value
    }

    /// The hooks the transaction `tx` queued, run in order after it
    /// commits, outside it. Code the extractor does not follow inside the
    /// transaction (a havoc), or code it does not follow that got the queue,
    /// may have queued anything: then whatever runs after the commit is a
    /// havoc.
    fn after_commit_hooks(
        &mut self,
        call: &'a CallExpression<'a>,
        tx: u32,
        havocs: bool,
        wrapper: &str,
    ) {
        let hooks = self.after_commit.remove(&tx).unwrap_or_default();
        if self.lost_queues.remove(&tx) || havocs {
            self.havoc_all(
                call.span,
                format!("the hooks queued to run after the commit of `{wrapper}`'s transaction: code the extractor does not follow may have queued some, so anything may happen to tracked rows here"),
            );
            return;
        }
        // A hook may be queued under a condition or in a loop, so each runs
        // any number of times, in any order: one loop over the alternatives.
        let mut hooks: Vec<Vec<IOp>> = hooks.into_iter().filter(|h| !h.is_empty()).collect();
        let Some(mut body) = hooks.pop() else {
            return;
        };
        let site = self.site(call.span);
        while let Some(then) = hooks.pop() {
            body = vec![IOp::If {
                cond: ICond::Opaque,
                site: site.clone(),
                then,
                otherwise: body,
            }];
        }
        let bind = self.new_bind(BindKind::Element, None, Some("hook".to_owned()), None);
        self.clock += 1;
        self.emit(IOp::ForEach {
            source: None,
            bind,
            site,
            body,
        });
        self.clock += 1;
    }

    /// What a hook queued on an after-commit queue does, run where it is
    /// queued (the code it closes over is still in scope) as it will run:
    /// after the commit, outside every transaction.
    fn after_commit_run(&mut self, hook: &Rc<Func<'a>>, span: Span) -> Vec<IOp> {
        let saved = (
            self.ambient.take(),
            self.ambient_ctx.take(),
            self.ambient_store.take(),
            self.ambient_pending.take(),
            self.ambient_body_depth.take(),
            std::mem::take(&mut self.txs),
        );
        let ops = self.capture(|x| {
            x.call_func(hook, Vec::new(), span);
        });
        (
            self.ambient,
            self.ambient_ctx,
            self.ambient_store,
            self.ambient_pending,
            self.ambient_body_depth,
            self.txs,
        ) = saved;
        ops
    }

    /// The transaction an ambient wrapper's body opens: `work` runs in it,
    /// and ambient clients send their calls to it.
    pub(crate) fn ambient_transaction(
        &mut self,
        work: &Rc<Func<'a>>,
        isolation: Isolation,
        site: ops::Site,
        span: Span,
    ) -> Value<'a> {
        let id = self.fresh_id();
        self.txs.push(id);
        let saved = self.ambient.replace(id);
        let saved_loops = std::mem::replace(&mut self.ambient_loops, self.loops);
        let saved_ctx = match self.ambient_store.clone() {
            Some(store) => self.ambient_ctx.replace((store, id)),
            None => self.ambient_ctx.take(),
        };
        let mut value = Value::Unknown;
        let body = self.capture(|x| value = x.call_func(work, Vec::new(), span));
        self.ambient = saved;
        self.ambient_ctx = saved_ctx;
        self.ambient_loops = saved_loops;
        self.ambient_opened = Some(id);
        self.txs.pop();
        self.emit(IOp::Tx {
            isolation,
            wrapper: None,
            site,
            body,
        });
        value
    }

    /// A configured wrapper the extractor cannot read (a package): its
    /// callback runs in a transaction of unknown isolation.
    fn external_wrapper_call(
        &mut self,
        call: &'a CallExpression<'a>,
        wrapper: String,
    ) -> Value<'a> {
        let args = self.eval_args(&call.arguments);
        let Some(Value::Func(callback)) =
            args.iter().find(|a| matches!(a, Value::Func(_))).cloned()
        else {
            return self.unknown_call(call, None);
        };
        let site = self.site(call.span);
        self.run_transaction(
            &callback,
            Isolation::Unknown,
            Some(wrapper),
            site,
            call.span,
        )
    }

    pub(crate) fn call_func(
        &mut self,
        func: &Rc<Func<'a>>,
        args: Vec<Value<'a>>,
        span: Span,
    ) -> Value<'a> {
        // `void <call>`: the method's write summary stands for the call.
        if self.summarize_at == Some((self.file(), span))
            && let Some(summary) = self.detached_summary(func, &args, span)
        {
            let joined = self.summarized.get_or_insert_default();
            for (entity, fields) in summary {
                super::summary::join(joined, entity, fields);
            }
            return Value::Unknown;
        }
        let key = func.key();
        if self.frames.iter().any(|f| f.func == key) {
            if self.value_reaches_db(&Value::Func(func.clone())) {
                self.havoc_all(
                    span,
                    "a recursive call that reaches the database: anything may happen to tracked rows here",
                );
            }
            return Value::Unknown;
        }
        // The argument fields a promise counting the calls reads, as the IR
        // can name them when the call is made (the callee may change them).
        let counted_args = self.counted_calls(key).cloned().map(|decl| {
            let arg = args.first().cloned().unwrap_or(Value::Unknown);
            let vals: Vec<(String, IVal)> = decl
                .fields
                .iter()
                .map(|f| {
                    let v = path_value(&arg, std::slice::from_ref(f)).unwrap_or(Value::Unknown);
                    let iv = match &v {
                        Value::Num(n) if n.fract() == 0.0 && n.abs() < 1e15 => IVal::Int(*n as i64),
                        Value::Name(n) if !self.changed(n) && !self.dirty.contains(n) => {
                            IVal::Name(n.clone())
                        }
                        _ => IVal::Unknown,
                    };
                    (f.clone(), iv)
                })
                .collect();
            (decl.label, vals)
        });
        // The variable an answer to a provider lands in names its bind.
        let answer_hint = if self.answer_link(key).is_some() {
            self.pending_name.take()
        } else {
            None
        };
        let via = match &func.lexical_via {
            Some(via) => via.clone(),
            None => {
                let mut via = self.frame().via.to_vec();
                via.push(self.loc(span));
                Rc::new(via)
            }
        };
        let exit = self.fresh_id();
        self.frames.push(Frame {
            file: func.file,
            locals: HashMap::new(),
            this: func.this.clone(),
            via,
            exit,
            returns: Vec::new(),
            func: key,
            breakables: Vec::new(),
            home: func.home,
        });
        let args: Vec<Value<'a>> = func.bound.iter().cloned().chain(args).collect();
        let params = match func.kind {
            FuncKind::Function(f) => &f.params,
            FuncKind::Arrow(a) => &a.params,
        };
        for (i, param) in params.items.iter().enumerate() {
            let mut value = args.get(i).cloned().unwrap_or(Value::Undefined);
            if let Some(init) = &param.initializer {
                value = self.with_default(value, init);
            }
            if let Some(id) = param.pattern.get_binding_identifier()
                && let Some(symbol) = id.symbol_id.get()
                && self.written_through(func.file, symbol)
            {
                self.make_dirty(&value);
            }
            self.bind_pattern(&param.pattern, value);
        }
        if let Some(rest) = &params.rest {
            self.bind_pattern(&rest.rest.argument, Value::Unknown);
        }
        let ops = self.capture(|x| x.run_body(func.kind));
        let frame = self.frames.pop().expect("frame pushed above");
        let site = self.site(span);
        self.block.extend(ops::eliminate_exits(ops, exit, &site));
        let mut returns = frame.returns.into_iter();
        let first = returns.next().unwrap_or(Value::Undefined);
        let value = forget_random(returns.fold(first, |acc, v| self.merge(acc, v)));
        // A cut function returns any value; a database handle it returns is
        // kept, since "any value" is never one.
        if self.is_cut(key) && !self.value_reaches_db(&value) {
            return Value::Unknown;
        }
        // A call a promise counts is an event, after the function's own
        // statements, with the argument values it was called with.
        if let Some((target, vals)) = counted_args {
            let site = self.site(span);
            self.emit(IOp::Call {
                target,
                args: vals,
                site,
            });
        }
        // A function that asks a provider about a row returns its answer,
        // after its own statements.
        if let Some(link) = self.answer_link(key).cloned()
            && !self.value_reaches_db(&value)
        {
            let row = args
                .get(link.row.1.index)
                .and_then(|a| path_value(a, &link.row.1.path))
                .and_then(|v| super::value::name_of(&v));
            let base = answer_hint.unwrap_or_else(|| "answer".into());
            let bind = self.new_bind(BindKind::Answer, None, Some(base), None);
            let site = self.site(span);
            self.emit(IOp::Ask {
                provider: link.provider,
                row: super::ops::IRow::Unique {
                    field: link.row.0,
                    value: row,
                },
                bind,
                site,
            });
            return Value::Name(Name::bind(bind));
        }
        value
    }

    fn run_body(&mut self, kind: FuncKind<'a>) {
        match kind {
            FuncKind::Function(f) => {
                if let Some(body) = &f.body {
                    self.exec_block(&body.statements);
                    if !ends_with_exit(&body.statements) {
                        self.frame_mut().returns.push(Value::Undefined);
                    }
                }
            }
            FuncKind::Arrow(a) => self.run_arrow(a),
        }
    }

    pub(crate) fn run_arrow(&mut self, a: &'a ArrowFunctionExpression<'a>) {
        match &a.body {
            ArrowFunctionBody::FunctionBody(body) => {
                self.exec_block(&body.statements);
                if !ends_with_exit(&body.statements) {
                    self.frame_mut().returns.push(Value::Undefined);
                }
            }
            other => {
                let v = other.as_expression().map_or(Value::Unknown, |e| {
                    self.awaited = true;
                    self.eval(e)
                });
                self.frame_mut().returns.push(v);
            }
        }
    }

    /// A call the extractor cannot follow: harmless unless it can reach the
    /// database.
    pub(crate) fn unknown_call(
        &mut self,
        call: &'a CallExpression<'a>,
        member: Option<(&'a Expression<'a>, &str)>,
    ) -> Value<'a> {
        if let Some((object, prop)) = member {
            // A call of the data-access library on a client the extractor lost track of.
            let data = self.p.data;
            if let Some(v) = data.lost_call(self, call, object, prop) {
                return v;
            }
        }
        let args = self.eval_args(&call.arguments);
        // The callee counts too: `handlers[kind](id)` may run a closure that
        // writes, and a receiver may be a service the extractor lost track of.
        let callee_expr: &'a Expression<'a> = match member {
            Some((object, _)) => object,
            None => &call.callee,
        };
        self.note_lost_callee(&call.callee);
        let reaches = args.iter().any(|a| self.value_reaches_db(a))
            || self.expr_reaches_db(callee_expr, false);
        for arg in &args {
            self.make_dirty(arg);
        }
        let fragment = args.iter().any(contains_sql);
        if reaches {
            self.call_havoc(call.span);
            let callee = self.p.span_text(self.file(), call.callee.span()).to_owned();
            self.mark_sites(callee_expr);
            for arg in &call.arguments {
                if let Some(e) = arg.as_expression() {
                    self.mark_sites(e);
                }
            }
            self.havoc_all(
                call.span,
                format!(
                    "passes database access to `{callee}`, which the extractor cannot follow: anything may happen to tracked rows here"
                ),
            );
        }
        if fragment {
            // What it returns may be an SQL fragment built from them.
            return Value::Sql(Rc::new(Sql {
                text: String::new(),
                params: Vec::new(),
                dynamic: true,
            }));
        }
        Value::Unknown
    }

    /// `Promise.all([...])` and friends: the statements its arguments start run
    /// concurrently, in no fixed order.
    fn concurrent_call(&mut self, call: &'a CallExpression<'a>, prop: &str) -> Value<'a> {
        let mut args = Vec::new();
        let ops = self.capture(|x| {
            // The elements of a literal array are awaited by the combinator;
            // anything else follows the usual rule.
            args = match call.arguments.first() {
                Some(Argument::ArrayExpression(list)) if call.arguments.len() == 1 => {
                    let mut items = Vec::new();
                    for element in &list.elements {
                        match element.as_expression() {
                            Some(e) => {
                                x.awaited = true;
                                items.push(x.eval(e));
                            }
                            None => items.push(Value::Unknown),
                        }
                    }
                    vec![Value::Array(Rc::new(items))]
                }
                _ => x.eval_args(&call.arguments),
            };
        });
        // `race` and `any` settle while statements still run.
        let limit = if matches!(prop, "race" | "any") { 1 } else { 2 };
        if statements(&ops) >= limit {
            self.havoc_all(
                call.span,
                format!(
                    "database statements that run concurrently (`Promise.{prop}`): their order is not modeled, anything may happen to tracked rows here"
                ),
            );
        } else {
            self.block.extend(ops);
        }
        if args.iter().any(|a| self.value_reaches_db(a)) {
            self.havoc_all(
                call.span,
                format!(
                    "passes database access to `Promise.{prop}`, which the extractor cannot follow: anything may happen to tracked rows here"
                ),
            );
        }
        Value::Unknown
    }

    /// A call on a value chosen at run time that may reach the database.
    fn reaching_call(&mut self, call: &'a CallExpression<'a>, alts: &[Value<'a>]) -> Value<'a> {
        self.eval_args(&call.arguments);
        self.call_havoc(call.span);
        self.mark_sites(&call.callee);
        for alt in alts {
            self.mark_value_sites(alt);
        }
        self.havoc_all(
            call.span,
            "calls code the extractor cannot pin down (chosen at run time, or held by a parameter of an entry point of generic mode) that may reach the database: anything may happen to tracked rows here",
        );
        Value::Unknown
    }

    /// `f.bind(thisArg, ...)`, `f.call(thisArg, ...)`, `f.apply(thisArg, [...])`.
    fn function_method(
        &mut self,
        call: &'a CallExpression<'a>,
        f: &Rc<Func<'a>>,
        prop: &str,
    ) -> Value<'a> {
        let args = self.eval_args(&call.arguments);
        let this = match f.kind {
            FuncKind::Arrow(_) => f.this.clone(),
            FuncKind::Function(_) => args.first().cloned().unwrap_or(Value::Undefined),
        };
        let rest: Vec<Value<'a>> = args.iter().skip(1).cloned().collect();
        let mut bound = f.bound.clone();
        if prop == "bind" {
            bound.extend(rest.iter().cloned());
        }
        let rebound = Rc::new(Func {
            file: f.file,
            kind: f.kind,
            this,
            lexical_via: f.lexical_via.clone(),
            name: f.name.clone(),
            home: f.home,
            bound,
        });
        match prop {
            "bind" => Value::Func(rebound),
            "call" => self.call_func(&rebound, rest, call.span),
            _ => {
                let list = match args.get(1) {
                    Some(Value::Array(items)) => items.to_vec(),
                    _ => vec![Value::Unknown; 8],
                };
                self.call_func(&rebound, list, call.span)
            }
        }
    }

    /// `super.method(...)`: the parent of the class that declares the running method.
    fn super_call(&mut self, call: &'a CallExpression<'a>, prop: &str) -> Value<'a> {
        let home = self.frame().home;
        let parent = home.and_then(|home| self.super_class(home));
        let this = self.frame().this.clone();
        let mut class = parent;
        while let Some(c) = class {
            for element in &c.class.body.body {
                if let ClassElement::MethodDefinition(m) = element
                    && !m.r#static
                    && m.kind == MethodDefinitionKind::Method
                    && m.key.is_specific_static_name(prop)
                {
                    let f = Value::Func(Rc::new(Func {
                        file: c.file,
                        kind: FuncKind::Function(&m.value),
                        this,
                        lexical_via: None,
                        name: Some(format!("{}.{prop}", c.name())),
                        home: Some(c),
                        bound: Vec::new(),
                    }));
                    return self.call_value(call, f);
                }
            }
            class = self.super_class(c);
        }
        let reaches = match parent {
            Some(p) => {
                let this = self.frame().this.clone();
                self.parent_reaches_db(p, &this)
            }
            None => false,
        };
        self.eval_args(&call.arguments);
        if reaches {
            self.havoc_all(
                call.span,
                format!("`super.{prop}` the extractor cannot find: anything may happen to tracked rows here"),
            );
        }
        Value::Unknown
    }

    /// Whether `e` is the global `name` (not shadowed by a binding).
    fn is_global(&self, e: &Expression<'a>, name: &str) -> bool {
        match strip_parens(e) {
            Expression::Identifier(id) => {
                id.name == name && self.symbol_of(self.file(), id).is_none()
            }
            _ => false,
        }
    }

    pub(crate) fn run_transaction(
        &mut self,
        callback: &Rc<Func<'a>>,
        isolation: Isolation,
        wrapper: Option<String>,
        site: ops::Site,
        span: Span,
    ) -> Value<'a> {
        let id = self.fresh_id();
        self.txs.push(id);
        let mut value = Value::Unknown;
        let body =
            self.capture(|x| value = x.call_func(callback, vec![Value::Db(Handle::Tx(id))], span));
        self.txs.pop();
        self.emit(IOp::Tx {
            isolation,
            wrapper,
            site,
            body,
        });
        value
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
fn predicate_states(cond: &ICond, element: BindId, all: &[String]) -> Option<Vec<String>> {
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

fn ends_with_exit(stmts: &[Statement<'_>]) -> bool {
    matches!(
        stmts.last(),
        Some(Statement::ReturnStatement(_) | Statement::ThrowStatement(_))
    )
}

/// An injected dependency the container may leave out (`@Optional()`, or a
/// `?` on the parameter or field): it may also be `undefined` (#66 review).
fn maybe_absent(v: Value<'_>, optional: bool) -> Value<'_> {
    if !optional {
        return v;
    }
    match callee_set(&[v.clone(), Value::Undefined]) {
        Some(set) => set,
        // Too many providers to add `undefined` to: no set (review round 2).
        None if matches!(v, Value::OneOf(_)) => Value::Unknown,
        None => v,
    }
}

/// Whether `stmt` holds a `return` of the function it is in.
fn returns_in(stmt: &Statement<'_>) -> bool {
    use oxc_ast_visit::Visit;
    struct Find(bool);
    impl<'a> Visit<'a> for Find {
        fn visit_return_statement(&mut self, _: &oxc_ast::ast::ReturnStatement<'a>) {
            self.0 = true;
        }
        fn visit_function(&mut self, _: &Function<'a>, _: oxc_semantic::ScopeFlags) {}
        fn visit_arrow_function_expression(&mut self, _: &ArrowFunctionExpression<'a>) {}
        fn visit_class(&mut self, _: &oxc_ast::ast::Class<'a>) {}
    }
    let mut find = Find(false);
    find.visit_statement(stmt);
    find.0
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

/// What a key missing from a table may still find: the members of
/// `Object.prototype`, and those of the functions among them (`constructor`
/// is `Object`, with its static methods; the others have
/// `Function.prototype`'s).
const BUILTIN_MEMBERS: [&str; 43] = [
    "__defineGetter__",
    "__defineSetter__",
    "__lookupGetter__",
    "__lookupSetter__",
    "__proto__",
    "constructor",
    "hasOwnProperty",
    "isPrototypeOf",
    "propertyIsEnumerable",
    "toLocaleString",
    "toString",
    "valueOf",
    "apply",
    "arguments",
    "bind",
    "call",
    "caller",
    "length",
    "name",
    "prototype",
    "assign",
    "create",
    "defineProperties",
    "defineProperty",
    "entries",
    "freeze",
    "fromEntries",
    "getOwnPropertyDescriptor",
    "getOwnPropertyDescriptors",
    "getOwnPropertyNames",
    "getOwnPropertySymbols",
    "getPrototypeOf",
    "groupBy",
    "hasOwn",
    "is",
    "isExtensible",
    "isFrozen",
    "isSealed",
    "keys",
    "preventExtensions",
    "seal",
    "setPrototypeOf",
    "values",
];

/// Alternatives in a [`callee_set`] past this many are too many to follow:
/// the value stays one the code chose at run time (havoc when called).
const MAX_CALLEES: usize = 8;

/// The values a run-time choice among `values` may give, as one value: a
/// `OneOf` of every candidate, when each is exactly known (a project
/// function, instance, class or object literal, or a nullish value a
/// fallback replaces) and there are at most [`MAX_CALLEES`] of them. `None`
/// when one candidate is anything else: the set would leave out a target.
pub(crate) fn callee_set<'a>(values: &[Value<'a>]) -> Option<Value<'a>> {
    fn flatten<'a>(v: &Value<'a>, out: &mut Vec<Value<'a>>) -> bool {
        match v {
            Value::OneOf(alts) => alts.iter().all(|a| flatten(a, out)),
            // Not an object literal: a method of one is called with `this`
            // unknown (#66 review round 2); a table of them is split instead.
            Value::Func(_)
            | Value::Instance(_)
            | Value::Class(_)
            | Value::Undefined
            | Value::Null => {
                out.push(v.clone());
                true
            }
            _ => false,
        }
    }
    let mut flat = Vec::new();
    if !values.iter().all(|v| flatten(v, &mut flat)) {
        return None;
    }
    // Code to run: a function, an instance, a class, a strategy object.
    // A choice among data stays what it was.
    let code = |v: &Value<'_>| matches!(v, Value::Func(_) | Value::Instance(_) | Value::Class(_));
    if !flat.iter().any(code) {
        return None;
    }
    let set = one_of(flat);
    match &set {
        Value::OneOf(alts) if alts.len() > MAX_CALLEES => None,
        _ => Some(set),
    }
}

/// One of `values`: the value itself when there is one, else a `OneOf`.
fn one_of(mut values: Vec<Value<'_>>) -> Value<'_> {
    let mut distinct: Vec<Value<'_>> = Vec::new();
    let mut flat = Vec::new();
    for v in values.drain(..) {
        match v {
            Value::OneOf(alts) => flat.extend(alts.iter().cloned()),
            v => flat.push(v),
        }
    }
    for v in flat {
        if !distinct.iter().any(|d| d.same(&v)) {
            distinct.push(v);
        }
    }
    match distinct.len() {
        0 => Value::Unknown,
        1 => distinct.pop().unwrap_or(Value::Unknown),
        _ => Value::OneOf(Rc::new(distinct)),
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

fn contains_sql(v: &Value<'_>) -> bool {
    match v {
        Value::Sql(_) => true,
        Value::Object(o) => o.props.iter().any(|(_, v)| contains_sql(v)),
        Value::Array(items) => items.iter().any(contains_sql),
        _ => false,
    }
}

/// Statements in `ops`, counting a loop as many.
fn statements(ops: &[IOp]) -> usize {
    ops.iter()
        .map(|op| match op {
            IOp::If {
                then, otherwise, ..
            } => statements(then) + statements(otherwise),
            IOp::Block { body, .. } => statements(body),
            IOp::ForEach { body, .. } if !body.is_empty() => 2,
            IOp::Throw { .. } | IOp::Exit(_) | IOp::ForEach { .. } => 0,
            _ => 1,
        })
        .sum()
}

pub(crate) fn strip_parens<'b, 'a>(e: &'b Expression<'a>) -> &'b Expression<'a> {
    match e {
        Expression::ParenthesizedExpression(p) => strip_parens(&p.expression),
        Expression::TSAsExpression(t) => strip_parens(&t.expression),
        Expression::TSNonNullExpression(t) => strip_parens(&t.expression),
        Expression::TSSatisfiesExpression(t) => strip_parens(&t.expression),
        Expression::TSTypeAssertion(t) => strip_parens(&t.expression),
        other => other,
    }
}

pub(crate) fn constructor<'a>(class: ClassRef<'a>) -> Option<&'a Function<'a>> {
    class
        .class
        .body
        .body
        .iter()
        .find_map(|element| match element {
            ClassElement::MethodDefinition(m) if m.kind == MethodDefinitionKind::Constructor => {
                Some(&*m.value)
            }
            _ => None,
        })
}

fn name_hint(pattern: &BindingPattern<'_>) -> Option<String> {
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

/// The name of `object.name` or `object['name']`.
pub(crate) fn prop_name<'a>(m: &MemberExpression<'a>) -> Option<&'a str> {
    m.static_property_name().and_then(|s| s.as_str())
}

/// The static name of a property key.
pub(crate) fn key_name(key: &PropertyKey<'_>) -> Option<String> {
    key.static_name()
        .and_then(|n| n.into_cow_str())
        .map(|c| c.into_owned())
}

pub(crate) fn lower_first(name: &str) -> String {
    let mut chars = name.chars();
    match chars.next() {
        Some(first) => first.to_lowercase().chain(chars).collect(),
        None => String::new(),
    }
}

/// An ambient wrapper in a shape the extractor models: an optional
/// `if (<store>.getStore()) return work();` (joining a transaction already
/// open), then either `return <client>.<open a transaction>((tx) =>
/// <store>.run(tx, work), options?)`, or, with an after-commit queue,
/// `const <queue> = []; const <result> = await <client>.<open a
/// transaction>((tx) => <store>.run({ <client key>: tx, <queue key>:
/// <queue> }, work), options?); for (const <hook> of <queue>) await
/// <hook>(); return <result>;`, with `work` the parameter at `work_at`.
/// Gives the `work` parameter, the `<store>` receivers and the context's
/// parts, which the caller checks: one `AsyncLocalStorage`, and `work`,
/// `<queue>`, `<result>` and `<hook>` used nowhere else.
struct Shape<'b, 'a> {
    work: Option<SymbolId>,
    joins: bool,
    stores: Vec<StoreExpr<'b, 'a>>,
    client_key: Option<String>,
    queue: Option<Queue>,
    result: Option<SymbolId>,
}

struct Queue {
    symbol: SymbolId,
    hook: SymbolId,
    key: String,
}

/// Where an ambient wrapper's async-local store is declared: a module
/// binding (`const store = new AsyncLocalStorage()`), or the static `field`
/// of a helper class (`class TxContext { static readonly storage = new
/// AsyncLocalStorage(); }`), which is a module constant under a longer name
/// once nothing else in the class can reach it (#121).
#[derive(Clone, PartialEq, Eq)]
pub(crate) struct StoreRef {
    /// The binding: the store's, or the class's.
    owner: (FileId, SymbolId),
    field: Option<String>,
}

/// A receiver an ambient wrapper's body reaches its store through: the
/// store's binding (`store.run`), a static field of a helper class
/// (`TxContext.storage.run`), or, as a join's test, a static helper of that
/// class returning the field's `getStore()` (`TxContext.current()`).
#[derive(Clone, Copy)]
enum StoreExpr<'b, 'a> {
    Const(&'b IdentifierReference<'a>),
    Field(&'b IdentifierReference<'a>, &'b str),
    Helper(&'b IdentifierReference<'a>, &'b str),
}

impl<'b, 'a> StoreExpr<'b, 'a> {
    /// The binding it starts from.
    fn id(self) -> &'b IdentifierReference<'a> {
        match self {
            StoreExpr::Const(id) | StoreExpr::Field(id, _) | StoreExpr::Helper(id, _) => id,
        }
    }
}

/// The class a module binding declares.
fn class_decl<'a>(
    semantic: &oxc_semantic::Semantic<'a>,
    symbol: SymbolId,
) -> Option<&'a oxc_ast::ast::Class<'a>> {
    match semantic.symbol_declaration(symbol).kind() {
        oxc_ast::AstKind::Class(c) => Some(c),
        _ => None,
    }
}

/// The field of a static helper `static <name>() { return
/// <this or the class>.<field>.getStore(); }` of the class `class`.
fn helper_field(
    m: &oxc_ast::ast::MethodDefinition<'_>,
    semantic: &oxc_semantic::Semantic<'_>,
    class: SymbolId,
) -> Option<String> {
    // A decorator may replace the method with anything.
    if !m.r#static
        || !m.decorators.is_empty()
        || m.kind != MethodDefinitionKind::Method
        || m.value.r#async
        || m.value.generator
        || !m.value.params.items.is_empty()
        || m.value.params.rest.is_some()
    {
        return None;
    }
    let [Statement::ReturnStatement(r)] = m.value.body.as_ref()?.statements.as_slice() else {
        return None;
    };
    let Expression::CallExpression(c) = strip_parens(r.argument.as_ref()?) else {
        return None;
    };
    let Expression::StaticMemberExpression(get) = strip_parens(&c.callee) else {
        return None;
    };
    let Expression::StaticMemberExpression(field) = strip_parens(&get.object) else {
        return None;
    };
    let own = match strip_parens(&field.object) {
        Expression::ThisExpression(_) => true,
        Expression::Identifier(id) => {
            id.reference_id
                .get()
                .and_then(|r| semantic.scoping().get_reference(r).symbol_id())
                == Some(class)
        }
        _ => false,
    };
    (own && c.arguments.is_empty() && !c.optional && get.property.name == "getStore")
        .then(|| field.property.name.as_str().to_owned())
}

/// The async-local store an ambient wrapper keeps its context in, and the
/// context's shape: the transaction client itself (`client_key` none), or
/// an object with it under `client_key` and the after-commit queue under
/// `queue_key`.
#[derive(Clone)]
pub(crate) struct AmbientStore {
    store: StoreRef,
    /// The body joins an open transaction (`if (<store>.getStore()) return work();`).
    joins: bool,
    client_key: Option<String>,
    queue_key: Option<String>,
}

fn ambient_shape<'b, 'a>(
    func: &'b Func<'a>,
    work_at: usize,
    data: &dyn crate::adapter::DataAccess,
) -> Option<Shape<'b, 'a>> {
    let (params, body) = match func.kind {
        FuncKind::Function(f) => (&f.params, Body::Stmts(&f.body.as_ref()?.statements)),
        FuncKind::Arrow(a) => (&a.params, Body::of_arrow(&a.body)),
    };
    let id = params
        .items
        .get(work_at)?
        .pattern
        .get_binding_identifier()?;
    let work = id.name.as_str();
    let mut stores = Vec::new();
    let mut shape = Shape {
        work: id.symbol_id.get(),
        joins: false,
        stores: Vec::new(),
        client_key: None,
        queue: None,
        result: None,
    };
    let stmts = match body {
        Body::Expr(e) => {
            let (store, _) = store_transaction(e, work, None, data)?;
            stores.push(store);
            shape.stores = stores;
            return Some(shape);
        }
        Body::Stmts(stmts) => stmts,
    };
    let rest = match stmts.split_first() {
        Some((join @ Statement::IfStatement(_), rest)) if !rest.is_empty() => {
            stores.push(join_store(join, work)?);
            shape.joins = true;
            rest
        }
        _ => stmts,
    };
    match rest {
        [Statement::ReturnStatement(r)] => {
            let (store, _) = store_transaction(r.argument.as_ref()?, work, None, data)?;
            stores.push(store);
        }
        [queue, result, hooks, Statement::ReturnStatement(r)] => {
            let (queue_id, queue_init) = const_binding(queue)?;
            if !matches!(strip_parens(queue_init?), Expression::ArrayExpression(a) if a.elements.is_empty())
            {
                return None;
            }
            let (result_id, result_init) = const_binding(result)?;
            let queue_name = queue_id.name.as_str();
            let (store, context) = store_transaction(result_init?, work, Some(queue_name), data)?;
            stores.push(store);
            let (client_key, queue_key) = context?;
            let hook = hooks_loop(hooks, queue_name)?;
            if !matches!(r.argument.as_ref().map(strip_parens), Some(Expression::Identifier(i)) if i.name == result_id.name)
            {
                return None;
            }
            shape.client_key = Some(client_key);
            shape.queue = Some(Queue {
                symbol: queue_id.symbol_id.get()?,
                hook: hook.symbol_id.get()?,
                key: queue_key,
            });
            shape.result = Some(result_id.symbol_id.get()?);
        }
        _ => return None,
    }
    shape.stores = stores;
    Some(shape)
}

/// `const <name> = <init>;`, one plain binding.
fn const_binding<'b, 'a>(
    stmt: &'b Statement<'a>,
) -> Option<(
    &'b oxc_ast::ast::BindingIdentifier<'a>,
    Option<&'b Expression<'a>>,
)> {
    let Statement::VariableDeclaration(d) = stmt else {
        return None;
    };
    let [decl] = d.declarations.as_slice() else {
        return None;
    };
    if d.kind != oxc_ast::ast::VariableDeclarationKind::Const {
        return None;
    }
    let BindingPattern::BindingIdentifier(id) = &decl.id else {
        return None;
    };
    Some((id, decl.init.as_ref()))
}

/// `for (const <hook> of <queue>) await <hook>();`: the hook.
fn hooks_loop<'b, 'a>(
    stmt: &'b Statement<'a>,
    queue: &str,
) -> Option<&'b oxc_ast::ast::BindingIdentifier<'a>> {
    let Statement::ForOfStatement(f) = stmt else {
        return None;
    };
    if f.r#await || !matches!(strip_parens(&f.right), Expression::Identifier(q) if q.name == queue)
    {
        return None;
    }
    let oxc_ast::ast::ForStatementLeft::VariableDeclaration(d) = &f.left else {
        return None;
    };
    let [decl] = d.declarations.as_slice() else {
        return None;
    };
    let BindingPattern::BindingIdentifier(hook) = &decl.id else {
        return None;
    };
    let body = match &f.body {
        Statement::BlockStatement(b) => match b.body.as_slice() {
            [only] => only,
            _ => return None,
        },
        other => other,
    };
    let Statement::ExpressionStatement(e) = body else {
        return None;
    };
    (matches!(strip_parens(&e.expression), Expression::AwaitExpression(_))
        && is_call_of(&e.expression, hook.name.as_str()))
    .then_some(hook)
}

/// A function's body: statements, or the expression an arrow returns.
enum Body<'b, 'a> {
    Stmts(&'b [Statement<'a>]),
    Expr(&'b Expression<'a>),
}

impl<'b, 'a> Body<'b, 'a> {
    fn of_arrow(body: &'b ArrowFunctionBody<'a>) -> Self {
        match body {
            ArrowFunctionBody::FunctionBody(b) => Body::Stmts(&b.statements),
            other => match other.as_expression() {
                Some(e) => Body::Expr(e),
                None => Body::Stmts(&[]),
            },
        }
    }

    /// The one value it returns, when that is all it does.
    fn only_return(&self) -> Option<&'b Expression<'a>> {
        match self {
            Body::Expr(e) => Some(e),
            Body::Stmts([Statement::ReturnStatement(r)]) => r.argument.as_ref(),
            Body::Stmts(_) => None,
        }
    }
}

fn unwrap_await<'b, 'a>(e: &'b Expression<'a>) -> &'b Expression<'a> {
    match strip_parens(e) {
        Expression::AwaitExpression(a) => unwrap_await(&a.argument),
        other => other,
    }
}

/// Functions of known packages that return a random id (time-ordered ones
/// included: their random part is what no other run can guess). Name-based
/// UUIDs (`v3`, `v5`) and time-only ones (`v1`, `v6`) are not.
fn is_id_generator(specifier: &str, name: &str) -> bool {
    matches!(
        (specifier, name),
        ("uuid", "v4" | "v7")
            | ("node:crypto" | "crypto", "randomUUID")
            | ("nanoid", "nanoid")
            | ("ulid", "ulid")
            | ("@paralleldrive/cuid2", "createId")
    )
}

/// `v` with every random id it holds (`uuidv7()`) made an ordinary unknown
/// value: one the code may hand on before a create writes it.
fn forget_random(v: Value<'_>) -> Value<'_> {
    match v {
        Value::RandomId => Value::Unknown,
        Value::Object(o) if o.props.iter().any(|(_, v)| holds_random(v)) => {
            let mut o = (*o).clone();
            o.props = o
                .props
                .into_iter()
                .map(|(k, v)| (k, forget_random(v)))
                .collect();
            Value::Object(Rc::new(o))
        }
        Value::Array(items) if items.iter().any(holds_random) => {
            Value::Array(Rc::new(items.iter().cloned().map(forget_random).collect()))
        }
        other => other,
    }
}

/// `work()`, awaited or not.
fn is_call_of(e: &Expression<'_>, work: &str) -> bool {
    matches!(unwrap_await(e), Expression::CallExpression(c)
        if c.arguments.is_empty()
            && matches!(strip_parens(&c.callee), Expression::Identifier(id) if id.name == work))
}

/// `<store>.<method>(...)` with `<store>` a plain identifier or a static
/// field of one (`TxContext.storage`): the call and the receiver.
fn store_call<'b, 'a>(
    e: &'b Expression<'a>,
    method: &str,
) -> Option<(&'b CallExpression<'a>, StoreExpr<'b, 'a>)> {
    let Expression::CallExpression(c) = unwrap_await(e) else {
        return None;
    };
    let member = strip_parens(&c.callee).as_member_expression()?;
    if prop_name(member) != Some(method) {
        return None;
    }
    match strip_parens(member.object()) {
        Expression::Identifier(id) => Some((c, StoreExpr::Const(id))),
        Expression::StaticMemberExpression(f) => match strip_parens(&f.object) {
            Expression::Identifier(id) => Some((c, StoreExpr::Field(id, f.property.name.as_str()))),
            _ => None,
        },
        _ => None,
    }
}

/// Whether the context `<store>.getStore()` gives at `node` (the call, or a
/// reference to a `const` holding it) is only tested (`if (ctx)`, `!ctx`),
/// read for its transaction client (never written), or used to queue a hook
/// (`ctx.<queue>.push(...)`): then the extractor sees every hook queued and
/// nothing replaces the client or the queue (#98).
fn context_use_ok(
    sem: &oxc_semantic::Semantic<'_>,
    node: oxc_semantic::NodeId,
    client: &str,
    queue: &str,
    depth: u32,
) -> bool {
    use oxc_ast::AstKind;
    let nodes = sem.nodes();
    // Parentheses, `!` assertions and `?.` chains wrap the value as is.
    let mut node = node;
    let mut parent = nodes.parent_id(node);
    while matches!(
        nodes.kind(parent),
        AstKind::ParenthesizedExpression(_)
            | AstKind::TSNonNullExpression(_)
            | AstKind::ChainExpression(_)
    ) {
        node = parent;
        parent = nodes.parent_id(node);
    }
    let span = nodes.kind(node).span();
    match nodes.kind(parent) {
        AstKind::IfStatement(i) => i.test.span() == span,
        AstKind::UnaryExpression(u) => u.operator == UnaryOperator::LogicalNot,
        AstKind::StaticMemberExpression(m) if m.object.span() == span => {
            let key = m.property.name.as_str();
            let written = matches!(
                nodes.parent_kind(parent),
                AstKind::AssignmentExpression(_)
                    | AstKind::UpdateExpression(_)
                    | AstKind::ArrayAssignmentTarget(_)
                    | AstKind::ObjectAssignmentTarget(_)
                    | AstKind::AssignmentTargetRest(_)
                    | AstKind::AssignmentTargetWithDefault(_)
                    | AstKind::AssignmentTargetPropertyProperty(_)
                    | AstKind::ForInStatement(_)
                    | AstKind::ForOfStatement(_)
            ) || matches!(nodes.parent_kind(parent), AstKind::UnaryExpression(u) if u.operator == UnaryOperator::Delete);
            if key == client {
                return !written;
            }
            if key != queue || written {
                return false;
            }
            let push = nodes.parent_id(parent);
            matches!(nodes.kind(push), AstKind::StaticMemberExpression(p)
                if p.property.name == "push" && p.object.span() == m.span)
                && matches!(nodes.parent_kind(push), AstKind::CallExpression(c)
                    if c.callee.span() == nodes.kind(push).span())
        }
        AstKind::VariableDeclarator(d)
            if depth == 0 && d.init.as_ref().is_some_and(|i| i.span() == span) =>
        {
            let BindingPattern::BindingIdentifier(id) = &d.id else {
                return false;
            };
            let Some(symbol) = id.symbol_id.get() else {
                return false;
            };
            !sem.scoping().symbol_is_mutated(symbol)
                && sem
                    .scoping()
                    .get_resolved_references(symbol)
                    .all(|r| context_use_ok(sem, r.node_id(), client, queue, depth + 1))
        }
        _ => false,
    }
}

/// `if (<store>.getStore()) return work();`, or `if (<class>.<helper>())`
/// with a static helper of the store's class: the store.
fn join_store<'b, 'a>(stmt: &'b Statement<'a>, work: &str) -> Option<StoreExpr<'b, 'a>> {
    let Statement::IfStatement(s) = stmt else {
        return None;
    };
    let (call, store) = store_call(&s.test, "getStore").or_else(|| {
        let Expression::CallExpression(c) = strip_parens(&s.test) else {
            return None;
        };
        let Expression::StaticMemberExpression(m) = strip_parens(&c.callee) else {
            return None;
        };
        match strip_parens(&m.object) {
            Expression::Identifier(id) => {
                Some((&**c, StoreExpr::Helper(id, m.property.name.as_str())))
            }
            _ => None,
        }
    })?;
    let body = match &s.consequent {
        Statement::BlockStatement(b) => match b.body.as_slice() {
            [only] => only,
            _ => return None,
        },
        other => other,
    };
    let returns_work = matches!(body, Statement::ReturnStatement(r)
        if r.argument.as_ref().is_some_and(|e| is_call_of(e, work)));
    (call.arguments.is_empty() && s.alternate.is_none() && returns_work).then_some(store)
}

/// `<client>.<open a transaction>((tx) => <store>.run(<context>, work),
/// options?)`, the opening method being the data-access adapter's: the
/// store, and the context's keys. The context is `tx` itself when there is
/// no `queue` (keys `None`), else `{ <client key>: tx, <queue key>: queue }`.
fn store_transaction<'b, 'a>(
    e: &'b Expression<'a>,
    work: &str,
    queue: Option<&str>,
    data: &dyn crate::adapter::DataAccess,
) -> Option<(StoreExpr<'b, 'a>, Option<(String, String)>)> {
    let Expression::CallExpression(call) = unwrap_await(e) else {
        return None;
    };
    let member = strip_parens(&call.callee).as_member_expression()?;
    if !prop_name(member).is_some_and(|m| data.opens_transaction(m))
        || call.arguments.is_empty()
        || call.arguments.len() > 2
    {
        return None;
    }
    let (params, body) = match &call.arguments[0] {
        Argument::ArrowFunctionExpression(a) => (&a.params, Body::of_arrow(&a.body)),
        Argument::FunctionExpression(f) => (&f.params, Body::Stmts(&f.body.as_ref()?.statements)),
        _ => return None,
    };
    let [param] = params.items.as_slice() else {
        return None;
    };
    let tx = param.pattern.get_binding_identifier()?.name.as_str();
    let (run, store) = store_call(body.only_return()?, "run")?;
    let [context, Argument::Identifier(w)] = run.arguments.as_slice() else {
        return None;
    };
    if w.name != work {
        return None;
    }
    let ident = |e: &Expression<'_>, name: &str| matches!(strip_parens(e), Expression::Identifier(i) if i.name == name);
    let Some(queue) = queue else {
        return matches!(context, Argument::Identifier(a) if a.name == tx).then_some((store, None));
    };
    let Argument::ObjectExpression(o) = context else {
        return None;
    };
    let mut client_key = None;
    let mut queue_key = None;
    for prop in &o.properties {
        let ObjectPropertyKind::ObjectProperty(p) = prop else {
            return None;
        };
        let key = key_name(&p.key)?;
        if ident(&p.value, tx) && client_key.is_none() {
            client_key = Some(key);
        } else if ident(&p.value, queue) && queue_key.is_none() {
            queue_key = Some(key);
        } else {
            return None;
        }
    }
    Some((store, Some((client_key?, queue_key?))))
}

/// Whether `stmts` declare a `var` (outside nested functions): it outlives
/// the block, holding its initial value or `undefined`.
fn declares_var(stmts: &[Statement<'_>]) -> bool {
    struct Vars(bool);
    impl<'a> oxc_ast_visit::Visit<'a> for Vars {
        fn visit_variable_declaration(&mut self, it: &VariableDeclaration<'a>) {
            if it.kind.is_var() {
                self.0 = true;
            }
            oxc_ast_visit::walk::walk_variable_declaration(self, it);
        }
        fn visit_function(&mut self, _: &Function<'a>, _: oxc_semantic::ScopeFlags) {}
        fn visit_arrow_function_expression(&mut self, _: &ArrowFunctionExpression<'a>) {}
    }
    let mut v = Vars(false);
    for stmt in stmts {
        oxc_ast_visit::Visit::visit_statement(&mut v, stmt);
    }
    v.0
}

fn holds_random(v: &Value<'_>) -> bool {
    match v {
        Value::RandomId => true,
        Value::Object(o) => o.props.iter().any(|(_, v)| holds_random(v)),
        Value::Array(items) => items.iter().any(holds_random),
        _ => false,
    }
}

/// The value at a property path inside `v`, when the extractor can follow it.
fn path_value<'a>(v: &Value<'a>, path: &[String]) -> Option<Value<'a>> {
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
fn has_default(pattern: &BindingPattern<'_>) -> bool {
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
