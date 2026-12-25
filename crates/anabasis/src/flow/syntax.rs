//! Reads TypeScript with oxc and keeps only what a flow file may use. Any other
//! form is refused here, with its place and what to write instead.

use oxc_allocator::Allocator;
use oxc_ast::ast as ts;
use oxc_parser::Parser;
use oxc_span::{GetSpan, SourceType, Span};

use super::ast::{
    At, Body, Expr, ExprKind, Function, Item, Op, Param, Prop, Read, Refusal, SetOp, Stmt,
    StmtKind, TypeExpr, TypeKind, refuse,
};

/// The largest whole number of the checker (32 bits, as in TLC).
const MAX_NUMBER: f64 = 2_147_483_647.0;

pub fn at(span: Span) -> At {
    At(span.start)
}

/// Only the syntax of the file, in `allocator`.
pub fn parse<'a>(allocator: &'a Allocator, text: &'a str) -> Read<ts::Program<'a>> {
    let parsed = Parser::new(allocator, text, SourceType::ts()).parse();
    if let Some(first) = parsed.diagnostics.iter().next() {
        let place = first.labels.first().map(|l| At(l.offset()));
        return Err(Refusal {
            at: place,
            message: format!("this is not valid TypeScript: {}", first.message),
        });
    }
    if let Some(d) = parsed.program.directives.first() {
        return refuse(at(d.span), "a text alone does nothing here");
    }
    Ok(parsed.program)
}

pub fn read(text: &str) -> Read<Vec<Item>> {
    let allocator = Allocator::default();
    let program = parse(&allocator, text)?;
    let mut items = Vec::new();
    for s in &program.body {
        item(s, &mut items)?;
    }
    Ok(items)
}

fn item(s: &ts::Statement, out: &mut Vec<Item>) -> Read<()> {
    match s {
        ts::Statement::ImportDeclaration(i) => import(i, out),
        ts::Statement::ExportDeclaration(e) => match &e.declaration {
            ts::Declaration::VariableDeclaration(v) => constants(v, out),
            ts::Declaration::FunctionDeclaration(f) => named_function(f, out),
            ts::Declaration::TSTypeAliasDeclaration(t) => type_alias(t, out),
            other => refuse(at(other.span()), TOP),
        },
        ts::Statement::VariableDeclaration(v) => constants(v, out),
        ts::Statement::FunctionDeclaration(f) => named_function(f, out),
        ts::Statement::TSTypeAliasDeclaration(t) => type_alias(t, out),
        ts::Statement::EmptyStatement(_) => Ok(()),
        ts::Statement::ExpressionStatement(e) => {
            if !matches!(e.expression, ts::Expression::CallExpression(_)) {
                return refuse(at(e.span), TOP);
            }
            out.push(Item::Call(expr(&e.expression)?));
            Ok(())
        }
        ts::Statement::TSInterfaceDeclaration(i) => refuse(
            at(i.span),
            "a flow file has no interfaces: the type of a row is `Each<typeof rows>`",
        ),
        other => refuse(at(other.span()), TOP),
    }
}

const TOP: &str = "this does not belong at the top of a flow file: it has `const`, functions, \
                   and calls such as `flow(...)` and `never(...)`";

fn import(i: &ts::ImportDeclaration, out: &mut Vec<Item>) -> Read<()> {
    if i.source.value != "anabasis" {
        return refuse(at(i.span), "a flow file only imports from 'anabasis'");
    }
    if let Some(with) = &i.with_clause {
        return refuse(at(with.span), "an import has nothing after its file");
    }
    if i.specifiers.as_ref().is_none_or(|s| s.is_empty()) {
        return refuse(at(i.span), "import the words that the file uses");
    }
    for s in i.specifiers.iter().flatten() {
        let ts::ImportDeclarationSpecifier::ImportSpecifier(s) = s else {
            return refuse(
                at(s.span()),
                "import the words by name: `import { flow, never } from 'anabasis'`",
            );
        };
        let name = s.local.name.to_string();
        let type_only = i.import_kind.is_type() || s.import_kind.is_type();
        if type_only && name != "Each" {
            return refuse(at(s.span), "this is not a type: import it without `type`");
        }
        if s.imported.name() != name.as_str() {
            return refuse(at(s.span), "the words of anabasis keep their names");
        }
        out.push(Item::Import {
            at: at(s.span),
            name,
        });
    }
    Ok(())
}

