//! `anabasis.promises.ts`: the promises a user writes, and manual cuts.
//!
//! The file is TypeScript the project's own `tsc` checks against the
//! generated Prisma client (`promise<Product>('name', p => p.stock >= 0)`),
//! so a renamed field fails the build. anabasis reads it with oxc and accepts
//! a small subset: imports, then `promise<Model>(name, row => expression)`
//! and `cut(function)` calls. An expression is comparisons of the row's
//! status, enum, `Int` or `Decimal` fields with each other or with literals
//! (an enum field with one of its values), joined by `&&`, `||` and `!`; a
//! `Decimal` field compares through its Decimal.js methods
//! (`w.balance.gte(0)`); and counts and sums over the rows of another model
//! tied to the row (`rows<Entry>((e) => e.paymentId === p.id).count() <= 1`).
//! Anything else is an error at its file:line.

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};

use miette::{LabeledSpan, NamedSource, Report, miette};
use oxc_ast::ast::{
    ArrowFunctionBody, BinaryOperator, Expression, LogicalOperator, Statement, TSType,
    UnaryOperator,
};
use oxc_span::{GetSpan, Span};

use crate::adapter::prisma::schema::Schema;
use crate::ir::{
    AFTER, ArgField, BEFORE, CallCount, CmpOp, Expr, Lease, LeaseKind, Loc, PromiseKind, Provider,
    RelatedRows, Rule, Term, UserPromise, Val, parse_decimal,
};
use crate::project::{ImportName, Project, SourceFile};

/// The promises file, at the project root.
pub const FILE: &str = "anabasis.promises.ts";
/// The declarations of `promise`, `step`, `ever` and `cut`, written by `anabasis init`.
pub const DECLARATIONS_FILE: &str = "anabasis.d.ts";

const RELATION_SHAPE: &str =
    "name the relations a promise reads through as `promise<Job & { queue: Queue }>(...)`";

/// What `anabasis init` writes to `anabasis.d.ts`.
pub const DECLARATIONS: &str = r#"// Written by `anabasis init`; anabasis owns this file and rewrites it.
// The declarations `anabasis.promises.ts` is type-checked against. Nothing
// runs them: anabasis reads the promises file, it never executes it.

/**
 * Whether `held` was true of `row` at some moment of its past, as the
 * database stored it, up to the moment `row` is about (now, in a `promise`;
 * the row before the step, in a `step`):
 * `ever(j, (past) => past.status === JobStatus.CANCELLED)`. An `ever` inside
 * `held` names the row of `held`. Only in a promise over one row.
 */
export declare function ever<Row>(row: Row, held: (row: Row) => boolean): boolean;

/**
 * Something that must hold for every row of `Row` at every moment, as the
 * database stores it: `promise<Product>('stock-never-negative', p => p.stock >= 0)`.
 * `holds` may compare the row's status, enum and `Int` fields with each other
 * or with literals (an enum field with one of its values), and what a
 * provider did with the row (`gateway(p) === 'PAID'`) with its outcomes,
 * joined by `&&`, `||` and `!`, and ask `ever` about the row's past. With a
 * second parameter it must hold for every two different rows, and may also
 * compare their ids and foreign keys:
 * `promise<SeatHold>('one-active-hold-per-seat', (a, b) =>
 * a.seatId !== b.seatId || a.status !== 'ACTIVE' || b.status !== 'ACTIVE')`.
 */
export declare function promise<Row>(name: string, holds: (row: Row, other: Row) => boolean): void;

/**
 * Something that must hold for every step that changes what it names of a
 * row of `Row`, as the database stores it: `before` is the row before the
 * step, `after` the row after it. Creating the row is not a step. It must
 * hold when `before` and `after` are the same row, since a step that changes
 * nothing it names is not checked. The same expressions as `promise`, on
 * both rows, and `ever(before, ...)`:
 * `step<Job>('runs-from-the-queue', (b, a) => b.status === a.status || a.status !== JobStatus.RUNNING || b.status === JobStatus.QUEUED)`.
 */
export declare function step<Row>(name: string, holds: (before: Row, after: Row) => boolean): void;

/**
 * Treat what `fn` returns as any value: `cut(PricingService.prototype.quote)`.
 * Its statements are still followed; the reads that only fed its result leave
 * the model, which gets smaller and less precise.
 */
export declare function cut(fn: (...args: never[]) => unknown): void;

/**
 * What an outside system (a payment gateway, a carrier, a queue) has done
 * with a row: `undefined` while it has done nothing, then one of its outcomes,
 * decided once and never changed. The database does not hold it; only
 * promises read it, as `gateway(row)`.
 */
export interface Provider<Row, Outcome extends string> {
  (row: Row): Outcome | undefined;
}

/**
 * Declares an outside system that does one thing per row of `Row`, at any
 * moment, ending in one of `outcomes`:
 * `const gateway = provider<Payment, 'PAID' | 'FAILED'>('gateway', ['PAID', 'FAILED'])`.
 * `answers` and `callback` say where the code hears from it; `assume` says
 * what it can be trusted to say.
 */
export declare function provider<Row, Outcome extends string>(
  name: string,
  outcomes: readonly Outcome[],
): Provider<Row, Outcome>;

/**
 * `fn` asks the provider about one row and returns what it did, or nothing
 * (`undefined`, or a throw: a timeout, after which the provider may or may
 * not have acted). `row` names the row from `fn`'s arguments:
 * `answers(gateway, GatewayClient.prototype.charge, (paymentId) => ({ id: paymentId }))`.
 */
export declare function answers<Row, Outcome extends string, Args extends unknown[]>(
  provider: Provider<Row, Outcome>,
  fn: (...args: Args) => Promise<NoInfer<Outcome> | undefined> | NoInfer<Outcome> | undefined,
  row: (...args: Args) => Partial<Row>,
): void;

/**
 * `fn` is an entry point the provider calls to report what it did with a
 * row; `report` reads the row and the outcome from its arguments:
 * `callback(gateway, GatewayWebhookController.prototype.handle, (e) => ({ row: { id: e.paymentId }, outcome: e.status }))`.
 * A callback may arrive any number of times, late, and in any order.
 */
export declare function callback<Row, Outcome extends string, Args extends unknown[]>(
  provider: Provider<Row, Outcome>,
  fn: (...args: Args) => unknown,
  report: (...args: Args) => { row: Partial<Row>; outcome: NoInfer<Outcome> },
): void;

/**
 * What the provider can be trusted to do. Nothing assumed, it is
 * adversarial: an answer or a callback may say anything, whatever the
 * provider did. `'honest'`: it acts once per row, a callback comes after
 * that and carries what it did, and an answer says what it did or nothing
 * (a gateway sends FAILED only for a payment it never charges, and never
 * retries one it declined).
 */
export type Assumption = 'honest';

export declare function assume<Row, Outcome extends string>(
  provider: Provider<Row, Outcome>,
  ...assumptions: Assumption[]
): void;

/**
 * A lease on `Row`: a run that writes the time it took the row into `takenAt`
 * owns it for `ms` milliseconds, or until another run takes it:
 * `lease<Job>('job-lease', (j) => j.leasedAt, LEASE_MS)`. Two promises follow,
 * `<name>/after-expiry` (a run takes a row another run holds only once that
 * lease ran out) and `<name>/fenced` (a run whose lease another run took
 * writes the row no more). `ms` is a literal or an imported constant.
 */
export declare function lease<Row>(name: string, takenAt: (row: Row) => Date | null, ms: number): void;

/**
 * Inside a promise over one row, the rows of another model tied to it:
 * `rows<LedgerEntry>((e) => e.paymentId === p.id && e.kind === EntryKind.REVERSAL)`.
 * `where` compares one foreign key (or scalar key of matching type) of `Row`
 * to the promise row's id or unique field, with `===`; it may also test the
 * status, enum, and required string fields of `Row` against their values, with
 * `===` and `!==`, joined by `&&`, `||` and `!`.
 */
export declare function rows<Row>(where: (row: Row) => boolean): Rows<Row>;

/** A `Decimal` value whose ordering and equality are checked through methods. */
export interface DecimalComparable {
  gt(other: DecimalComparable | number | string): boolean;
  gte(other: DecimalComparable | number | string): boolean;
  lt(other: DecimalComparable | number | string): boolean;
  lte(other: DecimalComparable | number | string): boolean;
  eq(other: DecimalComparable | number | string): boolean;
}

/** The rows `rows(...)` selected, as the database has them committed. */
export interface Rows<Row> {
  /** How many there are. Compare it with an integer or an `Int` field of the promise's row. */
  count(): number;
  /** The total of one required `Int` or `Decimal` field over them, 0 when there are none: `.sum((e) => e.amount)`. */
  sum(field: (row: Row) => number): number;
  sum<T extends DecimalComparable>(field: (row: Row) => T): T;
  /** Each of them passes `test`, a test of their status, enum, and string fields; true when there are none. */
  every(test: (row: Row) => boolean): boolean;
  /** One of them at least passes `test`, a test of their status, enum, and string fields; false when there are none. */
  some(test: (row: Row) => boolean): boolean;
}

/**
 * Inside a promise, how many calls to `fn` (a function that leaves the
 * process: a paid API, an email) have named the promise's row so far: its
 * argument is an object, and `where` ties one of its fields to the row's id
 * and may tie others to `Int` fields of the row:
 * `calls(GeocoderClient.prototype.geocode, (c) => c.jobId === j.id && c.attempt === j.attempts) <= 1`.
 * No rollback undoes a call.
 */
export declare function calls<Arg>(fn: (arg: Arg) => unknown, where: (arg: Arg) => boolean): number;

/** The rows of an outbox: `outbox<OutboxMessage>((m) => m.topic === 'order.paid')`. */
export interface Outbox<Row> {
  readonly row: Row;
}

/**
 * The rows of `Row` a consumer is fed with; `where` compares text fields of
 * the row with literals, joined by `&&`.
 */
export declare function outbox<Row>(where: (row: Row) => boolean): Outbox<Row>;

/**
 * `handler` (an entry point) runs only for a row of the outbox that a
 * committed transaction wrote, with that row's fields as its argument, any
 * number of times (at least once):
 * `delivers(OrderPaidConsumer.prototype.onOrderPaid, outbox<OutboxMessage>((m) => m.topic === 'order.paid'))`.
 * A consumer with no `delivers` may run for any message.
 */
export declare function delivers<Row>(handler: (message: Row) => unknown, from: Outbox<Row>): void;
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
    /// `provider(...)` declarations, with `honest` from `assume`.
    pub providers: Vec<Provider>,
    /// `answers(...)`: calls that ask a provider about a row.
    pub answers: Vec<Link>,
    /// `callback(...)`: entry points a provider calls about a row.
    pub callbacks: Vec<Link>,
    /// `delivers(...)`: consumers fed by an outbox.
    pub deliveries: Vec<DeliveryDecl>,
    /// The functions some promise counts the calls of (`calls(...)`).
    pub calls: Vec<CallsDecl>,
}

