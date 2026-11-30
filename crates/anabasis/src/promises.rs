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
use crate::ir::{CmpOp, Expr, Lease, LeaseKind, Loc, Rule, Term, UserPromise};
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
 * with literals, joined by `&&`, `||` and `!`.
 */
export declare function promise<Row>(name: string, holds: (row: Row) => boolean): void;

/**
 * Treat what `fn` returns as any value: `cut(PricingService.prototype.quote)`.
 * Its statements are still followed; the reads that only fed its result leave
 * the model, which gets smaller and less precise.
 */
export declare function cut(fn: (...args: never[]) => unknown): void;

/**
 * A lease on `Row`: a run that writes the time it took the row into `takenAt`
 * owns it for `ms` milliseconds, or until another run takes it:
 * `lease<Job>('job-lease', (j) => j.leasedAt, LEASE_MS)`. Two promises follow,
 * `<name>/after-expiry` (a run takes a row another run holds only once that
 * lease ran out) and `<name>/fenced` (a run whose lease another run took
 * writes the row no more). `ms` is a literal or an imported constant.
 */
export declare function lease<Row>(name: string, takenAt: (row: Row) => Date | null, ms: number): void;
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

/// The row parameter's name and the model it is a row of.
struct Row<'s> {
    param: &'s str,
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
                            "only `promise<Model>(name, row => ...)`, `lease<Model>(...)` and `cut(fn)` calls may follow the imports",
                        ));
                    };
                    let callee = match &call.callee {
                        Expression::Identifier(id) => id.name.as_str(),
                        other => {
                            return Err(self.error(
                                other.span(),
                                "call `promise`, `lease` or `cut` by name",
                            ));
                        }
                    };
                    let declared = match callee {
                        "promise" => vec![self.promise(call)?],
                        "lease" => self.lease(call)?,
                        "cut" => {
                            out.cuts.push(self.cut(call)?);
                            continue;
                        }
                        other => {
                            return Err(self.error(
                                call.callee.span(),
                                format!("`{other}` is not `promise`, `lease` or `cut`"),
                            ));
                        }
                    };
                    for p in declared {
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
                }
                other => {
                    return Err(self.error(
                        other.span(),
                        "only imports, `promise(...)`, `lease(...)` and `cut(...)` calls may be in this file",
                    ));
                }
            }
        }
        Ok(out)
    }

    fn promise(&self, call: &'a oxc_ast::ast::CallExpression<'a>) -> Result<UserPromise, Report> {
        let model = self.model_arg(call, "promise")?;
        let model_def = self.schema.model(&model).expect("checked by model_arg");
        let [name, holds] = call.arguments.as_slice() else {
            return Err(self.error(
                call.span,
                "`promise` takes a name and a function: `promise<Product>('name', (p) => ...)`",
            ));
        };
        let name = self.name_arg(name)?;
        let oxc_ast::ast::Argument::ArrowFunctionExpression(arrow) = holds else {
            return Err(self.error(
                holds.span(),
                "write the promise as an arrow function: `(p) => ...`",
            ));
        };
        let (param, body) = self.arrow_parts(arrow, "(p) => p.stock >= 0")?;
        let row = Row {
            param,
            model: &model_def.name,
        };
        let holds = self.expr(&row, body)?;
        Ok(UserPromise {
            name,
            entity: model,
            at: self.loc(call.span),
            rule: Rule::Holds(holds),
        })
    }

    /// `lease<Job>('job-lease', (j) => j.leasedAt, LEASE_MS)`: the two
    /// promises of a lease on a `DateTime` field, for `ms` milliseconds.
    fn lease(
        &self,
        call: &'a oxc_ast::ast::CallExpression<'a>,
    ) -> Result<Vec<UserPromise>, Report> {
        let model = self.model_arg(call, "lease")?;
        let model_def = self.schema.model(&model).expect("checked by model_arg");
        let [name, taken, ms] = call.arguments.as_slice() else {
            return Err(self.error(
                call.span,
                "`lease` takes a name, the field that holds when the row was taken, and the lease's length in milliseconds: `lease<Job>('job-lease', (j) => j.leasedAt, 30_000)`",
            ));
        };
        let name = self.name_arg(name)?;
        let oxc_ast::ast::Argument::ArrowFunctionExpression(arrow) = taken else {
            return Err(self.error(
                taken.span(),
                "name the field with an arrow function: `(j) => j.leasedAt`",
            ));
        };
        let (param, body) = self.arrow_parts(arrow, "(j) => j.leasedAt")?;
        let field = match body {
            Expression::StaticMemberExpression(m)
                if matches!(&m.object, Expression::Identifier(id) if id.name == param) =>
            {
                m.property.name.as_str()
            }
            other => {
                return Err(self.error(
                    other.span(),
                    "name one field of the row: `(j) => j.leasedAt`",
                ));
            }
        };
        let Some(def) = model_def.field(field) else {
            return Err(self.error(body.span(), format!("{model} has no field `{field}`")));
        };
        if def.ty != "DateTime" || def.list {
            return Err(self.error(
                body.span(),
                format!(
                    "`{field}` is a {}: a lease's field holds a `DateTime`",
                    def.ty
                ),
            ));
        }
        let ms_value = ms
            .as_expression()
            .and_then(|e| self.constant(self.file, e, 0))
            .ok_or_else(|| {
                self.error(
                    ms.span(),
                    "the lease's length must be an integer literal, or a constant declared in the project's code",
                )
            })?;
        if ms_value <= 0 {
            return Err(self.error(
                ms.span(),
                "a lease lasts a positive number of milliseconds",
            ));
        }
        Ok(LeaseKind::ALL
            .iter()
            .map(|kind| UserPromise {
                name: format!("{name}/{}", kind.suffix()),
                entity: model.clone(),
                at: self.loc(call.span),
                rule: Rule::Lease(Lease {
                    field: field.to_owned(),
                    ms: ms_value,
                    kind: *kind,
                }),
            })
            .collect())
    }

    /// The integer an expression always is: a literal, or `+`, `-` and `*`
    /// of such, or a `const` declared so in the project (imported into
    /// `file`, or in it).
    fn constant(&self, file: &SourceFile<'a>, e: &'a Expression<'a>, depth: u32) -> Option<i64> {
        if depth > 16 {
            return None;
        }
        match e {
            Expression::NumericLiteral(n) => int(n.value),
            Expression::ParenthesizedExpression(p) => self.constant(file, &p.expression, depth + 1),
            Expression::TSAsExpression(t) => self.constant(file, &t.expression, depth + 1),
            Expression::UnaryExpression(u) if u.operator == UnaryOperator::UnaryNegation => {
                self.constant(file, &u.argument, depth + 1).map(|n| -n)
            }
            Expression::BinaryExpression(b) => {
                let l = self.constant(file, &b.left, depth + 1)?;
                let r = self.constant(file, &b.right, depth + 1)?;
                match b.operator {
                    BinaryOperator::Addition => l.checked_add(r),
                    BinaryOperator::Subtraction => l.checked_sub(r),
                    BinaryOperator::Multiplication => l.checked_mul(r),
                    _ => None,
                }
            }
            Expression::Identifier(id) => {
                let symbol = file
                    .semantic
                    .scoping()
                    .get_reference(id.reference_id.get()?)
                    .symbol_id()?;
                match file.imports.get(&symbol) {
                    Some(import) => {
                        let ImportName::Named(name) = &import.name else {
                            return None;
                        };
                        let target = if std::ptr::eq(file, self.file) {
                            self.project.resolve_from_root(&import.specifier)?
                        } else {
                            let from = self
                                .project
                                .files
                                .iter()
                                .position(|f| std::ptr::eq(f, file))?;
                            self.project.resolve(from, &import.specifier)?
                        };
                        let target = &self.project.files[target];
                        let init = const_init(target, name)?;
                        self.constant(target, init, depth + 1)
                    }
                    None => {
                        let init = const_init(file, id.name.as_str())?;
                        self.constant(file, init, depth + 1)
                    }
                }
            }
            _ => None,
        }
    }

    /// The model a call names as its type argument (`promise<Product>`).
    fn model_arg(
        &self,
        call: &'a oxc_ast::ast::CallExpression<'a>,
        what: &str,
    ) -> Result<String, Report> {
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
                    format!("write the model as the type argument: `{what}<Product>(...)`"),
                ));
            }
        };
        if self.schema.model(&model).is_none() {
            return Err(self.error(
                call.span,
                format!("`{model}` is not a model in prisma/schema.prisma"),
            ));
        }
        Ok(model)
    }

    fn name_arg(&self, name: &'a oxc_ast::ast::Argument<'a>) -> Result<String, Report> {
        let text = match name {
            oxc_ast::ast::Argument::StringLiteral(s) => {
                s.value.as_str().unwrap_or_default().to_owned()
            }
            other => {
                return Err(self.error(other.span(), "the promise's name must be a string literal"));
            }
        };
        if text.is_empty() {
            return Err(self.error(name.span(), "the promise's name is empty"));
        }
        Ok(text)
    }

    /// The row parameter and the one-expression body of an arrow function.
    fn arrow_parts(
        &self,
        arrow: &'a oxc_ast::ast::ArrowFunctionExpression<'a>,
        example: &str,
    ) -> Result<(&'a str, &'a Expression<'a>), Report> {
        let param = match arrow.params.items.as_slice() {
            [p] if arrow.params.rest.is_none() => match p.pattern.get_binding_identifier() {
                Some(id) if p.initializer.is_none() => id.name.as_str(),
                _ => return Err(self.error(p.span, "the row parameter must be a plain name")),
            },
            _ => {
                return Err(self.error(
                    arrow.params.span,
                    "the function takes exactly one parameter, the row",
                ));
            }
        };
        let body = match &arrow.body {
            ArrowFunctionBody::FunctionBody(_) => None,
            other => other.as_expression(),
        };
        let Some(body) = body.filter(|_| !arrow.r#async) else {
            return Err(self.error(
                arrow.span,
                format!("the function's body must be one expression: `{example}`"),
            ));
        };
        Ok((param, body))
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
            Term::Field { field } => match model.field(field) {
                Some(f) if f.ty == "Int" => Kind::Int,
                _ => Kind::Status,
            },
            Term::Int(_) => Kind::Int,
            Term::State(_) => Kind::Status,
        };
        let (lk, rk) = (kind(&left), kind(&right));
        if lk != rk {
            return Err(self.error(span, "compares a status with a number"));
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
                if object.name.as_str() == row.param {
                    let Some(field) = model.field(key) else {
                        return Err(self.error(
                            m.span,
                            format!("{} has no field `{key}`", row.model),
                        ));
                    };
                    let is_status = key == "status" && self.schema.enum_def(&field.ty).is_some();
                    if !is_status && field.ty != "Int" {
                        return Err(self.error(
                            m.span,
                            format!(
                                "`{key}` is a {}: a promise may name the status and `Int` fields only",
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
                    return Ok(Term::Field { field: key.into() });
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
}

/// The initializer of a `const name = ...` at the top level of `file`.
fn const_init<'a>(file: &SourceFile<'a>, name: &str) -> Option<&'a Expression<'a>> {
    use oxc_ast::ast::{Declaration, VariableDeclarationKind};
    file.program.body.iter().find_map(|stmt| {
        let decl = match stmt {
            Statement::VariableDeclaration(d) => d,
            Statement::ExportDeclaration(e) => match &e.declaration {
                Declaration::VariableDeclaration(d) => d,
                _ => return None,
            },
            _ => return None,
        };
        if decl.kind != VariableDeclarationKind::Const {
            return None;
        }
        decl.declarations.iter().find_map(|d| {
            (d.id.get_binding_identifier()?.name == name)
                .then_some(d.init.as_ref())
                .flatten()
        })
    })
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