fn constants(v: &ts::VariableDeclaration, out: &mut Vec<Item>) -> Read<()> {
    if v.declare {
        return refuse(at(v.span), "give it a value: nothing is declared elsewhere");
    }
    if v.kind != ts::VariableDeclarationKind::Const {
        return refuse(
            at(v.span),
            "at the top of the file use `const`: what changes goes in `one` or `many`",
        );
    }
    for d in &v.declarations {
        if let Some(t) = &d.type_annotation {
            return refuse(at(t.span), "leave the type out: it comes from the value");
        }
        let (name, value) = name_and_value(d)?;
        out.push(Item::Const {
            at: at(d.span),
            name,
            value,
        });
    }
    Ok(())
}

fn name_and_value(d: &ts::VariableDeclarator) -> Read<(String, Expr)> {
    let name = binding(&d.id)?;
    match &d.init {
        Some(value) => Ok((name, expr(value)?)),
        None => refuse(at(d.span), "give it a value here"),
    }
}

fn binding(p: &ts::BindingPattern) -> Read<String> {
    match p {
        ts::BindingPattern::BindingIdentifier(i) => Ok(i.name.to_string()),
        other => refuse(at(other.span()), "write one name here, not a pattern"),
    }
}

fn named_function(f: &ts::Function, out: &mut Vec<Item>) -> Read<()> {
    let Some(id) = &f.id else {
        return refuse(at(f.span), "give the function a name");
    };
    out.push(Item::Function {
        name: id.name.to_string(),
        function: function(f)?,
    });
    Ok(())
}

fn type_alias(t: &ts::TSTypeAliasDeclaration, out: &mut Vec<Item>) -> Read<()> {
    if let Some(p) = &t.type_parameters {
        return refuse(at(p.span), "a type of a flow file has no parameters");
    }
    out.push(Item::Type {
        at: at(t.span),
        name: t.id.name.to_string(),
        ty: type_expr(&t.type_annotation)?,
    });
    Ok(())
}

fn function(f: &ts::Function) -> Read<Function> {
    if f.generator {
        return refuse(at(f.span), "a flow file has no generators");
    }
    if let Some(p) = &f.type_parameters {
        return refuse(at(p.span), "a function here has no type parameters");
    }
    if let Some(this) = &f.this_param {
        return refuse(at(this.span), "there is no `this` in a flow file");
    }
    let Some(body) = &f.body else {
        return refuse(at(f.span), "the function has no body");
    };
    Ok(Function {
        at: at(f.span),
        is_async: f.r#async,
        params: params(&f.params)?,
        returns: f
            .return_type
            .as_ref()
            .map(|t| type_expr(&t.type_annotation))
            .transpose()?,
        body: Body::Block(block(body)?),
    })
}

fn arrow(f: &ts::ArrowFunctionExpression) -> Read<Function> {
    if let Some(p) = &f.type_parameters {
        return refuse(at(p.span), "a function here has no type parameters");
    }
    let body = match &f.body {
        ts::ArrowFunctionBody::FunctionBody(b) => Body::Block(block(b)?),
        other => Body::Value(expr(other.to_expression())?),
    };
    Ok(Function {
        at: at(f.span),
        is_async: f.r#async,
        params: params(&f.params)?,
        returns: f
            .return_type
            .as_ref()
            .map(|t| type_expr(&t.type_annotation))
            .transpose()?,
        body,
    })
}

fn params(ps: &ts::FormalParameters) -> Read<Vec<Param>> {
    if let Some(r) = &ps.rest {
        return refuse(at(r.span), "write each parameter: `...` is not supported");
    }
    let mut out = Vec::new();
    for p in &ps.items {
        if p.initializer.is_some() || p.optional {
            return refuse(
                at(p.span),
                "a parameter is always given: no default, no `?`",
            );
        }
        out.push(Param {
            at: at(p.span),
            name: binding(&p.pattern)?,
            ty: p
                .type_annotation
                .as_ref()
                .map(|t| type_expr(&t.type_annotation))
                .transpose()?,
        });
    }
    Ok(out)
}

