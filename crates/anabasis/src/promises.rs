//! `anabasis.promises.ts`: the promises a user writes, and manual cuts.
//!
//! The file is TypeScript the project's own `tsc` checks against the
//! generated Prisma client (`promise<Product>('name', p => p.stock >= 0)`),
//! so a renamed field fails the build. anabasis reads it with oxc and accepts
//! a small subset: imports, then `promise<Model>(name, row => expression)`
//! and `cut(function)` calls. An expression is comparisons of the row's
//! status or `Int` fields with each other or with literals, joined by `&&`,
//! `||` and `!`. Anything else is an error at its file:line.

use std::collections::BTreeSet;

use miette::{LabeledSpan, NamedSource, Report, miette};
use oxc_ast::ast::{
    ArrowFunctionBody, BinaryOperator, Expression, LogicalOperator, Statement, TSType,
    UnaryOperator,
};
use oxc_span::{GetSpan, Span};

use crate::adapter::prisma::schema::Schema;
use crate::ir::{CmpOp, Expr, Loc, Term, UserPromise};
use crate::project::{ImportName, Project, SourceFile};

/// The promises file, at the project root.
pub const FILE: &str = "anabasis.promises.ts";
/// The declarations of `promise` and `cut`, written by `anabasis init`.
pub const DECLARATIONS_FILE: &str = "anabasis.d.ts";

/// What `anabasis init` writes to `anabasis.d.ts`.
pub const DECLARATIONS: &str = r#"// Written by `anabasis init`; anabasis owns this file and rewrites it.
// The declarations `anabasis.promises.ts` is type-checked against. Nothing
// runs them: anabasis reads the promises file, it never executes it.

/**
 * Something that must hold for every row of `Row` at every moment, as the
 * database stores it: `promise<Product>('stock-never-negative', p => p.stock >= 0)`.
 * `holds` may compare the row's status and `Int` fields with each other or
 * with literals, joined by `&&`, `||` and `!`. With a second parameter it
 * must hold for every two different rows, and may also compare their ids and
 * foreign keys: `promise<SeatHold>('one-active-hold-per-seat', (a, b) =>
 * a.seatId !== b.seatId || a.status !== 'ACTIVE' || b.status !== 'ACTIVE')`.
 */
export declare function promise<Row>(name: string, holds: (row: Row, other: Row) => boolean): void;

/**
 * Treat what `fn` returns as any value: `cut(PricingService.prototype.quote)`.
 * Its statements are still followed; the reads that only fed its result leave
 * the model, which gets smaller and less precise.
 */
export declare function cut(fn: (...args: never[]) => unknown): void;
"#;

/// What `anabasis init` writes to `anabasis.promises.ts` when there is none.
pub const STARTER: &str = r#"// What must always hold, checked by `anabasis check`. Include this file and
// anabasis.d.ts in your tsconfig, so `tsc` checks the fields named here.
//
// import { promise } from './anabasis.js';
// import type { Product } from './src/generated/prisma/client.js';
//
// promise<Product>('stock-never-negative', (p) => p.stock >= 0);
"#;

/// A function whose return value is any value.
#[derive(Debug, Clone)]
pub struct Cut {
    /// The `cut(...)` call.
    pub at: Loc,
    pub target: CutTarget,
}

#[derive(Debug, Clone)]
pub enum CutTarget {
    /// A function imported into the promises file.
    Function { specifier: String, name: ImportName },
    /// `Class.prototype.method`, or `Class.method` for a static one.
    Method {
        specifier: String,
        class: ImportName,
        method: String,
        is_static: bool,
    },
}

#[derive(Debug, Clone, Default)]
pub struct Promises {
    pub promises: Vec<UserPromise>,
    pub cuts: Vec<Cut>,
}

/// Names of the promises anabasis checks on its own; a user promise may not
/// take one.
const BUILT_IN: [&str; 5] = [
    "terminal-is-final",
    "transition-is-guarded",
    "no-stale-transition",
    "no-dead-state",
    "follows-transition-table",
];

/// Reads the project's promises file, if it has one.
pub fn read(project: &Project<'_>) -> Result<Promises, Report> {
    let Some(file) = &project.promises else {
        return Ok(Promises::default());
    };
    let reader = Reader {
        project,
        file,
        schema: &project.schema,
    };
    reader.read()
}