/// `delivers(handler, outbox<Row>(where))`.
#[derive(Debug, Clone)]
pub struct DeliveryDecl {
    pub at: Loc,
    pub target: CutTarget,
    pub entity: String,
    /// Text fields of the row and the literal each must equal.
    pub filter: BTreeMap<String, String>,
}

/// A function some `calls(fn, where)` counts.
#[derive(Debug, Clone)]
pub struct CallsDecl {
    pub at: Loc,
    pub target: CutTarget,
    /// How the IR names it: `Class.method`, or the function's name.
    pub label: String,
    /// The fields of its argument the promises read.
    pub fields: BTreeSet<String>,
}

/// An argument of a linked function, or a property path inside it:
/// `event.paymentId` is argument 0, path `["paymentId"]`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArgPath {
    pub index: usize,
    pub path: Vec<String>,
}

/// A function linked to a provider by `answers` or `callback`.
#[derive(Debug, Clone)]
pub struct Link {
    /// The provider's name.
    pub provider: String,
    pub at: Loc,
    pub target: CutTarget,
    /// The unique field that names the row, and the argument that holds its
    /// value.
    pub row: (String, ArgPath),
    /// For a callback: the argument that carries the outcome.
    pub outcome: Option<ArgPath>,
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
    let mut reader = Reader {
        project,
        file,
        schema: &project.schema,
        consts: Vec::new(),
        calls: RefCell::new(Vec::new()),
    };
    reader.read()
}

/// Outcome names the model uses for itself; no provider may take one.
const RESERVED_OUTCOMES: [&str; 3] = [
    crate::check::model::NOT_YET,
    crate::check::model::NOTHING,
    crate::check::model::OTHER_OUTCOME,
];

struct Reader<'p, 'a> {
    project: &'p Project<'a>,
    file: &'p SourceFile<'a>,
    schema: &'p Schema,
    /// `const` names bound to providers, and the index of each in
    /// `Promises::providers`.
    consts: Vec<(String, usize)>,
    /// The functions `calls(...)` in a promise counts, as they are read.
    calls: RefCell<Vec<CallsDecl>>,
}

/// What the names in a promise's expression mean: its row parameters and
/// the shape that says which row each one is, and the model.
struct Row<'s> {
    params: Vec<&'s str>,
    shape: Shape,
    model: &'s str,
    providers: &'s [Provider],
    /// The relations the type argument lets the promise read through
    /// (`promise<Job & { queue: Queue }>`): relation field, foreign key,
    /// related model.
    relations: Vec<(String, String, String)>,
    /// Inside the function of an `ever`.
    in_ever: bool,
    /// The promise's own row: `rows(...)` of another model may appear. Not
    /// inside the filter or test of a `rows(...)`, which speak of its rows.
    top: bool,
    /// Inside the filter or test of a `rows(...)`: required `String` fields
    /// may be compared with string literals.
    allow_strings: bool,
}

/// Which rows a promise's parameters are.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Shape {
    /// One row (or the row of an `ever`'s function).
    One,
    /// Two different rows, named by their parameters.
    Two,
    /// The row before and the row after a step.
    Step,
}