fn block(b: &ts::FunctionBody) -> Read<Vec<Stmt>> {
    if let Some(d) = b.directives.first() {
        return refuse(at(d.span), "a text alone does nothing here");
    }
    statements(&b.statements)
}

fn statements(list: &[ts::Statement]) -> Read<Vec<Stmt>> {
    let mut out = Vec::new();
    for s in list {
        statement(s, &mut out)?;
    }
    Ok(out)
}

/// The branch of an `if`: a block, or one statement.
fn branch(s: &ts::Statement) -> Read<Vec<Stmt>> {
    match s {
        ts::Statement::BlockStatement(b) => statements(&b.body),
        other => {
            let mut out = Vec::new();
            statement(other, &mut out)?;
            Ok(out)
        }
    }
}

fn statement(s: &ts::Statement, out: &mut Vec<Stmt>) -> Read<()> {
    let place = at(s.span());
    let not = |what: &str| refuse(place, format!("this form is not part of a flow: {what}"));
    let kind = match s {
        ts::Statement::EmptyStatement(_) => return Ok(()),
        ts::Statement::BlockStatement(b) => StmtKind::Block(statements(&b.body)?),
        ts::Statement::IfStatement(i) => StmtKind::If(
            expr(&i.test)?,
            branch(&i.consequent)?,
            i.alternate
                .as_ref()
                .map(branch)
                .transpose()?
                .unwrap_or_default(),
        ),
        ts::Statement::ReturnStatement(r) => {
            StmtKind::Return(r.argument.as_ref().map(expr).transpose()?)
        }
        ts::Statement::VariableDeclaration(v) => return locals(v, out),
        ts::Statement::ExpressionStatement(e) => expression_statement(&e.expression)?,
        ts::Statement::ThrowStatement(t) => throw(place, &t.argument)?,
        ts::Statement::ForOfStatement(f) => {
            let how = "a loop goes over the rows of a `many`: `for (const row of rows) { ... }`";
            let ts::ForStatementLeft::VariableDeclaration(v) = &f.left else {
                return refuse(place, how);
            };
            let ([d], false, ts::VariableDeclarationKind::Const) =
                (v.declarations.as_slice(), f.r#await, v.kind)
            else {
                return refuse(place, how);
            };
            if let Some(t) = &d.type_annotation {
                return refuse(at(t.span), "leave the type out: it is a row of the `many`");
            }
            StmtKind::Each {
                name: binding(&d.id)?,
                rows: expr(&f.right)?,
                body: branch(&f.body)?,
            }
        }
        ts::Statement::BreakStatement(_) | ts::Statement::ContinueStatement(_) => {
            return not("a loop goes over every row: put the rest of it in an `if`");
        }
        ts::Statement::WhileStatement(_)
        | ts::Statement::DoWhileStatement(_)
        | ts::Statement::ForStatement(_)
        | ts::Statement::ForInStatement(_) => {
            return not("a loop has no fixed end. What repeats is a flow that starts again");
        }
        ts::Statement::TryStatement(_) => {
            return not("there is no `try`. Say what may go wrong with `if`");
        }
        ts::Statement::SwitchStatement(_) => return not("use `if` and `else if`"),
        ts::Statement::FunctionDeclaration(_) => {
            return not("write the function at the top of the file");
        }
        _ => {
            return not(
                "use `if`, `for...of`, `const`, `let`, assignments, `await`, `throw` and `return`",
            );
        }
    };
    out.push(Stmt { at: place, kind });
    Ok(())
}

fn throw(place: At, e: &ts::Expression) -> Read<StmtKind> {
    let how = "write `throw new Error('why')`, or `throw defer('why')` in a consumer";
    match e {
        ts::Expression::ParenthesizedExpression(p) => throw(place, &p.expression),
        ts::Expression::NewExpression(n) => {
            let error = matches!(&n.callee, ts::Expression::Identifier(i) if i.name == "Error");
            if !error || n.arguments.len() > 1 {
                return refuse(place, how);
            }
            let why = match n.arguments.first().map(|a| a.as_expression()) {
                Some(Some(why)) => Some(expr(why)?),
                Some(None) => return refuse(place, how),
                None => None,
            };
            Ok(StmtKind::Throw { defer: None, why })
        }
        ts::Expression::CallExpression(_) => Ok(StmtKind::Throw {
            defer: Some(expr(e)?),
            why: None,
        }),
        _ => refuse(place, how),
    }
}

fn locals(v: &ts::VariableDeclaration, out: &mut Vec<Stmt>) -> Read<()> {
    let changes = match v.kind {
        ts::VariableDeclarationKind::Const => false,
        ts::VariableDeclarationKind::Let => true,
        _ => return refuse(at(v.span), "use `const` or `let`"),
    };
    for d in &v.declarations {
        let (name, value) = name_and_value(d)?;
        out.push(Stmt {
            at: at(d.span),
            kind: StmtKind::Let {
                name,
                changes,
                ty: d
                    .type_annotation
                    .as_ref()
                    .map(|t| type_expr(&t.type_annotation))
                    .transpose()?,
                value,
            },
        });
    }
    Ok(())
}

fn expression_statement(e: &ts::Expression) -> Read<StmtKind> {
    match e {
        ts::Expression::ParenthesizedExpression(p) => expression_statement(&p.expression),
        ts::Expression::AssignmentExpression(a) => {
            let op = match a.operator {
                ts::AssignmentOperator::Assign => SetOp::To,
                ts::AssignmentOperator::Addition => SetOp::Add,
                ts::AssignmentOperator::Subtraction => SetOp::Take,
                _ => return refuse(at(a.span), "use `=`, `+=` or `-=`"),
            };
            let Some(target) = a.left.as_simple_assignment_target() else {
                return refuse(at(a.span), "change one thing at a time: no patterns here");
            };
            Ok(StmtKind::Set(place(target)?, op, expr(&a.right)?))
        }
        ts::Expression::UpdateExpression(u) => {
            let op = match u.operator {
                ts::UpdateOperator::Increment => SetOp::Add,
                ts::UpdateOperator::Decrement => SetOp::Take,
            };
            let one = Expr {
                at: at(u.span),
                kind: ExprKind::Number(1),
            };
            Ok(StmtKind::Set(place(&u.argument)?, op, one))
        }
        other => {
            let e = expr(other)?;
            if !matches!(e.kind, ExprKind::Call(..) | ExprKind::Await(..)) {
                return refuse(
                    e.at,
                    "this form is not part of a flow: a value that nobody uses",
                );
            }
            Ok(StmtKind::Expr(e))
        }
    }
}

fn place(t: &ts::SimpleAssignmentTarget) -> Read<Expr> {
    match t {
        ts::SimpleAssignmentTarget::AssignmentTargetIdentifier(i) => Ok(Expr {
            at: at(i.span),
            kind: ExprKind::Name(i.name.to_string()),
        }),
        ts::SimpleAssignmentTarget::StaticMemberExpression(m) => member(m),
        other => refuse(
            at(other.span()),
            "only a `let` or a field `row.field` changes",
        ),
    }
}

fn member(m: &ts::StaticMemberExpression) -> Read<Expr> {
    if m.optional {
        return refuse(at(m.span), "nothing is missing here: use `.` and not `?.`");
    }
    Ok(Expr {
        at: at(m.span),
        kind: ExprKind::Field(Box::new(expr(&m.object)?), m.property.name.to_string()),
    })
}

fn expr(e: &ts::Expression) -> Read<Expr> {
    let place = at(e.span());
    let not = |what: &str| refuse(place, format!("this expression is not supported: {what}"));
    let boxed = |e: &ts::Expression| expr(e).map(Box::new);
    let kind = match e {
        // The reader checks the types itself, so what only quiets the editor changes nothing.
        ts::Expression::ParenthesizedExpression(p) => return expr(&p.expression),
        ts::Expression::TSAsExpression(a) => return expr(&a.expression),
        ts::Expression::TSSatisfiesExpression(a) => return expr(&a.expression),
        ts::Expression::TSNonNullExpression(a) => return expr(&a.expression),
        ts::Expression::BooleanLiteral(b) => ExprKind::Bool(b.value),
        ts::Expression::NumericLiteral(n) => {
            if n.value.fract() != 0.0 {
                return refuse(place, "only whole numbers: write money in cents");
            }
            if n.value.abs() > MAX_NUMBER {
                return refuse(place, "this number is too big: the largest is 2147483647");
            }
            ExprKind::Number(n.value as i64)
        }
        ts::Expression::StringLiteral(s) => ExprKind::Text(plain(place, s.value.as_str())?),
        ts::Expression::TemplateLiteral(t) => {
            let mut texts = Vec::new();
            for q in &t.quasis {
                texts.push(plain(at(q.span), q.value.cooked.and_then(|t| t.as_str()))?);
            }
            let values = t.expressions.iter().map(expr).collect::<Read<Vec<_>>>()?;
            if values.is_empty() {
                ExprKind::Text(texts.concat())
            } else {
                ExprKind::Template(texts, values)
            }
        }
        ts::Expression::Identifier(i) => ExprKind::Name(i.name.to_string()),
        ts::Expression::StaticMemberExpression(m) => return member(m),
        ts::Expression::ComputedMemberExpression(_) => {
            return not("name the field: `row.field`, not `row[...]`");
        }
        ts::Expression::ChainExpression(_) => {
            return not("nothing is missing here: use `.` and not `?.`");
        }
        ts::Expression::UnaryExpression(u) => match u.operator {
            ts::UnaryOperator::LogicalNot => ExprKind::Not(boxed(&u.argument)?),
            ts::UnaryOperator::UnaryNegation => ExprKind::Minus(boxed(&u.argument)?),
            _ => return not("use `!` or `-`"),
        },
        ts::Expression::ConditionalExpression(c) => {
            ExprKind::Choose(boxed(&c.test)?, boxed(&c.consequent)?, boxed(&c.alternate)?)
        }
        ts::Expression::LogicalExpression(l) => {
            let op = match l.operator {
                ts::LogicalOperator::And => Op::And,
                ts::LogicalOperator::Or => Op::Or,
                ts::LogicalOperator::Coalesce => {
                    return not("nothing is missing here, so `??` has nothing to do");
                }
            };
            ExprKind::Binary(op, boxed(&l.left)?, boxed(&l.right)?)
        }
        ts::Expression::BinaryExpression(b) => {
            let op = match b.operator {
                ts::BinaryOperator::StrictEquality => Op::Equal,
                ts::BinaryOperator::StrictInequality => Op::Different,
                ts::BinaryOperator::LessThan => Op::Less,
                ts::BinaryOperator::LessEqualThan => Op::LessOrEqual,
                ts::BinaryOperator::GreaterThan => Op::More,
                ts::BinaryOperator::GreaterEqualThan => Op::MoreOrEqual,
                ts::BinaryOperator::Addition => Op::Plus,
                ts::BinaryOperator::Subtraction => Op::Minus,
                ts::BinaryOperator::Multiplication => Op::Times,
                ts::BinaryOperator::Equality | ts::BinaryOperator::Inequality => {
                    return not("compare with `===` and `!==`");
                }
                _ => return not("the operators are `+`, `-`, `*` and the comparisons"),
            };
            ExprKind::Binary(op, boxed(&b.left)?, boxed(&b.right)?)
        }
        ts::Expression::CallExpression(c) => {
            if c.optional {
                return not("nothing is missing here: use `.` and not `?.`");
            }
            if let Some(t) = &c.type_arguments {
                return refuse(at(t.span), "leave the types out: they come from the values");
            }
            let mut args = Vec::new();
            for a in &c.arguments {
                match a.as_expression() {
                    Some(a) => args.push(expr(a)?),
                    None => return refuse(at(a.span()), "write each argument: no `...`"),
                }
            }
            ExprKind::Call(boxed(&c.callee)?, args)
        }
        ts::Expression::ArrayExpression(a) => {
            let mut items = Vec::new();
            for i in &a.elements {
                match i.as_expression() {
                    Some(i) => items.push(expr(i)?),
                    None => return refuse(at(i.span()), "write each item: no `...` and no holes"),
                }
            }
            ExprKind::List(items)
        }
        ts::Expression::ObjectExpression(o) => ExprKind::Object(props(o)?),
        ts::Expression::ArrowFunctionExpression(f) => ExprKind::Function(Box::new(arrow(f)?)),
        ts::Expression::FunctionExpression(f) => ExprKind::Function(Box::new(function(f)?)),
        ts::Expression::AwaitExpression(a) => ExprKind::Await(boxed(&a.argument)?),
        ts::Expression::AssignmentExpression(_) | ts::Expression::UpdateExpression(_) => {
            return not("a change goes on a line of its own");
        }
        ts::Expression::NullLiteral(_) => {
            return not("there is no `null`. Give the field a word for it, such as 'NONE'");
        }
        _ => return not("the file is read, never run, and this has no meaning in a model"),
    };
    Ok(Expr { at: place, kind })
}

/// A text goes into the model as it is, so it stays on one line.
pub fn plain(place: At, text: Option<&str>) -> Read<String> {
    match text {
        Some(text) if !text.chars().any(char::is_control) => Ok(text.to_string()),
        _ => refuse(
            place,
            "a text has no line breaks, control characters nor broken escapes",
        ),
    }
}

fn props(o: &ts::ObjectExpression) -> Read<Vec<Prop>> {
    let mut out: Vec<Prop> = Vec::new();
    for p in &o.properties {
        let ts::ObjectPropertyKind::ObjectProperty(p) = p else {
            return refuse(at(p.span()), "write `name: value`");
        };
        let name = match &p.key {
            ts::PropertyKey::StaticIdentifier(i) => i.name.to_string(),
            ts::PropertyKey::StaticStringLiteral(s) => plain(at(s.span), s.value.as_str())?,
            other => return refuse(at(other.span()), "write `name: value`"),
        };
        if out.iter().any(|x| x.name == name) {
            return refuse(at(p.span), format!("'{name}' is here twice"));
        }
        out.push(Prop {
            at: at(p.span),
            name,
            value: expr(&p.value)?,
        });
    }
    Ok(out)
}

fn type_expr(t: &ts::TSType) -> Read<TypeExpr> {
    let place = at(t.span());
    let unknown = || {
        refuse(
            place,
            "this type is not supported: use `number`, `boolean`, `string`, words such as \
             `'PAID' | 'FAILED'`, or `Each<typeof rows>`",
        )
    };
    let kind = match t {
        ts::TSType::TSNumberKeyword(_) => TypeKind::Number,
        ts::TSType::TSBooleanKeyword(_) => TypeKind::Boolean,
        ts::TSType::TSStringKeyword(_) => TypeKind::Text,
        ts::TSType::TSVoidKeyword(_) => TypeKind::Nothing,
        ts::TSType::TSParenthesizedType(p) => return type_expr(&p.type_annotation),
        ts::TSType::TSLiteralType(l) => match &l.literal {
            ts::TSLiteral::StringLiteral(s) => TypeKind::Word(plain(place, s.value.as_str())?),
            _ => return unknown(),
        },
        ts::TSType::TSUnionType(u) => {
            TypeKind::Union(u.types.iter().map(type_expr).collect::<Read<Vec<_>>>()?)
        }
        ts::TSType::TSTypeReference(r) => {
            let ts::TSTypeName::IdentifierReference(name) = &r.type_name else {
                return unknown();
            };
            let args = r.type_arguments.as_ref().map(|a| &a.params);
            match (name.name.as_str(), args) {
                ("Each", Some(args)) => match args.first() {
                    Some(ts::TSType::TSTypeQuery(q)) if args.len() == 1 => match &q.expr_name {
                        ts::TSTypeQueryExprName::IdentifierReference(rows) => {
                            TypeKind::Each(rows.name.to_string())
                        }
                        _ => return unknown(),
                    },
                    _ => return refuse(place, "write `Each<typeof rows>`"),
                },
                ("Promise", Some(args)) if args.len() == 1 => {
                    TypeKind::Promise(Box::new(type_expr(&args[0])?))
                }
                (name, None) => TypeKind::Alias(name.to_string()),
                _ => return unknown(),
            }
        }
        _ => return unknown(),
    };
    Ok(TypeExpr { at: place, kind })
}