struct Reader<'p, 'a> {
    project: &'p Project<'a>,
    file: &'p SourceFile<'a>,
    schema: &'p Schema,
}

/// The row parameters' names (two for a promise over two different rows)
/// and the model they are rows of.
struct Row<'s> {
    params: Vec<&'s str>,
    model: &'s str,
}

impl<'a> Reader<'_, 'a> {
    fn loc(&self, span: Span) -> Loc {
        self.project.loc_in(self.file, span.start)
    }

    fn error(&self, span: Span, what: impl std::fmt::Display) -> Report {
        let at = self.loc(span);
        miette!(
            labels = vec![LabeledSpan::at(
                span.start as usize..span.end as usize,
                "here"
            )],
            "{at}: {what}"
        )
        .with_source_code(NamedSource::new(FILE, self.file.text.to_owned()))
    }

    fn read(&self) -> Result<Promises, Report> {
        let mut out = Promises::default();
        let mut names = BTreeSet::new();
        for stmt in &self.file.program.body {
            match stmt {
                Statement::ImportDeclaration(_) => {}
                Statement::ExpressionStatement(e) => {
                    let Expression::CallExpression(call) = &e.expression else {
                        return Err(self.error(
                            e.span,
                            "only `promise<Model>(name, row => ...)` and `cut(fn)` calls may follow the imports",
                        ));
                    };
                    let callee = match &call.callee {
                        Expression::Identifier(id) => id.name.as_str(),
                        other => {
                            return Err(self.error(other.span(), "call `promise` or `cut` by name"));
                        }
                    };
                    match callee {
                        "promise" => {
                            let p = self.promise(call)?;
                            if BUILT_IN.contains(&p.name.as_str()) {
                                return Err(self.error(
                                    call.span,
                                    format!("`{}` is a promise anabasis checks on its own: pick another name", p.name),
                                ));
                            }
                            if !names.insert(p.name.clone()) {
                                return Err(self.error(
                                    call.span,
                                    format!("a promise named `{}` is declared above", p.name),
                                ));
                            }
                            out.promises.push(p);
                        }
                        "cut" => out.cuts.push(self.cut(call)?),
                        other => {
                            return Err(self.error(
                                call.callee.span(),
                                format!("`{other}` is not `promise` or `cut`"),
                            ));
                        }
                    }
                }
                other => {
                    return Err(self.error(
                        other.span(),
                        "only imports, `promise(...)` and `cut(...)` calls may be in this file",
                    ));
                }
            }
        }
        Ok(out)
    }

    fn promise(&self, call: &'a oxc_ast::ast::CallExpression<'a>) -> Result<UserPromise, Report> {
        let model = match call.type_arguments.as_deref().map(|t| t.params.as_slice()) {
            // The model the type names, through an alias it was imported
            // under (`import type { Order as Stock }` names Order).
            Some([TSType::TSTypeReference(r)]) => match &r.type_name {
                oxc_ast::ast::TSTypeName::IdentifierReference(id) => {
                    let import = id
                        .reference_id
                        .get()
                        .and_then(|rid| self.file.semantic.scoping().get_reference(rid).symbol_id())
                        .and_then(|symbol| self.file.imports.get(&symbol));
                    match import.map(|i| (&i.specifier, &i.name)) {
                        Some((specifier, ImportName::Named(original))) => {
                            self.exported_model(specifier, original, r.span)?
                        }
                        Some(_) => {
                            return Err(self.error(
                                r.span,
                                "import the model's type by name: `import type { Product } from ...`",
                            ));
                        }
                        None => id.name.as_str().to_owned(),
                    }
                }
                other => other.to_string(),
            },
            _ => {
                return Err(self.error(
                    call.span,
                    "write the model as the type argument: `promise<Product>(...)`",
                ));
            }
        };
        let model_def = self.schema.model(&model).ok_or_else(|| {
            self.error(
                call.span,
                format!("`{model}` is not a model in prisma/schema.prisma"),
            )
        })?;
        let [name, holds] = call.arguments.as_slice() else {
            return Err(self.error(
                call.span,
                "`promise` takes a name and a function: `promise<Product>('name', (p) => ...)`",
            ));
        };
        let name = match name {
            oxc_ast::ast::Argument::StringLiteral(s) => {
                s.value.as_str().unwrap_or_default().to_owned()
            }
            other => {
                return Err(self.error(other.span(), "the promise's name must be a string literal"));
            }
        };
        if name.is_empty() {
            return Err(self.error(call.span, "the promise's name is empty"));
        }
        let oxc_ast::ast::Argument::ArrowFunctionExpression(arrow) = holds else {
            return Err(self.error(
                holds.span(),
                "write the promise as an arrow function: `(p) => ...`",
            ));
        };
        let items = arrow.params.items.as_slice();
        if items.is_empty() || items.len() > 2 || arrow.params.rest.is_some() {
            return Err(self.error(
                arrow.params.span,
                "the function takes one parameter, the row, or two, two different rows",
            ));
        }
        let mut params = Vec::new();
        for p in items {
            match p.pattern.get_binding_identifier() {
                Some(id) if p.initializer.is_none() => params.push(id.name.as_str()),
                _ => return Err(self.error(p.span, "a row parameter must be a plain name")),
            }
        }
        if params.len() == 2 && params[0] == params[1] {
            return Err(self.error(arrow.params.span, "the two rows need two names"));
        }
        let body = match &arrow.body {
            ArrowFunctionBody::FunctionBody(_) => None,
            other => other.as_expression(),
        };
        let Some(body) = body.filter(|_| !arrow.r#async) else {
            return Err(self.error(
                arrow.span,
                "the function's body must be one expression: `(p) => p.stock >= 0`",
            ));
        };
        let rows: Vec<String> = if params.len() == 2 {
            params.iter().map(|p| (*p).to_owned()).collect()
        } else {
            Vec::new()
        };
        let row = Row {
            params,
            model: &model_def.name,
        };
        let holds = self.expr(&row, body)?;
        Ok(UserPromise {
            name,
            entity: model,
            at: self.loc(call.span),
            rows,
            holds,
        })
    }

    /// The name a type imported as `name` from `specifier` has where it is
    /// declared, following re-exports through the project's files (the
    /// generated client is not one of them: there the name is the model's).
    fn exported_model(&self, specifier: &str, name: &str, span: Span) -> Result<String, Report> {
        use crate::project::Export;
        let mut file = self.project.resolve_from_root(specifier);
        let mut name = name.to_owned();
        for _ in 0..16 {
            let Some(f) = file else {
                return Ok(name);
            };
            let source = &self.project.files[f];
            let next = match source.exports.get(&name) {
                Some(Export::From {
                    specifier,
                    name: ImportName::Named(n),
                }) => Some((specifier.clone(), n.clone())),
                Some(Export::Local(symbol)) => match source.imports.get(symbol) {
                    Some(crate::project::Import {
                        specifier,
                        name: ImportName::Named(n),
                    }) => Some((specifier.clone(), n.clone())),
                    _ => None,
                },
                _ => None,
            };
            let Some((spec, n)) = next else {
                return Err(self.error(
                    span,
                    format!(
                        "`{name}` is not a Prisma model's type: import it from the generated client"
                    ),
                ));
            };
            file = self.project.resolve(f, &spec);
            name = n;
        }
        Err(self.error(span, "too many re-exports to follow"))
    }

    fn expr(&self, row: &Row<'_>, e: &'a Expression<'a>) -> Result<Expr, Report> {
        match e {
            Expression::ParenthesizedExpression(p) => self.expr(row, &p.expression),
            Expression::LogicalExpression(l) => {
                let and = match l.operator {
                    LogicalOperator::And => true,
                    LogicalOperator::Or => false,
                    LogicalOperator::Coalesce => {
                        return Err(self.error(l.span, "`??` is not supported"));
                    }
                };
                let left = self.expr(row, &l.left)?;
                let right = self.expr(row, &l.right)?;
                Ok(join(left, right, and))
            }
            Expression::UnaryExpression(u) if u.operator == UnaryOperator::LogicalNot => {
                Ok(Expr::Not(Box::new(self.expr(row, &u.argument)?)))
            }
            Expression::BinaryExpression(b) => {
                let op = match b.operator {
                    BinaryOperator::StrictEquality | BinaryOperator::Equality => CmpOp::Eq,
                    BinaryOperator::StrictInequality | BinaryOperator::Inequality => CmpOp::Ne,
                    BinaryOperator::LessThan => CmpOp::Lt,
                    BinaryOperator::LessEqualThan => CmpOp::Le,
                    BinaryOperator::GreaterThan => CmpOp::Gt,
                    BinaryOperator::GreaterEqualThan => CmpOp::Ge,
                    other => {
                        return Err(self.error(
                            b.span,
                            format!(
                                "`{}` is not supported: compare with ===, !==, <, <=, > or >=",
                                other.as_str()
                            ),
                        ));
                    }
                };
                let left = self.term(row, &b.left)?;
                let right = self.term(row, &b.right)?;
                self.comparison(row, b.span, left, op, right)
            }
            other => Err(self.error(
                other.span(),
                "not supported in a promise: use comparisons of the row's fields joined by &&, || and !",
            )),
        }
    }

    fn comparison(
        &self,
        row: &Row<'_>,
        span: Span,
        left: Term,
        op: CmpOp,
        right: Term,
    ) -> Result<Expr, Report> {
        let model = self.schema.model(row.model).expect("checked by the caller");
        let kind = |t: &Term| match t {
            Term::Field { field, .. } => match model.field(field) {
                Some(f) if f.ty == "Int" => Kind::Int,
                _ if model.relations().iter().any(|(fk, ..)| fk.name == *field) => Kind::Ref,
                _ => Kind::Status,
            },
            Term::Int(_) => Kind::Int,
            Term::State(_) => Kind::Status,
        };
        let (lk, rk) = (kind(&left), kind(&right));
        if lk != rk {
            return Err(self.error(
                span,
                if lk == Kind::Ref || rk == Kind::Ref {
                    "a foreign key is compared with a foreign key only"
                } else {
                    "compares a status with a number"
                },
            ));
        }
        if lk == Kind::Ref && !matches!(op, CmpOp::Eq | CmpOp::Ne) {
            return Err(self.error(span, "foreign keys are compared with === or !== only"));
        }
        if !matches!(left, Term::Field { .. }) && !matches!(right, Term::Field { .. }) {
            return Err(self.error(span, "compares two literals: name a field of the row"));
        }
        if lk == Kind::Status {
            if !matches!(op, CmpOp::Eq | CmpOp::Ne) {
                return Err(self.error(span, "a status is compared with === or !== only"));
            }
            if matches!((&left, &right), (Term::Field { .. }, Term::Field { .. })) {
                return Err(self.error(span, "compare the status with a status name"));
            }
            let states = model
                .field("status")
                .and_then(|f| self.schema.enum_def(&f.ty))
                .map(|e| e.values.iter().map(|(v, _)| v.clone()).collect::<Vec<_>>())
                .unwrap_or_default();
            for t in [&left, &right] {
                if let Term::State(s) = t
                    && !states.contains(s)
                {
                    return Err(self.error(
                        span,
                        format!(
                            "`{s}` is not a status of {} (it has {})",
                            row.model,
                            states.join(", ")
                        ),
                    ));
                }
            }
        }
        Ok(Expr::Cmp { left, op, right })
    }

    fn term(&self, row: &Row<'_>, e: &'a Expression<'a>) -> Result<Term, Report> {
        let model = self.schema.model(row.model).expect("checked by the caller");
        match e {
            Expression::ParenthesizedExpression(p) => self.term(row, &p.expression),
            Expression::NumericLiteral(n) => int(n.value)
                .map(Term::Int)
                .ok_or_else(|| self.error(n.span, "only integers are supported")),
            Expression::UnaryExpression(u) if u.operator == UnaryOperator::UnaryNegation => {
                match &u.argument {
                    Expression::NumericLiteral(n) => int(-n.value)
                        .map(Term::Int)
                        .ok_or_else(|| self.error(n.span, "only integers are supported")),
                    other => Err(self.error(other.span(), "only a number may be negated")),
                }
            }
            Expression::StringLiteral(s) => {
                Ok(Term::State(s.value.as_str().unwrap_or_default().to_owned()))
            }
            Expression::StaticMemberExpression(m) => {
                let Expression::Identifier(object) = &m.object else {
                    return Err(self.error(m.span, "name a field of the row: `p.field`"));
                };
                let key = m.property.name.as_str();
                if row.params.contains(&object.name.as_str()) {
                    let Some(field) = model.field(key) else {
                        return Err(self.error(
                            m.span,
                            format!("{} has no field `{key}`", row.model),
                        ));
                    };
                    let is_status = key == "status" && self.schema.enum_def(&field.ty).is_some();
                    let is_ref = model.relations().iter().any(|(fk, ..)| fk.name == key);
                    if !is_status && !is_ref && field.ty != "Int" {
                        return Err(self.error(
                            m.span,
                            format!(
                                "`{key}` is a {}: a promise may name the status, `Int` fields and foreign keys only",
                                field.ty
                            ),
                        ));
                    }
                    if field.optional || field.list {
                        return Err(self.error(
                            m.span,
                            format!("`{key}` may be null or a list: a promise may name required fields only"),
                        ));
                    }
                    let which = (row.params.len() == 2).then(|| object.name.as_str().to_owned());
                    return Ok(Term::Field {
                        field: key.into(),
                        row: which,
                    });
                }
                // `WalletStatus.CLOSED`: a member of a Prisma enum.
                let enum_name = object.name.as_str();
                match self.schema.enum_def(enum_name) {
                    Some(def) if def.values.iter().any(|(v, _)| v == key) => {
                        Ok(Term::State(key.into()))
                    }
                    Some(_) => Err(self.error(
                        m.span,
                        format!("`{key}` is not a member of {enum_name}"),
                    )),
                    None => Err(self.error(
                        m.span,
                        format!("`{}` is not the row parameter or a Prisma enum", object.name),
                    )),
                }
            }
            other => Err(self.error(
                other.span(),
                "not supported in a promise: a field of the row (`p.field`), an integer or a status",
            )),
        }
    }

    fn cut(&self, call: &'a oxc_ast::ast::CallExpression<'a>) -> Result<Cut, Report> {
        let [arg] = call.arguments.as_slice() else {
            return Err(self.error(call.span, "`cut` takes one function"));
        };
        let Some(e) = arg.as_expression() else {
            return Err(self.error(arg.span(), "`cut` takes one function"));
        };
        let imported = |id: &oxc_ast::ast::IdentifierReference<'a>| {
            let symbol = self
                .file
                .semantic
                .scoping()
                .get_reference(id.reference_id.get()?)
                .symbol_id()?;
            self.file.imports.get(&symbol).cloned()
        };
        let target = match e {
            Expression::Identifier(id) => {
                let import = imported(id).ok_or_else(|| {
                    self.error(
                        id.span,
                        format!("import `{}` from the project's code", id.name),
                    )
                })?;
                CutTarget::Function {
                    specifier: import.specifier,
                    name: import.name,
                }
            }
            Expression::StaticMemberExpression(m) => {
                let method = m.property.name.as_str().to_owned();
                let (class, is_static) = match &m.object {
                    Expression::Identifier(id) => (id, true),
                    Expression::StaticMemberExpression(inner)
                        if inner.property.name == "prototype" =>
                    {
                        match &inner.object {
                            Expression::Identifier(id) => (id, false),
                            other => {
                                return Err(self.error(other.span(), "name an imported class"));
                            }
                        }
                    }
                    other => return Err(self.error(other.span(), "name an imported class")),
                };
                let import = imported(class).ok_or_else(|| {
                    self.error(
                        class.span,
                        format!("import `{}` from the project's code", class.name),
                    )
                })?;
                CutTarget::Method {
                    specifier: import.specifier,
                    class: import.name,
                    method,
                    is_static,
                }
            }
            other => {
                return Err(self.error(
                    other.span(),
                    "`cut` takes an imported function, `Class.prototype.method` or `Class.method`",
                ));
            }
        };
        Ok(Cut {
            at: self.loc(call.span),
            target,
        })
    }
}

#[derive(PartialEq, Eq, Clone, Copy)]
enum Kind {
    Int,
    Status,
    /// A foreign key: compared with foreign keys, for equality.
    Ref,
}

fn int(v: f64) -> Option<i64> {
    (v.fract() == 0.0 && v.abs() < 1e15).then_some(v as i64)
}

/// `a && b` or `a || b`, flattening nested joins of the same kind.
fn join(left: Expr, right: Expr, and: bool) -> Expr {
    let mut items = Vec::new();
    for e in [left, right] {
        match (e, and) {
            (Expr::And(es), true) | (Expr::Or(es), false) => items.extend(es),
            (e, _) => items.push(e),
        }
    }
    if and {
        Expr::And(items)
    } else {
        Expr::Or(items)
    }
}