impl Row<'_> {
    /// The `row` a field of parameter `i` carries in the IR.
    fn tag(&self, i: usize) -> Option<String> {
        match self.shape {
            Shape::One => None,
            Shape::Two => Some(self.params[i].to_owned()),
            Shape::Step => Some(if i == 0 { BEFORE } else { AFTER }.to_owned()),
        }
    }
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

    fn read(&mut self) -> Result<Promises, Report> {
        let mut out = Promises::default();
        let mut names = BTreeSet::new();
        for stmt in &self.file.program.body {
            match stmt {
                Statement::ImportDeclaration(_) => {}
                Statement::VariableDeclaration(v) => {
                    let p = self.provider_decl(v, &out.providers)?;
                    out.providers.push(p);
                }
                Statement::ExpressionStatement(e) => {
                    let Expression::CallExpression(call) = &e.expression else {
                        return Err(self.error(
                            e.span,
                            "only `promise<Model>(name, row => ...)`, `step<Model>(name, (before, after) => ...)` and `cut(fn)` calls may follow the imports",
                        ));
                    };
                    let callee = match &call.callee {
                        Expression::Identifier(id) => id.name.as_str(),
                        other => {
                            return Err(
                                self.error(other.span(), "call `promise`, `step` or `cut` by name")
                            );
                        }
                    };
                    match callee {
                        "answers" | "callback" => {
                            let link = self.link(call, callee == "callback", &out.providers)?;
                            if callee == "callback" {
                                out.callbacks.push(link);
                            } else {
                                out.answers.push(link);
                            }
                        }
                        "assume" => self.assume(call, &mut out.providers)?,
                        "promise" | "step" | "lease" => {
                            let declared = match callee {
                                "promise" => {
                                    vec![self.promise(call, PromiseKind::Always, &out.providers)?]
                                }
                                "step" => {
                                    vec![self.promise(call, PromiseKind::Step, &out.providers)?]
                                }
                                _ => self.lease(call)?,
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
                        "cut" => out.cuts.push(self.cut(call)?),
                        "delivers" => out.deliveries.push(self.delivers(call)?),
                        other => {
                            return Err(self.error(
                                call.callee.span(),
                                format!("`{other}` is not `promise`, `step`, `lease`, `cut`, `answers`, `callback`, `assume` or `delivers`"),
                            ));
                        }
                    }
                }
                other => {
                    return Err(self.error(
                        other.span(),
                        "only imports, `const x = provider(...)`, and `promise`, `step`, `lease`, `cut`, `answers`, `callback`, `assume` and `delivers` calls may be in this file",
                    ));
                }
            }
        }
        out.calls = self.calls.take();
        for d in &out.deliveries {
            if out
                .deliveries
                .iter()
                .filter(|o| same_target(&o.target, &d.target))
                .count()
                > 1
            {
                return Err(miette!(
                    "{}: `delivers` links this consumer a second time",
                    d.at
                ));
            }
        }
        Ok(out)
    }

    /// The model a type argument names, through an alias it was imported
    /// under (`import type { Order as Stock }` names Order).
    fn model_of(&self, ty: &'a TSType<'a>, span: Span) -> Result<String, Report> {
        Ok(match ty {
            TSType::TSTypeReference(r) => match &r.type_name {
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
                return Err(self.error(span, "write the model as a type: `Payment`"));
            }
        })
    }

    /// `const gateway = provider<Payment, 'PAID' | 'FAILED'>('gateway', ['PAID', 'FAILED'])`.
    fn provider_decl(
        &mut self,
        v: &'a oxc_ast::ast::VariableDeclaration<'a>,
        declared: &[Provider],
    ) -> Result<Provider, Report> {
        let shape = "declare a provider as `const gateway = provider<Model, 'A' | 'B'>('gateway', ['A', 'B'])`";
        let [d] = v.declarations.as_slice() else {
            return Err(self.error(v.span, shape));
        };
        let (Some(id), Some(Expression::CallExpression(call))) =
            (d.id.get_binding_identifier(), &d.init)
        else {
            return Err(self.error(v.span, shape));
        };
        if v.kind != oxc_ast::ast::VariableDeclarationKind::Const
            || !matches!(&call.callee, Expression::Identifier(c) if c.name == "provider")
        {
            return Err(self.error(v.span, shape));
        }
        let model = match call.type_arguments.as_deref().map(|t| t.params.as_slice()) {
            Some([ty, _]) => self.model_of(ty, call.span)?,
            _ => {
                return Err(self.error(
                    call.span,
                    "write the model and the outcomes as type arguments: `provider<Payment, 'PAID' | 'FAILED'>(...)`",
                ));
            }
        };
        if self.schema.model(&model).is_none() {
            return Err(self.error(
                call.span,
                format!("`{model}` is not a model in prisma/schema.prisma"),
            ));
        }
        let [name, outcomes] = call.arguments.as_slice() else {
            return Err(self.error(call.span, shape));
        };
        let oxc_ast::ast::Argument::StringLiteral(name) = name else {
            return Err(self.error(name.span(), "the provider's name must be a string literal"));
        };
        let name = name.value.as_str().unwrap_or_default().to_owned();
        if name.is_empty() {
            return Err(self.error(call.span, "the provider's name is empty"));
        }
        if declared.iter().any(|p| p.name == name) {
            return Err(self.error(
                call.span,
                format!("a provider named `{name}` is declared above"),
            ));
        }
        let oxc_ast::ast::Argument::ArrayExpression(list) = outcomes else {
            return Err(self.error(
                outcomes.span(),
                "list the outcomes as string literals: `['PAID', 'FAILED']`",
            ));
        };
        let mut values = Vec::new();
        for item in &list.elements {
            let oxc_ast::ast::ArrayExpressionElement::StringLiteral(s) = item else {
                return Err(self.error(item.span(), "an outcome must be a string literal"));
            };
            let o = s.value.as_str().unwrap_or_default().to_owned();
            if o.is_empty() || RESERVED_OUTCOMES.contains(&o.as_str()) {
                return Err(self.error(s.span, format!("`{o}` cannot be an outcome")));
            }
            if values.contains(&o) {
                return Err(self.error(s.span, format!("`{o}` is listed twice")));
            }
            values.push(o);
        }
        if values.is_empty() {
            return Err(self.error(list.span, "a provider needs at least one outcome"));
        }
        self.consts
            .push((id.name.as_str().to_owned(), declared.len()));
        Ok(Provider {
            name,
            entity: model,
            outcomes: values,
            honest: false,
            at: self.loc(v.span),
        })
    }

    /// The provider a `const` name stands for.
    fn provider_arg(
        &self,
        e: Option<&'a Expression<'a>>,
        span: Span,
        providers: &[Provider],
    ) -> Result<usize, Report> {
        match e {
            Some(Expression::Identifier(id)) => self
                .consts
                .iter()
                .find(|(n, _)| n == id.name.as_str())
                .map(|(_, i)| *i)
                .filter(|i| *i < providers.len())
                .ok_or_else(|| {
                    self.error(
                        id.span,
                        format!("`{}` is not a provider declared above", id.name),
                    )
                }),
            _ => Err(self.error(span, "name a provider declared above")),
        }
    }

    /// `assume(gateway, 'honest')`.
    fn assume(
        &self,
        call: &'a oxc_ast::ast::CallExpression<'a>,
        providers: &mut [Provider],
    ) -> Result<(), Report> {
        let mut args = call.arguments.iter();
        let i = self.provider_arg(
            args.next().and_then(|a| a.as_expression()),
            call.span,
            providers,
        )?;
        let mut any = false;
        for a in args {
            match a {
                oxc_ast::ast::Argument::StringLiteral(s) if s.value.as_str() == Some("honest") => {
                    providers[i].honest = true;
                    any = true;
                }
                other => {
                    return Err(self.error(other.span(), "the only assumption is `'honest'`"));
                }
            }
        }
        if !any {
            return Err(self.error(
                call.span,
                "say what is assumed: `assume(gateway, 'honest')`",
            ));
        }
        Ok(())
    }

    /// `answers(p, fn, (a) => ({ id: a }))` or
    /// `callback(p, fn, (e) => ({ row: { id: e.paymentId }, outcome: e.status }))`.
    fn link(
        &self,
        call: &'a oxc_ast::ast::CallExpression<'a>,
        is_callback: bool,
        providers: &[Provider],
    ) -> Result<Link, Report> {
        let what = if is_callback { "callback" } else { "answers" };
        let [p, f, map] = call.arguments.as_slice() else {
            return Err(self.error(
                call.span,
                format!("`{what}` takes a provider, a function and an arrow function"),
            ));
        };
        let i = self.provider_arg(p.as_expression(), p.span(), providers)?;
        let provider = &providers[i];
        let target = self.fn_target(f.as_expression(), f.span(), what)?;
        let oxc_ast::ast::Argument::ArrowFunctionExpression(arrow) = map else {
            return Err(self.error(map.span(), "write the mapping as an arrow function"));
        };
        let mut params = Vec::new();
        for item in &arrow.params.items {
            match item.pattern.get_binding_identifier() {
                Some(id) if item.initializer.is_none() => params.push(id.name.as_str()),
                _ => return Err(self.error(item.span, "a parameter must be a plain name")),
            }
        }
        let body = match &arrow.body {
            ArrowFunctionBody::FunctionBody(_) => None,
            other => other.as_expression(),
        };
        let Some(body) = body.map(strip_parens) else {
            return Err(self.error(arrow.span, "the mapping's body must be one object literal"));
        };
        let props = object_props(body).ok_or_else(|| {
            self.error(body.span(), "the mapping's body must be one object literal")
        })?;
        let (row, outcome) = if is_callback {
            let mut row = None;
            let mut outcome = None;
            for (key, value, span) in props {
                match key.as_str() {
                    "row" => row = Some((value, span)),
                    "outcome" => outcome = Some(self.arg_path(value, &params)?),
                    other => {
                        return Err(
                            self.error(span, format!("`{other}` is not `row` or `outcome`"))
                        );
                    }
                }
            }
            let (Some((row, span)), Some(outcome)) = (row, outcome) else {
                return Err(self.error(body.span(), "give both `row` and `outcome`"));
            };
            let props = object_props(strip_parens(row)).ok_or_else(|| {
                self.error(
                    span,
                    "`row` must be an object literal: `{ id: e.paymentId }`",
                )
            })?;
            (
                self.row_of(props, &params, &provider.entity, span)?,
                Some(outcome),
            )
        } else {
            (
                self.row_of(props, &params, &provider.entity, body.span())?,
                None,
            )
        };
        Ok(Link {
            provider: provider.name.clone(),
            at: self.loc(call.span),
            target,
            row,
            outcome,
        })
    }

    /// `{ id: a }`: one unique field of `model`, from an argument.
    fn row_of(
        &self,
        props: Vec<(String, &'a Expression<'a>, Span)>,
        params: &[&str],
        model: &str,
        span: Span,
    ) -> Result<(String, ArgPath), Report> {
        let [(field, value, fspan)] = props.as_slice() else {
            return Err(self.error(span, "name the row by one unique field: `{ id: ... }`"));
        };
        let def = self.schema.model(model).expect("checked at the provider");
        if !def.unique_fields().any(|f| f.name == *field) {
            return Err(self.error(
                *fspan,
                format!("`{field}` is not a unique field of {model}"),
            ));
        }
        Ok((field.clone(), self.arg_path(value, params)?))
    }

    /// `e.paymentId`: an argument of the linked function, or a property path
    /// inside it.
    fn arg_path(&self, e: &'a Expression<'a>, params: &[&str]) -> Result<ArgPath, Report> {
        let mut path = Vec::new();
        let mut cur = strip_parens(e);
        loop {
            match cur {
                Expression::StaticMemberExpression(m) => {
                    path.push(m.property.name.as_str().to_owned());
                    cur = strip_parens(&m.object);
                }
                Expression::Identifier(id) => {
                    let Some(index) = params.iter().position(|p| *p == id.name.as_str()) else {
                        break;
                    };
                    path.reverse();
                    return Ok(ArgPath { index, path });
                }
                _ => break,
            }
        }
        Err(self.error(
            e.span(),
            "name an argument or a property of one: `e.paymentId`",
        ))
    }

    fn promise(
        &self,
        call: &'a oxc_ast::ast::CallExpression<'a>,
        kind: PromiseKind,
        providers: &[Provider],
    ) -> Result<UserPromise, Report> {
        // `Job & { queue: Queue }`: a row of Job, which the promise may read
        // its queue through.
        let mut through = Vec::new();
        let ty = match call.type_arguments.as_deref().map(|t| t.params.as_slice()) {
            Some([TSType::TSIntersectionType(i)]) => match i.types.as_slice() {
                [
                    first @ TSType::TSTypeReference(_),
                    TSType::TSTypeLiteral(lit),
                ] => {
                    for member in &lit.members {
                        let oxc_ast::ast::TSSignature::TSPropertySignature(p) = member else {
                            return Err(self.error(lit.span, RELATION_SHAPE));
                        };
                        let key = p
                            .key
                            .static_name()
                            .and_then(|k| k.into_cow_str())
                            .map(|k| k.into_owned());
                        let (Some(key), Some(ann)) = (key, &p.type_annotation) else {
                            return Err(self.error(p.span, RELATION_SHAPE));
                        };
                        let target = self.model_of(&ann.type_annotation, p.span)?;
                        through.push((key, target, p.span));
                    }
                    Some(first)
                }
                _ => return Err(self.error(i.span, RELATION_SHAPE)),
            },
            Some([ty]) => Some(ty),
            _ => None,
        };
        let callee = match kind {
            PromiseKind::Always => "promise",
            PromiseKind::Step => "step",
        };
        let model = match ty {
            // The model the type names, through an alias it was imported
            // under (`import type { Order as Stock }` names Order).
            Some(TSType::TSTypeReference(r)) => match &r.type_name {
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
                    format!("write the model as the type argument: `{callee}<Product>(...)`"),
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
            let example = match kind {
                PromiseKind::Always => "promise<Product>('name', (p) => ...)",
                PromiseKind::Step => "step<Job>('name', (before, after) => ...)",
            };
            return Err(self.error(
                call.span,
                format!("`{callee}` takes a name and a function: `{example}`"),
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
        let (min, expected) = match kind {
            PromiseKind::Always => (1, "one parameter, the row, or two, two different rows"),
            PromiseKind::Step => (
                2,
                "the row before and the row after: `(before, after) => ...`",
            ),
        };
        if items.len() < min || items.len() > 2 || arrow.params.rest.is_some() {
            return Err(self.error(arrow.params.span, format!("the function takes {expected}")));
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
        let shape = match (kind, params.len()) {
            (PromiseKind::Step, _) => Shape::Step,
            (PromiseKind::Always, 2) => Shape::Two,
            (PromiseKind::Always, _) => Shape::One,
        };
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
        let rows: Vec<String> = if shape == Shape::Two {
            params.iter().map(|p| (*p).to_owned()).collect()
        } else {
            Vec::new()
        };
        let mut relations = Vec::new();
        for (name, target, span) in through {
            let rel = model_def.field(&name).and_then(|f| {
                let (fks, _) = f.relation.as_ref()?;
                let [fk] = fks.as_slice() else { return None };
                (f.ty == target).then(|| fk.clone())
            });
            let Some(fk) = rel else {
                return Err(self.error(
                    span,
                    format!(
                        "`{name}` is not a relation of {model} to {target} through one foreign key"
                    ),
                ));
            };
            if model_def.field(&fk).is_some_and(|f| f.optional) {
                return Err(self.error(
                    span,
                    format!("`{fk}` may be null: a promise reads through required relations only"),
                ));
            }
            if params.len() == 2 {
                return Err(self.error(
                    span,
                    "a promise over two rows reads no relation: give it one row",
                ));
            }
            relations.push((name, fk, target));
        }
        let row = Row {
            params,
            shape,
            model: &model_def.name,
            providers,
            relations,
            in_ever: false,
            top: true,
            allow_strings: false,
        };
        let holds = self.expr(&row, body)?;
        // The rows of one model are tied to the promise's row by one foreign
        // key: the model counts them on the row that key names. A promise
        // whose model rewrites its related rows counts no calls.
        let mut related = Vec::new();
        holds.related(&mut related);
        for (i, r) in related.iter().enumerate() {
            if let Some(other) = related[..i].iter().find(|o| {
                o.entity == r.entity && (o.field != r.field || o.references != r.references)
            }) {
                return Err(self.error(
                    call.span,
                    format!(
                        "the rows of {} are tied to the row by `{}` and by `{}`: one promise may use one foreign key of a model",
                        r.entity, other.field, r.field
                    ),
                ));
            }
        }
        if related.iter().any(|r| r.rewritten()) {
            let mut counts = Vec::new();
            holds.counts(&mut counts);
            if counts.iter().any(|t| matches!(t, Term::Calls { .. })) {
                return Err(self.error(
                    call.span,
                    "a promise that filters or sums related rows cannot also count calls: write two promises",
                ));
            }
        }
        if !holds.vias().is_empty() {
            let mut evers = Vec::new();
            holds.evers(&mut evers);
            if !evers.is_empty() {
                return Err(self.error(
                    arrow.span,
                    "a promise that reads a related row has no `ever`: the model keeps no history of that row",
                ));
            }
            let mut counts = Vec::new();
            holds.counts(&mut counts);
            if !counts.is_empty() || !related.is_empty() {
                return Err(self.error(
                    arrow.span,
                    "a promise that reads a related row counts nothing: the model of the related row holds no counts",
                ));
            }
        }
        // The model of a promise counts every number in one unit.
        let mut named = BTreeSet::new();
        holds.fields(&mut named);
        let mut scales: BTreeSet<u32> = named
            .iter()
            .filter(|f| {
                model_def
                    .field(f)
                    .is_some_and(|f| f.ty == "Int" || f.scale.is_some())
            })
            .map(|f| self.scale(&row, f).unwrap_or(0))
            .collect();
        for r in &related {
            if r.of.is_some() {
                scales.insert(self.sum_scale(r).unwrap_or(0));
            }
        }
        if scales.len() > 1 {
            return Err(self.error(
                body.span(),
                "names numbers with different decimal places (an `Int` is 0): the model of a promise counts in one unit; write one promise per unit",
            ));
        }
        // The model sees a step only when something the promise names
        // changes: a write of other fields, or of fields nothing tracks, is
        // not in it. So a step promise must hold whenever before and after
        // are the same row; otherwise such a write could break it unseen.
        if kind == PromiseKind::Step && !holds_on_an_unchanged_row(&holds) {
            return Err(self.error(
                arrow.span,
                "a step promise must hold when the row is the same before and after (a step that changes nothing it names is not checked): add `before.status === after.status ||` or the like",
            ));
        }
        Ok(UserPromise {
            name,
            entity: model,
            kind,
            at: self.loc(call.span),
            rows,
            rule: Rule::Holds(holds),
        })
    }

    /// `lease<Job>('job-lease', (j) => j.leasedAt, LEASE_MS)`: the two
    /// promises of a lease on a `DateTime` field, for `ms` milliseconds.
    fn lease(
        &self,
        call: &'a oxc_ast::ast::CallExpression<'a>,
    ) -> Result<Vec<UserPromise>, Report> {
        let model = match call.type_arguments.as_deref().map(|t| t.params.as_slice()) {
            Some([ty]) => self.model_of(ty, call.span)?,
            _ => {
                return Err(self.error(
                    call.span,
                    "write the model as the type argument: `lease<Job>(...)`",
                ));
            }
        };
        let Some(model_def) = self.schema.model(&model) else {
            return Err(self.error(
                call.span,
                format!("`{model}` is not a model in prisma/schema.prisma"),
            ));
        };
        let [name, taken, ms] = call.arguments.as_slice() else {
            return Err(self.error(
                call.span,
                "`lease` takes a name, the field that holds when the row was taken, and the lease's length in milliseconds: `lease<Job>('job-lease', (j) => j.leasedAt, 30_000)`",
            ));
        };
        let name = match name {
            oxc_ast::ast::Argument::StringLiteral(s)
                if !s.value.as_str().unwrap_or_default().is_empty() =>
            {
                s.value.as_str().unwrap_or_default().to_owned()
            }
            other => {
                return Err(self.error(
                    other.span(),
                    "the lease's name must be a non-empty string literal",
                ));
            }
        };
        let oxc_ast::ast::Argument::ArrowFunctionExpression(arrow) = taken else {
            return Err(self.error(
                taken.span(),
                "name the field with an arrow function: `(j) => j.leasedAt`",
            ));
        };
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
                "the function's body must be one expression: `(j) => j.leasedAt`",
            ));
        };
        let field = match body {
            Expression::StaticMemberExpression(m) if matches!(&m.object, Expression::Identifier(id) if id.name == param) => {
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
            return Err(self.error(ms.span(), "a lease lasts a positive number of milliseconds"));
        }
        Ok(LeaseKind::ALL
            .iter()
            .map(|kind| UserPromise {
                rows: Vec::new(),
                name: format!("{name}/{}", kind.suffix()),
                entity: model.clone(),
                kind: PromiseKind::Always,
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
            Expression::CallExpression(c) if is_rows_method(e) => self.every_some(row, c),
            Expression::CallExpression(call)
                if matches!(&call.callee, Expression::Identifier(id) if id.name == "ever") =>
            {
                self.ever(row, call)
            }
            Expression::CallExpression(call) => {
                let method = call
                    .callee
                    .as_member_expression()
                    .and_then(|m| m.static_property_name().map(|p| (m, p)));
                let Some((member, op)) = method.and_then(|(m, p)| p.as_str().and_then(decimal_op).map(|op| (m, op)))
                else {
                    return Err(self.error(
                        call.span,
                        "not supported in a promise: a Decimal compares with .gt, .gte, .lt, .lte or .eq",
                    ));
                };
                let [arg] = call.arguments.as_slice() else {
                    return Err(self.error(call.span, "a comparison takes one argument"));
                };
                let Some(arg) = arg.as_expression() else {
                    return Err(self.error(call.span, "a comparison takes one argument"));
                };
                let left = match strip_parens(member.object()) {
                    Expression::CallExpression(c) if is_rows_method(strip_parens(member.object())) => {
                        self.aggregate(row, c)?
                    }
                    other => self.term(row, other)?,
                };
                let left_is_decimal = match &left {
                    Term::Field { field, .. } => self.scale(row, field).is_some(),
                    Term::Sum { sum } => self.sum_scale(sum).is_some(),
                    _ => false,
                };
                if !left_is_decimal {
                    return Err(self.error(
                        member.object().span(),
                        "Decimal.js methods compare a `Decimal` field or `Decimal` sum",
                    ));
                }
                let right = match arg.without_parentheses() {
                    Expression::StringLiteral(lit) => {
                        match parse_decimal(lit.value.as_str().unwrap_or_default()) {
                            Some(Val::Int(n)) => Term::Int(n),
                            Some(Val::Dec { dec }) => Term::Dec { dec },
                            _ => return Err(self.error(lit.span, "not a decimal number")),
                        }
                    }
                    Expression::CallExpression(c) if is_rows_method(arg.without_parentheses()) => {
                        let t = self.aggregate(row, c)?;
                        if !matches!(&t, Term::Sum { sum } if self.sum_scale(sum).is_some()) {
                            return Err(self.error(
                                c.span,
                                "compare a `Decimal` with a `Decimal` field, a `Decimal` sum, or a number",
                            ));
                        }
                        t
                    }
                    other => self.term(row, other)?,
                };
                self.comparison(row, call.span, left, op, right)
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
                if let Some(e) = self.provider_cmp(row, b.span, &b.left, op, &b.right)? {
                    return Ok(e);
                }
                if is_rows_method(strip_parens(&b.left)) || is_rows_method(strip_parens(&b.right)) {
                    return self.aggregate_cmp(row, &b.left, op, &b.right);
                }
                let left = self.term(row, &b.left)?;
                let right = self.term(row, &b.right)?;
                for t in [&left, &right] {
                    if let Term::Field { field, .. } = t
                        && self.scale(row, field).is_some()
                    {
                        return Err(self.error(
                            b.span,
                            format!("`{field}` is a Decimal: compare it with its methods (`.gte(0)`, `.lt(...)`, `.eq(...)`)"),
                        ));
                    }
                }
                self.comparison(row, b.span, left, op, right)
            }
            other => Err(self.error(
                other.span(),
                "not supported in a promise: use comparisons of the row's fields joined by &&, || and !",
            )),
        }
    }

    /// The decimal places of a `Decimal` field of the row's model.
    fn scale(&self, row: &Row<'_>, field: &str) -> Option<u32> {
        // In the unit the model counts in.
        self.schema
            .model(row.model)?
            .field(field)?
            .scale
            .map(crate::ir::unit_scale)
    }

    /// The decimal places of the field totalled by a `Term::Sum`.
    fn sum_scale(&self, r: &RelatedRows) -> Option<u32> {
        let field = r.of.as_deref()?;
        self.schema
            .model(&r.entity)?
            .field(field)?
            .scale
            .map(crate::ir::unit_scale)
    }

    /// The unit scale of a numeric field or sum term (0 for `Int`).
    fn term_scale(&self, row: &Row<'_>, t: &Term) -> Option<u32> {
        match t {
            Term::Field { field, .. } => Some(self.scale(row, field).unwrap_or(0)),
            Term::Sum { sum } => Some(self.sum_scale(sum).unwrap_or(0)),
            _ => None,
        }
    }

    /// `gateway(p) === 'PAID'` or `gateway(p) !== undefined`, either way
    /// round; `None` when neither side reads a provider.
    fn provider_cmp(
        &self,
        row: &Row<'_>,
        span: Span,
        left: &'a Expression<'a>,
        op: CmpOp,
        right: &'a Expression<'a>,
    ) -> Result<Option<Expr>, Report> {
        let read = |e: &'a Expression<'a>| -> Result<Option<usize>, Report> {
            let Expression::CallExpression(c) = strip_parens(e) else {
                return Ok(None);
            };
            let Expression::Identifier(callee) = &c.callee else {
                return Ok(None);
            };
            let Some(&(_, i)) = self.consts.iter().find(|(n, _)| n == callee.name.as_str()) else {
                return Ok(None);
            };
            // What a provider did is the present only: the model keeps no
            // history of it, and the model of two rows holds no provider (one
            // that acts once per row would need one per row).
            if row.shape == Shape::Two {
                return Err(self.error(
                    c.span,
                    "a promise over two rows cannot read a provider: write it over one row",
                ));
            }
            if row.shape == Shape::Step || row.in_ever {
                return Err(self.error(
                    c.span,
                    "what a provider did can be read in a `promise` only, outside `ever`",
                ));
            }
            match c.arguments.as_slice() {
                [oxc_ast::ast::Argument::Identifier(a)] if a.name.as_str() == row.params[0] => {}
                _ => {
                    return Err(self.error(
                        c.span,
                        format!(
                            "a provider reads the row: `{}({})`",
                            callee.name, row.params[0]
                        ),
                    ));
                }
            }
            if row.providers[i].entity != row.model {
                return Err(self.error(
                    c.span,
                    format!(
                        "`{}` acts on {}, not on {}",
                        callee.name, row.providers[i].entity, row.model
                    ),
                ));
            }
            Ok(Some(i))
        };
        let (i, other) = match (read(left)?, read(right)?) {
            (Some(i), None) => (i, right),
            (None, Some(i)) => (i, left),
            (None, None) => return Ok(None),
            (Some(_), Some(_)) => {
                return Err(self.error(span, "compare what a provider did with an outcome"));
            }
        };
        let provider = &row.providers[i];
        let value = match strip_parens(other) {
            Expression::StringLiteral(s) => {
                let o = s.value.as_str().unwrap_or_default().to_owned();
                if !provider.outcomes.contains(&o) {
                    return Err(self.error(
                        s.span,
                        format!(
                            "`{o}` is not an outcome of `{}` (it has {})",
                            provider.name,
                            provider.outcomes.join(", ")
                        ),
                    ));
                }
                Some(o)
            }
            Expression::Identifier(id) if id.name == "undefined" => None,
            other => {
                return Err(self.error(
                    other.span(),
                    "compare what a provider did with one of its outcomes, or `undefined`",
                ));
            }
        };
        let negated = match op {
            CmpOp::Eq => false,
            CmpOp::Ne => true,
            _ => return Err(self.error(span, "compare what a provider did with === or !==")),
        };
        Ok(Some(Expr::Outcome {
            provider: provider.name.clone(),
            negated,
            outcomes: vec![value],
        }))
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
        // The model a field term is of: the row's, or the related one's.
        let model_of_term = |t: &Term| match t {
            Term::Field { via: Some(fk), .. } => row
                .relations
                .iter()
                .find(|(_, f, _)| f == fk)
                .and_then(|(_, _, target)| self.schema.model(target))
                .unwrap_or(model),
            _ => model,
        };
        let kind = |t: &Term| match t {
            Term::Field { via: Some(_), .. } => Kind::Status,
            Term::Field { field, .. } => match model.field(field) {
                Some(f) if f.ty == "Int" || f.ty == "Decimal" => Kind::Int,
                _ if model.relations().iter().any(|(fk, ..)| fk.name == *field) => Kind::Ref,
                _ => Kind::Status,
            },
            Term::Int(_)
            | Term::Dec { .. }
            | Term::Count { .. }
            | Term::Sum { .. }
            | Term::Calls { .. } => Kind::Int,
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
        let counted = |t: &Term| matches!(t, Term::Count { .. } | Term::Calls { .. });
        if counted(&left) || counted(&right) {
            // A count is compared with a literal or an `Int` field of the row.
            if counted(&left) && counted(&right) {
                return Err(self.error(
                    span,
                    "compare a count with an integer or an `Int` field of the row",
                ));
            }
            if row.params.len() == 2 {
                return Err(self.error(
                    span,
                    "a promise over two rows, or about a step, cannot count rows or calls: write it with `promise` over one row",
                ));
            }
            return Ok(Expr::Cmp { left, op, right });
        }
        if (matches!(left, Term::Sum { .. }) || matches!(right, Term::Sum { .. }))
            && row.params.len() == 2
        {
            return Err(self.error(
                span,
                "a promise over two rows, or about a step, cannot sum rows: write it with `promise` over one row",
            ));
        }
        if !matches!(left, Term::Field { .. } | Term::Sum { .. })
            && !matches!(right, Term::Field { .. } | Term::Sum { .. })
        {
            return Err(self.error(span, "compares two literals: name a field of the row"));
        }
        if lk == Kind::Int {
            // Every literal must be a whole number of the units the model
            // counts in, and two fields must count the same units.
            let scales: Vec<u32> = [&left, &right]
                .into_iter()
                .filter_map(|t| self.term_scale(row, t))
                .collect();
            if scales.windows(2).any(|w| w[0] != w[1]) {
                return Err(self.error(
                    span,
                    "compares fields with different decimal places: the model counts one unit per promise",
                ));
            }
            let scale = scales[0];
            for t in [&left, &right] {
                let fits = match t {
                    Term::Int(n) => crate::ir::scaled(*n, scale).is_some(),
                    Term::Dec { dec } => dec.units(scale).is_some(),
                    _ => true,
                };
                if !fits {
                    return Err(self.error(
                        span,
                        format!("the literal is not a whole number of the field's units, or is too large for the model (it counts in 10^-{scale}, at most {} units)", crate::ir::MAX_UNITS),
                    ));
                }
            }
        }
        if lk == Kind::Status {
            if !matches!(op, CmpOp::Eq | CmpOp::Ne) {
                return Err(self.error(span, "a status or enum is compared with === or !== only"));
            }
            match (&left, &right) {
                // In a step, a field before with the same field after.
                (
                    Term::Field {
                        field: fa,
                        row: Some(a),
                        ..
                    },
                    Term::Field {
                        field: fb,
                        row: Some(b),
                        ..
                    },
                ) if a != b && fa == fb => {}
                (Term::Field { .. }, Term::Field { .. }) => {
                    return Err(self.error(
                        span,
                        "compare the status or enum field with one of its values",
                    ));
                }
                _ => {}
            }
            // The values of the field on the other side: the status's
            // states, or the values of another enum field. String fields in a
            // `rows(...)` filter accept any string literal.
            let (field, field_model) = [&left, &right]
                .into_iter()
                .find_map(|t| match t {
                    Term::Field { field, .. } => Some((field.as_str(), model_of_term(t))),
                    _ => None,
                })
                .expect("one side is a field");
            let is_string_field = field_model.field(field).is_some_and(|f| f.ty == "String");
            if !is_string_field {
                let values = field_model
                    .field(field)
                    .and_then(|f| self.schema.enum_def(&f.ty))
                    .map(|e| e.values.iter().map(|(v, _)| v.clone()).collect::<Vec<_>>())
                    .unwrap_or_default();
                let what = if field == "status" {
                    "a status"
                } else {
                    "a value"
                };
                for t in [&left, &right] {
                    if let Term::State(s) = t
                        && !values.contains(s)
                    {
                        return Err(self.error(
                            span,
                            format!(
                                "`{s}` is not {what} of {}.{field} (it has {})",
                                row.model,
                                values.join(", ")
                            ),
                        ));
                    }
                }
            }
        }
        Ok(Expr::Cmp { left, op, right })
    }

    fn term(&self, row: &Row<'_>, e: &'a Expression<'a>) -> Result<Term, Report> {
        let model = self.schema.model(row.model).expect("checked by the caller");
        match e {
            Expression::ParenthesizedExpression(p) => self.term(row, &p.expression),
            Expression::NumericLiteral(n) => number(n.value)
                .ok_or_else(|| self.error(n.span, "not a decimal number")),
            Expression::UnaryExpression(u) if u.operator == UnaryOperator::UnaryNegation => {
                match &u.argument {
                    Expression::NumericLiteral(n) => number(-n.value)
                        .ok_or_else(|| self.error(n.span, "not a decimal number")),
                    other => Err(self.error(other.span(), "only a number may be negated")),
                }
            }
            Expression::StringLiteral(s) => {
                Ok(Term::State(s.value.as_str().unwrap_or_default().to_owned()))
            }
            // `j.queue.status`: the status of the row a relation names.
            Expression::StaticMemberExpression(m)
                if matches!(&m.object, Expression::StaticMemberExpression(_)) =>
            {
                let Expression::StaticMemberExpression(inner) = &m.object else {
                    unreachable!("matched above")
                };
                let (Expression::Identifier(object), relation) =
                    (&inner.object, inner.property.name.as_str())
                else {
                    return Err(self.error(m.span, "name a field of the row: `p.field`"));
                };
                let Some((_, fk, target)) = row
                    .relations
                    .iter()
                    .find(|(name, ..)| name == relation)
                    .filter(|_| row.params.contains(&object.name.as_str()))
                    // Not in a step's rows, nor in an `ever`: the model keeps
                    // no history of the related row.
                    .filter(|_| row.shape == Shape::One && !row.in_ever)
                else {
                    return Err(self.error(
                        inner.span,
                        format!(
                            "`{relation}` is not a relation the type argument names: `promise<{} & {{ {relation}: Model }}>`",
                            row.model
                        ),
                    ));
                };
                let key = m.property.name.as_str();
                let target_def = self.schema.model(target).expect("a model of the schema");
                let is_enum = target_def
                    .field(key)
                    .is_some_and(|f| self.schema.enum_def(&f.ty).is_some() && !f.optional && !f.list);
                if !is_enum {
                    return Err(self.error(
                        m.span,
                        format!("through a relation, a promise reads the related row's status only (an enum field of {target})"),
                    ));
                }
                Ok(Term::Field {
                    field: key.into(),
                    row: None,
                    via: Some(fk.clone()),
                })
            }
            Expression::CallExpression(c) => self.count_term(row, c),
            Expression::StaticMemberExpression(m) => {
                let Expression::Identifier(object) = &m.object else {
                    return Err(self.error(m.span, "name a field of the row: `p.field`"));
                };
                let key = m.property.name.as_str();
                let param = row.params.iter().position(|p| *p == object.name.as_str());
                if let Some(i) = param {
                    let Some(field) = model.field(key) else {
                        return Err(self.error(
                            m.span,
                            format!("{} has no field `{key}`", row.model),
                        ));
                    };
                    let is_enum = self.schema.enum_def(&field.ty).is_some();
                    let is_ref = model.relations().iter().any(|(fk, ..)| fk.name == key);
                    let is_string_filter = row.allow_strings && field.ty == "String";
                    // Only the model of two rows holds foreign keys: in any
                    // other, a key would read as nothing the model tracks.
                    if is_ref && row.shape != Shape::Two {
                        return Err(self.error(
                            m.span,
                            format!(
                                "`{key}` is a foreign key: only a promise over two rows may name one, `(a, b) => a.{key} !== b.{key} || ...`"
                            ),
                        ));
                    }
                    if !is_enum
                        && !is_ref
                        && !is_string_filter
                        && field.ty != "Int"
                        && field.ty != "Decimal"
                    {
                        return Err(self.error(
                            m.span,
                            format!(
                                "`{key}` is a {}: a promise may name the status, enum, `Int` and `Decimal` fields and foreign keys only",
                                field.ty
                            ),
                        ));
                    }
                    if field.ty == "Decimal" && field.scale.is_none() {
                        return Err(self.error(
                            m.span,
                            format!("`{key}` is a `numeric` with no scale: it keeps every decimal place, which the model cannot count; declare `@db.Decimal(p, s)`"),
                        ));
                    }
                    if field.optional || field.list {
                        return Err(self.error(
                            m.span,
                            format!("`{key}` may be null or a list: a promise may name required fields only"),
                        ));
                    }
                    return Ok(Term::Field {
                        field: key.into(),
                        row: row.tag(i),
                        via: None,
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
                        format!(
                            "`{}` is not a row parameter here or a Prisma enum (inside `ever`, name the row of its function)",
                            object.name
                        ),
                    )),
                }
            }
            other => Err(self.error(
                other.span(),
                "not supported in a promise: a field of the row (`p.field`), an integer or a status",
            )),
        }
    }

    /// `ever((r) => e)`: `e` held at some moment of the row's past. Inside,
    /// only the callback's row may be named; a nested `ever` is about the
    /// moments up to the one `e` looks at.
    /// `ever(r, (p) => e)`: `e` held at some moment of `r`'s past, up to
    /// the moment `r` is about. Inside, only `p` may be named; a nested
    /// `ever` names `p` and is about the moments up to the one `e` looks at.
    fn ever(
        &self,
        row: &Row<'_>,
        call: &'a oxc_ast::ast::CallExpression<'a>,
    ) -> Result<Expr, Report> {
        let shape =
            "`ever` takes the row and one function of it: `ever(j, (past) => past.status === ...)`";
        let [of, arg] = call.arguments.as_slice() else {
            return Err(self.error(call.span, shape));
        };
        // The model keeps the history of one row, up to the row a step
        // starts from.
        if row.shape == Shape::Two {
            return Err(self.error(
                call.span,
                "a promise over two rows cannot ask `ever`: write it over one row",
            ));
        }
        let named = match of {
            oxc_ast::ast::Argument::Identifier(id) => {
                row.params.iter().position(|p| *p == id.name.as_str())
            }
            _ => None,
        };
        match named {
            Some(0) => {}
            Some(_) => {
                return Err(self.error(
                    of.span(),
                    "in a step, `ever` asks about the row before: `ever(before, ...)`",
                ));
            }
            None => {
                return Err(self.error(
                    of.span(),
                    format!("`ever` asks about the row: `ever({}, ...)`", row.params[0]),
                ));
            }
        }
        let oxc_ast::ast::Argument::ArrowFunctionExpression(arrow) = arg else {
            return Err(self.error(arg.span(), shape));
        };
        let param = match arrow.params.items.as_slice() {
            [p] if arrow.params.rest.is_none() && p.initializer.is_none() => {
                match p.pattern.get_binding_identifier() {
                    Some(id) => id.name.as_str(),
                    None => return Err(self.error(p.span, "a parameter must be a plain name")),
                }
            }
            _ => return Err(self.error(arrow.params.span, shape)),
        };
        let body = match &arrow.body {
            ArrowFunctionBody::FunctionBody(_) => None,
            other => other.as_expression(),
        };
        let Some(body) = body.filter(|_| !arrow.r#async) else {
            return Err(self.error(arrow.span, "the function's body must be one expression"));
        };
        let inner = Row {
            params: vec![param],
            shape: Shape::One,
            model: row.model,
            providers: row.providers,
            relations: Vec::new(),
            in_ever: true,
            top: false,
            allow_strings: false,
        };
        Ok(Expr::Ever(Box::new(self.expr(&inner, body)?)))
    }

    /// `rows<Child>((c) => c.fk === p.id).count()` or
    /// `calls(fn, (c) => c.arg === p.id && c.other === p.field)`.
    fn count_term(
        &self,
        row: &Row<'_>,
        c: &'a oxc_ast::ast::CallExpression<'a>,
    ) -> Result<Term, Report> {
        let model = self.schema.model(row.model).expect("checked by the caller");
        let id_field = model
            .fields
            .iter()
            .find(|f| f.id)
            .map(|f| f.name.clone())
            .ok_or_else(|| self.error(c.span, format!("{} has no `@id` field", row.model)))?;
        match &c.callee {
            Expression::Identifier(id) if id.name == "calls" => {
                let [f, filter] = c.arguments.as_slice() else {
                    return Err(self.error(c.span, "`calls` takes a function and an arrow function"));
                };
                let target = self.fn_target(f.as_expression(), f.span(), "calls")?;
                let (param, body) = self.one_param_arrow(filter)?;
                let mut link = None;
                let mut matches = Vec::new();
                for (arg, other) in self.equalities(body, param)? {
                    let Some((p, field)) = row_field(other, &row.params) else {
                        return Err(self.error(other.span(), format!("compare `{param}.{arg}` with a field of `{}`", row.params[0])));
                    };
                    let _ = p;
                    if field == id_field {
                        if link.replace(arg.clone()).is_some() {
                            return Err(self.error(body.span(), "tie one argument field to the row's id"));
                        }
                    } else {
                        match model.field(&field) {
                            Some(def) if def.ty == "Int" && !def.optional && !def.list => {}
                            _ => {
                                return Err(self.error(
                                    other.span(),
                                    format!("`{field}` is not a required `Int` field of {}", row.model),
                                ));
                            }
                        }
                        if !matches.is_empty() {
                            return Err(self.error(body.span(), "a call count compares at most one argument field with a field of the row"));
                        }
                        matches.push(ArgField { arg: arg.clone(), field });
                    }
                }
                let Some(link) = link else {
                    return Err(self.error(
                        body.span(),
                        format!("tie one argument field to the row's id: `{param}.rowId === {}.{id_field}`", row.params[0]),
                    ));
                };
                let label = target_label(&target);
                let mut fields: BTreeSet<String> = matches.iter().map(|m| m.arg.clone()).collect();
                fields.insert(link.clone());
                let mut calls = self.calls.borrow_mut();
                match calls.iter_mut().find(|d| d.label == label) {
                    Some(d) => d.fields.extend(fields),
                    None => calls.push(CallsDecl {
                        at: self.loc(c.span),
                        target,
                        label: label.clone(),
                        fields,
                    }),
                }
                Ok(Term::Calls {
                    calls: CallCount {
                        target: label,
                        row: link,
                        matches,
                    },
                })
            }
            Expression::StaticMemberExpression(m) if m.property.name == "count" => {
                if !c.arguments.is_empty() {
                    return Err(self.error(c.span, "`count()` takes no argument"));
                }
                let Expression::CallExpression(inner) = strip_parens(&m.object) else {
                    return Err(self.error(m.span, "count the rows of `rows<Model>(...)`"));
                };
                if !matches!(&inner.callee, Expression::Identifier(id) if id.name == "rows") {
                    return Err(self.error(inner.span, "count the rows of `rows<Model>(...)`"));
                }
                let child = match inner.type_arguments.as_deref().map(|t| t.params.as_slice()) {
                    Some([ty]) => self.model_of(ty, inner.span)?,
                    _ => {
                        return Err(self.error(inner.span, "write the model as the type argument: `rows<Shipment>(...)`"));
                    }
                };
                let child_def = self.schema.model(&child).ok_or_else(|| {
                    self.error(inner.span, format!("`{child}` is not a model in prisma/schema.prisma"))
                })?;
                let [filter] = inner.arguments.as_slice() else {
                    return Err(self.error(inner.span, "`rows` takes one arrow function"));
                };
                let (param, body) = self.one_param_arrow(filter)?;
                let eqs = self.equalities(body, param)?;
                let [(fk, other)] = eqs.as_slice() else {
                    return Err(self.error(
                        body.span(),
                        format!("tie the rows to the promise's row by one foreign key: `{param}.fk === {}.{id_field}`", row.params[0]),
                    ));
                };
                match row_field(other, &row.params) {
                    Some((_, f)) if f == id_field => {}
                    _ => {
                        return Err(self.error(other.span(), format!("compare `{param}.{fk}` with `{}.{id_field}`", row.params[0])));
                    }
                }
                let ok = child_def
                    .relations()
                    .iter()
                    .any(|(f, target, refd)| f.name == *fk && *target == row.model && *refd == id_field);
                if !ok {
                    return Err(self.error(
                        body.span(),
                        format!("`{fk}` is not a foreign key of {child} to {}.{id_field}", row.model),
                    ));
                }
                Ok(Term::Count {
                    count: RelatedRows::all(child, fk.clone()),
                })
            }
            _ => Err(self.error(
                c.span,
                "not supported in a promise: `rows<Model>(...).count()` and `calls(fn, ...)` are the calls it may make",
            )),
        }
    }

    /// An arrow function of one plain parameter whose body is one expression.
    fn one_param_arrow(
        &self,
        arg: &'a oxc_ast::ast::Argument<'a>,
    ) -> Result<(&'a str, &'a Expression<'a>), Report> {
        let oxc_ast::ast::Argument::ArrowFunctionExpression(arrow) = arg else {
            return Err(self.error(
                arg.span(),
                "write the filter as an arrow function: `(c) => ...`",
            ));
        };
        let [p] = arrow.params.items.as_slice() else {
            return Err(self.error(arrow.params.span, "the filter takes one parameter"));
        };
        let Some(id) = p
            .pattern
            .get_binding_identifier()
            .filter(|_| p.initializer.is_none())
        else {
            return Err(self.error(p.span, "the parameter must be a plain name"));
        };
        let body = match &arrow.body {
            ArrowFunctionBody::FunctionBody(_) => None,
            other => other.as_expression(),
        };
        let Some(body) = body.filter(|_| !arrow.r#async) else {
            return Err(self.error(arrow.span, "the filter's body must be one expression"));
        };
        Ok((id.name.as_str(), strip_parens(body)))
    }

    /// `x.a === e && x.b === f`: each field of `param` and the expression it
    /// equals.
    fn equalities(
        &self,
        body: &'a Expression<'a>,
        param: &str,
    ) -> Result<Vec<(String, &'a Expression<'a>)>, Report> {
        match strip_parens(body) {
            Expression::LogicalExpression(l) if l.operator == LogicalOperator::And => {
                let mut out = self.equalities(&l.left, param)?;
                out.extend(self.equalities(&l.right, param)?);
                Ok(out)
            }
            Expression::BinaryExpression(b)
                if matches!(
                    b.operator,
                    BinaryOperator::StrictEquality | BinaryOperator::Equality
                ) =>
            {
                let field_of = |e: &'a Expression<'a>| match strip_parens(e) {
                    Expression::StaticMemberExpression(m) => match &m.object {
                        Expression::Identifier(o) if o.name == param => {
                            Some(m.property.name.as_str().to_owned())
                        }
                        _ => None,
                    },
                    _ => None,
                };
                match (field_of(&b.left), field_of(&b.right)) {
                    (Some(f), None) => Ok(vec![(f, &b.right)]),
                    (None, Some(f)) => Ok(vec![(f, &b.left)]),
                    _ => Err(self.error(
                        b.span,
                        format!("compare one field of `{param}` with something else"),
                    )),
                }
            }
            other => Err(self.error(
                other.span(),
                format!(
                    "only `{param}.field === ...` comparisons joined by `&&` are supported here"
                ),
            )),
        }
    }

    /// `delivers(Consumer.prototype.handle, outbox<Row>((m) => m.topic === 'x'))`.
    fn delivers(&self, call: &'a oxc_ast::ast::CallExpression<'a>) -> Result<DeliveryDecl, Report> {
        let [f, from] = call.arguments.as_slice() else {
            return Err(self.error(
                call.span,
                "`delivers` takes a consumer and `outbox<Model>(...)`",
            ));
        };
        let target = self.fn_target(f.as_expression(), f.span(), "delivers")?;
        let Some(Expression::CallExpression(ob)) = from.as_expression().map(strip_parens) else {
            return Err(self.error(
                from.span(),
                "the second argument is `outbox<Model>((m) => ...)`",
            ));
        };
        if !matches!(&ob.callee, Expression::Identifier(id) if id.name == "outbox") {
            return Err(self.error(
                ob.span,
                "the second argument is `outbox<Model>((m) => ...)`",
            ));
        }
        let entity = match ob.type_arguments.as_deref().map(|t| t.params.as_slice()) {
            Some([ty]) => self.model_of(ty, ob.span)?,
            _ => {
                return Err(self.error(
                    ob.span,
                    "write the model as the type argument: `outbox<OutboxMessage>(...)`",
                ));
            }
        };
        let def = self.schema.model(&entity).ok_or_else(|| {
            self.error(
                ob.span,
                format!("`{entity}` is not a model in prisma/schema.prisma"),
            )
        })?;
        let [filter] = ob.arguments.as_slice() else {
            return Err(self.error(ob.span, "`outbox` takes one arrow function"));
        };
        let (param, body) = self.one_param_arrow(filter)?;
        let mut out = BTreeMap::new();
        // `(m) => true`: every row.
        if !matches!(body, Expression::BooleanLiteral(b) if b.value) {
            for (field, value) in self.equalities(body, param)? {
                let Expression::StringLiteral(lit) = strip_parens(value) else {
                    return Err(self.error(
                        value.span(),
                        format!("compare `{param}.{field}` with a string literal"),
                    ));
                };
                match def.field(&field) {
                    Some(fd) if fd.ty == "String" && !fd.list => {}
                    _ => {
                        return Err(self.error(
                            value.span(),
                            format!("`{field}` is not a text field of {entity}"),
                        ));
                    }
                }
                out.insert(field, lit.value.as_str().unwrap_or_default().to_owned());
            }
        }
        Ok(DeliveryDecl {
            at: self.loc(call.span),
            target,
            entity,
            filter: out,
        })
    }

    /// `rows<Model>((c) => ...)` and the method called on it: the related
    /// rows, the method's name, its arguments and the call's span.
    #[allow(clippy::type_complexity)]
    fn rows_call(
        &self,
        row: &Row<'_>,
        c: &'a oxc_ast::ast::CallExpression<'a>,
    ) -> Result<(RelatedRows, &'a str, &'a [oxc_ast::ast::Argument<'a>]), Report> {
        let Expression::StaticMemberExpression(m) = &c.callee else {
            unreachable!("checked by is_rows_method")
        };
        let Expression::CallExpression(rows) = strip_parens(&m.object) else {
            unreachable!("checked by is_rows_method")
        };
        if row.in_ever {
            return Err(self.error(
                rows.span,
                "`rows(...)` speaks of the rows as they are now: it cannot be inside `ever`",
            ));
        }
        if !row.top {
            return Err(self.error(
                rows.span,
                "`rows(...)` speaks of the promise's row: it cannot be inside another `rows(...)`",
            ));
        }
        match row.shape {
            Shape::One => {}
            Shape::Two => {
                return Err(self.error(
                    rows.span,
                    "a promise over two rows cannot use `rows(...)`: write it over one row",
                ));
            }
            Shape::Step => {
                return Err(self.error(
                    rows.span,
                    "a step cannot use `rows(...)`: write it as a promise over one row",
                ));
            }
        }
        let child = match rows.type_arguments.as_deref().map(|t| t.params.as_slice()) {
            Some([ty]) => self.model_of(ty, rows.span)?,
            _ => {
                return Err(self.error(
                    rows.span,
                    "write the model as the type argument: `rows<LedgerEntry>((e) => ...)`",
                ));
            }
        };
        let Some(child_def) = self.schema.model(&child) else {
            return Err(self.error(
                rows.span,
                format!("`{child}` is not a model in prisma/schema.prisma"),
            ));
        };
        if child_def.name == row.model {
            return Err(self.error(
                rows.span,
                format!("`rows<{child}>` in a promise on {child}: rows of the promise's own model are not supported"),
            ));
        }
        let (param, body) = self.rows_arrow(rows.arguments.as_slice(), rows.span, "rows")?;
        // The conjuncts of the filter: one ties the rows to the promise's
        // row, the rest test their enum fields.
        let mut conjuncts = Vec::new();
        flatten_and(body, &mut conjuncts);
        let mut link = None;
        let mut tests = Vec::new();
        for e in conjuncts {
            match self.link_of(row, &child, param, e)? {
                Some(f) => {
                    if link.is_some() {
                        return Err(self.error(
                            e.span(),
                            "the filter ties the rows to the promise's row twice: keep one `child.field === row.id`",
                        ));
                    }
                    link = Some(f);
                }
                None => tests.push(e),
            }
        }
        let Some((link, references)) = link else {
            return Err(self.error(
                body.span(),
                format!(
                    "the filter must tie the rows to the promise's row: `{param}.<foreign key> === {}.id`",
                    row.params[0]
                ),
            ));
        };
        let crow = Row {
            params: vec![param],
            model: &child_def.name,
            providers: &[],
            shape: Shape::One,
            relations: Vec::new(),
            in_ever: false,
            top: false,
            allow_strings: true,
        };
        let mut filter: Option<Expr> = None;
        for t in tests {
            let e = self.child_test(&crow, t)?;
            filter = Some(match filter {
                None => e,
                Some(f) => join(f, e, true),
            });
        }
        Ok((
            RelatedRows {
                entity: child_def.name.clone(),
                field: link,
                references,
                filter: filter.map(Box::new),
                of: None,
            },
            m.property.name.as_str(),
            c.arguments.as_slice(),
        ))
    }

    /// `(c) => expression`, the only argument of `what`.
    fn rows_arrow(
        &self,
        args: &'a [oxc_ast::ast::Argument<'a>],
        span: Span,
        what: &str,
    ) -> Result<(&'a str, &'a Expression<'a>), Report> {
        let [oxc_ast::ast::Argument::ArrowFunctionExpression(arrow)] = args else {
            return Err(self.error(
                span,
                format!("`{what}` takes one arrow function of one row: `(e) => ...`"),
            ));
        };
        let param = match arrow.params.items.as_slice() {
            [p] if arrow.params.rest.is_none() && p.initializer.is_none() => {
                match p.pattern.get_binding_identifier() {
                    Some(id) => id.name.as_str(),
                    None => {
                        return Err(self.error(p.span, "the row parameter must be a plain name"));
                    }
                }
            }
            _ => {
                return Err(self.error(
                    arrow.params.span,
                    format!("the function `{what}` takes has one parameter, a row"),
                ));
            }
        };
        let body = match &arrow.body {
            ArrowFunctionBody::FunctionBody(_) => None,
            other => other.as_expression(),
        };
        let Some(body) = body.filter(|_| !arrow.r#async) else {
            return Err(self.error(arrow.span, "the function's body must be one expression"));
        };
        Ok((param, body))
    }

    /// The foreign key (or logical scalar key of matching type) of `child`
    /// that `e` ties to the promise's row's id or unique field
    /// (`e.paymentId === p.id`, either way round), if `e` is that.
    /// Returns `(field, None)` for a schema relation and `(field, Some(refd))`
    /// for a logical scalar key.
    fn link_of(
        &self,
        row: &Row<'_>,
        child: &str,
        param: &str,
        e: &'a Expression<'a>,
    ) -> Result<Option<(String, Option<String>)>, Report> {
        let Expression::BinaryExpression(b) = strip_parens(e) else {
            return Ok(None);
        };
        let member = |x: &'a Expression<'a>| match strip_parens(x) {
            Expression::StaticMemberExpression(m) => match &m.object {
                Expression::Identifier(o) => Some((o.name.as_str(), m.property.name.as_str())),
                _ => None,
            },
            _ => None,
        };
        let (Some(l), Some(r)) = (member(&b.left), member(&b.right)) else {
            return Ok(None);
        };
        let parent = row.params[0];
        let (fk, refd) = match (l, r) {
            ((a, f), (b2, g)) if a == param && b2 == parent => (f, g),
            ((a, f), (b2, g)) if a == parent && b2 == param => (g, f),
            _ => return Ok(None),
        };
        let model = self.schema.model(child).expect("checked by the caller");
        let is_key = model.relations().iter().any(|(f, ..)| f.name == fk);
        let parent_field = self
            .schema
            .model(row.model)
            .and_then(|m| m.field(refd))
            .filter(|f| f.id || f.unique);
        // Neither a foreign key nor the row's id: a test, not a tie.
        if !is_key && parent_field.is_none() {
            return Ok(None);
        }
        if !matches!(
            b.operator,
            BinaryOperator::StrictEquality | BinaryOperator::Equality
        ) {
            return Err(self.error(b.span, "the rows are tied to the promise's row with ==="));
        }
        match model.relations().into_iter().find(|(f, ..)| f.name == fk) {
            Some((_, target, r)) if target == row.model && r == refd => {
                Ok(Some((fk.to_owned(), None)))
            }
            Some((_, target, r)) => Err(self.error(
                b.span,
                format!(
                    "`{child}.{fk}` names a {target} by its `{r}`, not a {} by its `{refd}`",
                    row.model
                ),
            )),
            None => {
                if let Some(pf) = parent_field
                    && let Some(cf) = model.field(fk)
                    && !cf.id
                    && !cf.list
                    && cf.relation_fields.is_empty()
                    && self.schema.model(&cf.ty).is_none()
                    && cf.ty == pf.ty
                {
                    Ok(Some((fk.to_owned(), Some(refd.to_owned()))))
                } else {
                    Err(self.error(
                        b.span,
                        format!("`{child}.{fk}` is not a foreign key or matching scalar key: tie the rows by a relation or matching key of {child} to {}", row.model),
                    ))
                }
            }
        }
    }

    /// A test of a related row's status, enum, and required string fields,
    /// with ===, !==, &&, || and !.
    fn child_test(&self, crow: &Row<'_>, e: &'a Expression<'a>) -> Result<Expr, Report> {
        let parsed = self.expr(crow, e)?;
        let model = self
            .schema
            .model(crow.model)
            .expect("checked by the caller");
        fn check(
            r: &Reader<'_, '_>,
            model: &crate::adapter::prisma::schema::ModelDef,
            e: &Expr,
            span: Span,
        ) -> Result<(), Report> {
            match e {
                Expr::Cmp { left, right, .. } => {
                    for t in [left, right] {
                        if let Term::Field { field, .. } = t
                            && model.field(field).is_none_or(|f| {
                                r.schema.enum_def(&f.ty).is_none() && f.ty != "String"
                            })
                        {
                            return Err(r.error(
                                span,
                                format!("`{field}` is not an enum or String field: the rows may be filtered and tested by their status, enum, and required String fields only"),
                            ));
                        }
                    }
                    Ok(())
                }
                Expr::Outcome { .. } => {
                    Err(r.error(span, "a test of the rows cannot read a provider"))
                }
                Expr::Ever(_) => Err(r.error(span, "a test of the rows cannot ask `ever`")),
                Expr::Not(x) => check(r, model, x, span),
                Expr::And(xs) | Expr::Or(xs) => {
                    xs.iter().try_for_each(|x| check(r, model, x, span))
                }
            }
        }
        check(self, model, &parsed, e.span())?;
        Ok(parsed)
    }

    /// `rows(...).count() <= 1`, `rows(...).sum((o) => o.amount) <= t.amount`.
    fn aggregate_cmp(
        &self,
        row: &Row<'_>,
        left: &'a Expression<'a>,
        op: CmpOp,
        right: &'a Expression<'a>,
    ) -> Result<Expr, Report> {
        let side = |e: &'a Expression<'a>| -> Result<Term, Report> {
            match strip_parens(e) {
                Expression::CallExpression(c) if is_rows_method(strip_parens(e)) => {
                    let t = self.aggregate(row, c)?;
                    if let Term::Sum { sum } = &t
                        && self.sum_scale(sum).is_some()
                    {
                        let field = sum.of.as_deref().unwrap_or("field");
                        return Err(self.error(
                            c.span,
                            format!("`{field}` is a Decimal: compare its sum with Decimal.js methods (`.lte(...)`, `.gte(...)`, `.eq(...)`)"),
                        ));
                    }
                    Ok(t)
                }
                other => {
                    let t = self.term(row, other)?;
                    let model = self.schema.model(row.model).expect("checked by the caller");
                    match &t {
                        Term::Int(_) => Ok(t),
                        Term::Field { field, .. }
                            if model.field(field).is_some_and(|f| f.ty == "Int") =>
                        {
                            Ok(t)
                        }
                        _ => Err(self.error(
                            other.span(),
                            "compare a count or an `Int` sum with an integer or an `Int` field of the row",
                        )),
                    }
                }
            }
        };
        let (l, r) = (side(left)?, side(right)?);
        Ok(Expr::Cmp {
            left: l,
            op,
            right: r,
        })
    }

    /// `rows(...).count()` or `rows(...).sum((o) => o.amount)`.
    fn aggregate(
        &self,
        row: &Row<'_>,
        c: &'a oxc_ast::ast::CallExpression<'a>,
    ) -> Result<Term, Report> {
        let (mut related, method, args) = self.rows_call(row, c)?;
        match method {
            "count" => {
                if !args.is_empty() {
                    return Err(self.error(c.span, "`count()` takes no argument"));
                }
                Ok(Term::Count { count: related })
            }
            "sum" => {
                let (param, body) = self.rows_arrow(args, c.span, "sum")?;
                let field = match strip_parens(body) {
                    Expression::StaticMemberExpression(m) if matches!(&m.object, Expression::Identifier(o) if o.name == param) => {
                        m.property.name.as_str()
                    }
                    other => {
                        return Err(self.error(
                            other.span(),
                            format!(
                                "`sum` totals one field of the rows: `({param}) => {param}.amount`"
                            ),
                        ));
                    }
                };
                let model = self.schema.model(&related.entity).expect("checked above");
                match model.field(field) {
                    Some(f)
                        if (f.ty == "Int" || (f.ty == "Decimal" && f.scale.is_some()))
                            && !f.optional
                            && !f.list => {}
                    Some(f) if f.ty == "Decimal" && f.scale.is_none() => {
                        return Err(self.error(
                            body.span(),
                            format!(
                                "`{field}` is a `numeric` with no scale: it keeps every decimal place, which the model cannot count; declare `@db.Decimal(p, s)`"
                            ),
                        ));
                    }
                    Some(f) => {
                        return Err(self.error(
                            body.span(),
                            format!(
                                "`{field}` is a {}{}: `sum` totals a required `Int` or `Decimal` field",
                                f.ty,
                                if f.optional { "?" } else { "" }
                            ),
                        ));
                    }
                    None => {
                        return Err(self.error(
                            body.span(),
                            format!("{} has no field `{field}`", related.entity),
                        ));
                    }
                }
                related.of = Some(field.to_owned());
                Ok(Term::Sum { sum: related })
            }
            "every" | "some" => Err(self.error(
                c.span,
                format!("`{method}(...)` is true or false: use it on its own, not in a comparison"),
            )),
            other => Err(self.error(
                c.span,
                format!("`{other}` is not supported on `rows(...)`: use count, sum, every or some"),
            )),
        }
    }

    /// `rows(...).every(test)` is a count of the rows failing `test` that
    /// is 0; `rows(...).some(test)`, one of the rows passing it above 0.
    fn every_some(
        &self,
        row: &Row<'_>,
        c: &'a oxc_ast::ast::CallExpression<'a>,
    ) -> Result<Expr, Report> {
        let (mut related, method, args) = self.rows_call(row, c)?;
        let every = match method {
            "every" => true,
            "some" => false,
            "count" | "sum" => {
                return Err(self.error(
                    c.span,
                    format!("`{method}(...)` is a number: compare it, as in `rows(...).{method}(...) <= 1`"),
                ));
            }
            other => {
                return Err(self.error(
                    c.span,
                    format!(
                        "`{other}` is not supported on `rows(...)`: use count, sum, every or some"
                    ),
                ));
            }
        };
        let (param, body) = self.rows_arrow(args, c.span, method)?;
        let model = self.schema.model(&related.entity).expect("checked above");
        let crow = Row {
            params: vec![param],
            model: &model.name,
            providers: &[],
            shape: Shape::One,
            relations: Vec::new(),
            in_ever: false,
            top: false,
            allow_strings: true,
        };
        let test = self.child_test(&crow, body)?;
        let test = if every {
            Expr::Not(Box::new(test))
        } else {
            test
        };
        related.filter = Some(Box::new(match related.filter.take() {
            None => test,
            Some(f) => join(*f, test, true),
        }));
        Ok(Expr::Cmp {
            left: Term::Count { count: related },
            op: if every { CmpOp::Eq } else { CmpOp::Gt },
            right: Term::Int(0),
        })
    }

    fn cut(&self, call: &'a oxc_ast::ast::CallExpression<'a>) -> Result<Cut, Report> {
        let [arg] = call.arguments.as_slice() else {
            return Err(self.error(call.span, "`cut` takes one function"));
        };
        let target = self.fn_target(arg.as_expression(), arg.span(), "cut")?;
        Ok(Cut {
            at: self.loc(call.span),
            target,
        })
    }

    /// An imported function, `Class.prototype.method` or `Class.method`.
    fn fn_target(
        &self,
        e: Option<&'a Expression<'a>>,
        span: Span,
        what: &str,
    ) -> Result<CutTarget, Report> {
        let Some(e) = e else {
            return Err(self.error(span, format!("`{what}` takes a function")));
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
                    format!(
                        "`{what}` takes an imported function, `Class.prototype.method` or `Class.method`"
                    ),
                ));
            }
        };
        Ok(target)
    }
}

/// `p.field`, where `p` is one of the row parameters.
fn row_field<'p>(e: &Expression<'_>, params: &[&'p str]) -> Option<(&'p str, String)> {
    let Expression::StaticMemberExpression(m) = strip_parens(e) else {
        return None;
    };
    let Expression::Identifier(o) = &m.object else {
        return None;
    };
    let p = params.iter().find(|p| **p == o.name.as_str())?;
    Some((p, m.property.name.as_str().to_owned()))
}

/// How the IR names a linked function: `Class.method`, or its name.
pub fn target_label(target: &CutTarget) -> String {
    let name = |n: &ImportName| match n {
        ImportName::Named(n) => n.clone(),
        ImportName::Default => "default".into(),
        ImportName::Namespace => "*".into(),
    };
    match target {
        CutTarget::Function { name: n, .. } => name(n),
        CutTarget::Method { class, method, .. } => format!("{}.{method}", name(class)),
    }
}

fn same_target(a: &CutTarget, b: &CutTarget) -> bool {
    match (a, b) {
        (
            CutTarget::Function {
                specifier: s1,
                name: n1,
            },
            CutTarget::Function {
                specifier: s2,
                name: n2,
            },
        ) => s1 == s2 && n1 == n2,
        (
            CutTarget::Method {
                specifier: s1,
                class: c1,
                method: m1,
                is_static: i1,
            },
            CutTarget::Method {
                specifier: s2,
                class: c2,
                method: m2,
                is_static: i2,
            },
        ) => s1 == s2 && c1 == c2 && m1 == m2 && i1 == i2,
        _ => false,
    }
}

/// `rows<...>(...).method(...)`.
fn is_rows_method(e: &Expression<'_>) -> bool {
    let Expression::CallExpression(c) = e else {
        return false;
    };
    let Expression::StaticMemberExpression(m) = &c.callee else {
        return false;
    };
    matches!(strip_parens(&m.object), Expression::CallExpression(r)
        if matches!(&r.callee, Expression::Identifier(id) if id.name == "rows"))
}

/// The operands of a chain of `&&`.
fn flatten_and<'x, 'a>(e: &'x Expression<'a>, out: &mut Vec<&'x Expression<'a>>) {
    match strip_parens(e) {
        Expression::LogicalExpression(l) if l.operator == LogicalOperator::And => {
            flatten_and(&l.left, out);
            flatten_and(&l.right, out);
        }
        other => out.push(other),
    }
}

fn strip_parens<'x, 'a>(e: &'x Expression<'a>) -> &'x Expression<'a> {
    match e {
        Expression::ParenthesizedExpression(p) => strip_parens(&p.expression),
        Expression::TSAsExpression(a) => strip_parens(&a.expression),
        other => other,
    }
}

/// The plain `key: value` properties of an object literal.
fn object_props<'x, 'a>(e: &'x Expression<'a>) -> Option<Vec<(String, &'x Expression<'a>, Span)>> {
    let Expression::ObjectExpression(o) = e else {
        return None;
    };
    let mut out = Vec::new();
    for p in &o.properties {
        let oxc_ast::ast::ObjectPropertyKind::ObjectProperty(p) = p else {
            return None;
        };
        let key = p.key.static_name()?.into_cow_str()?.into_owned();
        out.push((key, &p.value, p.span));
    }
    Some(out)
}

#[derive(PartialEq, Eq, Clone, Copy)]
enum Kind {
    Int,
    Status,
    /// A foreign key: compared with foreign keys, for equality.
    Ref,
}

/// The comparison a Decimal.js method makes.
fn decimal_op(method: &str) -> Option<CmpOp> {
    Some(match method {
        "gt" | "greaterThan" => CmpOp::Gt,
        "gte" | "greaterThanOrEqualTo" => CmpOp::Ge,
        "lt" | "lessThan" => CmpOp::Lt,
        "lte" | "lessThanOrEqualTo" => CmpOp::Le,
        "eq" | "equals" => CmpOp::Eq,
        _ => return None,
    })
}

/// A number literal as an integer or an exact decimal, as JavaScript
/// prints it (`0.1` is `"0.1"`, the decimal Decimal.js makes of it).
fn number(v: f64) -> Option<Term> {
    if v.fract() == 0.0 && v.abs() < 1e15 {
        return Some(Term::Int(v as i64));
    }
    match parse_decimal(&format!("{v}")) {
        Some(Val::Dec { dec }) => Some(Term::Dec { dec }),
        _ => None,
    }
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

/// Whether a step promise's expression holds whatever the row and its
/// history are, when `before` and `after` are the same row. Each comparison
/// (with `before` and `after` read as one row) and each `ever` is an
/// independent truth value; a comparison of a term with itself is a
/// constant. That can only find too few such expressions, never too many.
fn holds_on_an_unchanged_row(e: &Expr) -> bool {
    #[derive(PartialEq)]
    enum Atom {
        Cmp(Term, CmpOp, Term),
        /// An `ever`, or anything else that is one truth value.
        Other(Expr),
    }
    enum B {
        Const(bool),
        Var(usize),
        Not(Box<B>),
        All(Vec<B>),
        Any(Vec<B>),
    }
    fn same(t: &Term) -> Term {
        match t {
            Term::Field { field, via, .. } => Term::Field {
                field: field.clone(),
                row: None,
                via: via.clone(),
            },
            other => other.clone(),
        }
    }
    fn var(atoms: &mut Vec<Atom>, a: Atom) -> B {
        let i = atoms.iter().position(|x| *x == a).unwrap_or_else(|| {
            atoms.push(a);
            atoms.len() - 1
        });
        B::Var(i)
    }
    fn build(e: &Expr, atoms: &mut Vec<Atom>) -> B {
        match e {
            Expr::Cmp { left, op, right } => {
                let (l, r) = (same(left), same(right));
                if l == r {
                    B::Const(matches!(op, CmpOp::Eq | CmpOp::Le | CmpOp::Ge))
                } else if matches!(op, CmpOp::Eq | CmpOp::Ne) {
                    // `a !== b` is `!(a === b)`, and `a === b` is `b === a`.
                    let (l, r) = if l <= r { (l, r) } else { (r, l) };
                    let eq = var(atoms, Atom::Cmp(l, CmpOp::Eq, r));
                    if *op == CmpOp::Ne {
                        B::Not(Box::new(eq))
                    } else {
                        eq
                    }
                } else {
                    var(atoms, Atom::Cmp(l, *op, r))
                }
            }
            Expr::Outcome { .. } | Expr::Ever(_) => var(atoms, Atom::Other(e.clone())),
            Expr::Not(e) => B::Not(Box::new(build(e, atoms))),
            Expr::And(es) => B::All(es.iter().map(|e| build(e, atoms)).collect()),
            Expr::Or(es) => B::Any(es.iter().map(|e| build(e, atoms)).collect()),
        }
    }
    fn eval(b: &B, bits: u32) -> bool {
        match b {
            B::Const(v) => *v,
            B::Var(i) => bits & (1 << i) != 0,
            B::Not(b) => !eval(b, bits),
            B::All(bs) => bs.iter().all(|b| eval(b, bits)),
            B::Any(bs) => bs.iter().any(|b| eval(b, bits)),
        }
    }
    let mut atoms = Vec::new();
    let b = build(e, &mut atoms);
    // Past 16 truth values, too many to try: refused.
    atoms.len() <= 16 && (0..(1u32 << atoms.len())).all(|bits| eval(&b, bits))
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
