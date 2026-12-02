//! The stack adapters: what a framework, a data-access library and a
//! database supply, translated into the generic terms of the IR
//! (`docs/ir.md#adapters`).
//!
//! The core (`crate::ir`, `crate::check`, the model side of
//! `crate::conform`, and the interpreter in `crate::extract`) knows no
//! framework, ORM or database. Each kind of adapter answers one question,
//! behind a trait of its own:
//!
//! | Kind | Question | Trait | v1 |
//! |---|---|---|---|
//! | framework | where are the entry points, what starts each one, and which providers the container injects for a token | [`Framework`] | [`framework`], [`generic`] |
//! | data access | which records and fields exist, which values are its client, and what each call reads, writes, locks or opens | [`DataAccess`] | [`table`], with Prisma's table |
//! | database | what a statement, an isolation level and a lock mean under concurrency | [`Database`] | [`postgres`] |
//!
//! An adapter must keep the contract: what it cannot translate becomes
//! `havoc` or an `uncovered` entry, never nothing, and a meaning it maps to
//! must allow at least every behaviour of the real stack.

#[cfg(test)]
mod fakes;
pub mod framework;
pub mod generic;
pub mod postgres;
pub mod prisma;
pub mod table;

use oxc_ast::ast::{Argument, CallExpression, Expression};
use oxc_span::Span;

use crate::extract::Extractor;
use crate::extract::value::{Handle, Value};
use crate::ir::{Isolation, Trigger};
use crate::project::FileId;
pub use prisma::schema::{Pos, Schema};

/// A database: the concurrency semantics behind the IR's statements,
/// isolation levels and locks.
pub trait Database: Sync + std::fmt::Debug {
    /// As a schema names it, for errors.
    fn name(&self) -> &'static str;

    /// The level a transaction gets when the code asks for none.
    fn default_isolation(&self) -> Isolation;

    /// The level a transaction really gets when the code asks for `asked`:
    /// a database may run a weaker request at a stronger level, never the
    /// reverse. `Unknown` when the database has no such level.
    fn provided_isolation(&self, asked: Isolation) -> Isolation;

    /// What one raw statement is, as far as the model cares. `tables` are
    /// the tables of the tracked entities.
    fn classify(&self, sql: &str, tables: &[String]) -> RawStatement;

    /// Whether a raw statement seen in a trace may change data: anything but
    /// a plain read (a lock only removes interleavings, so it does not).
    fn may_change(&self, sql: &str) -> bool;

    /// Whether a statement that fails inside a transaction aborts it, so its
    /// commit rolls back.
    fn error_aborts_transaction(&self) -> bool;
}

/// The meaning of one raw statement, which the database adapter reads and
/// the extractor turns into IR operations.
#[derive(Debug, PartialEq)]
pub enum RawStatement {
    /// An exclusive lock on a key, held until the transaction ends; `None`
    /// when the key is not readable.
    KeyLock(Option<KeyExpr>),
    /// An exclusive lock on the row of `table` whose `column` is parameter
    /// `param`, held until the transaction ends.
    RowLock {
        table: String,
        column: String,
        param: usize,
    },
    /// A lock the model does not follow; the reason goes to `uncovered`.
    OtherLock(&'static str),
    /// Writes these tables with an update only.
    Update(Vec<String>),
    /// Writes these tables some other way (or might).
    OtherWrite(Vec<String>),
    /// Can do anything (a procedure call, an anonymous block).
    Anything,
    /// Reads, or writes only tables nobody tracks.
    Harmless,
}

/// A lock key: the parts concatenated, maybe inside a function.
#[derive(Debug, PartialEq)]
pub struct KeyExpr {
    pub func: Option<String>,
    pub parts: Vec<KeyItem>,
}

#[derive(Debug, PartialEq)]
pub enum KeyItem {
    Text(String),
    /// The statement's parameter `$n`, 1-based.
    Param(usize),
}

/// A decorator, resolved to the package it is imported from.
pub struct Decorator<'a> {
    pub package: String,
    pub name: String,
    pub args: &'a [Argument<'a>],
    /// The text of the file it is in (spans index into it).
    pub source: &'a str,
}

/// A framework: which methods are entry points, and what starts them.
pub trait Framework {
    /// The trigger of `method` (named `name`) in a class with the decorators
    /// `class`, or `None` when it is not an entry point.
    fn trigger(&self, class: &[Decorator], name: &str, method: &[Decorator]) -> Option<Trigger>;

    /// The trigger of an exported function, or of a method of an exported
    /// class, that reaches the database and that [`Framework::trigger`]
    /// does not recognize; `None` when such code is no entry point of its
    /// own (it runs only inside the entry points that call it).
    fn exported_trigger(&self) -> Option<Trigger> {
        None
    }

    /// Undecorated methods the framework calls by name (lifecycle hooks):
    /// code that runs without being an entry point.
    fn lifecycle_hooks(&self) -> &'static [&'static str];

    /// The entry points it recognizes, in words, for `uncovered` entries.
    fn entry_points(&self) -> &'static str;

    /// The module a class with these decorators declares, if it is one.
    fn module<'a>(&self, class: &[Decorator<'a>]) -> Option<ModuleDecl<'a>>;

    /// How a constructor parameter or field with these decorators is
    /// injected, when a decorator says (`@Inject(TOKEN)`, `@Inject()`);
    /// `None` when none does (a constructor parameter is then injected by
    /// its type, a field not at all).
    fn injection_token<'a>(&self, decorators: &[Decorator<'a>]) -> Option<Injection<'a>>;

    /// Whether a class decorator with these arguments, which the adapter did
    /// not read as a module, may still declare one (an alias or re-export of
    /// the module decorator): then the graph may miss its bindings.
    fn may_declare_module(&self, args: &[Argument<'_>]) -> bool;

    /// Whether `name`, imported from `package`, is a decorator the container
    /// reads its graph from (NestJS: `Module`, `Inject`): used other than
    /// directly as a decorator, it writes metadata the graph does not see.
    fn is_metadata_decorator(&self, package: &str, name: &str) -> bool;

    /// Whether a call of `name` imported from `package`, with metadata key
    /// `key` (`None` when not a literal), may write what the container reads
    /// (NestJS: `SetMetadata('exports', ...)`).
    fn writes_container_metadata(&self, package: &str, name: &str, key: Option<&str>) -> bool;

    /// Whether a call of `name` is the framework's lazy reference to a class
    /// (NestJS: `forwardRef(() => X)`), which its metadata reads through.
    fn is_lazy_reference(&self, name: &str) -> bool;

    /// What the container injects for `token` into an instance of the class
    /// `into` (its declaration), given the project's modules.
    fn providers<'a>(
        &self,
        graph: &ModuleGraph<'a>,
        token: &Token,
        into: Option<&Token>,
    ) -> Providers<'a>;
}

/// A data-access library: which values are its client and its model
/// accessors, and what each of its calls does to the database. The
/// interpreter knows none of its names: it hands every call on a value the
/// adapter made (the client, a model accessor, the library's namespace) to
/// the adapter, and asks it the few syntactic questions the safety nets need.
///
/// The methods that run a call receive the interpreter: they evaluate the
/// arguments with it and emit the generic operations (`read`, `write`,
/// `create`, `transaction`, raw statements for the [`Database`]) through it.
pub(crate) trait DataAccess: Sync + std::fmt::Debug {
    /// Whether a class imported from a package under `name` is the client
    /// (a class extending it is one too).
    fn is_client_class(&self, name: &str) -> bool;

    /// What a name imported from a package means: an enum of the schema,
    /// the library's namespace object, or nothing the extractor follows.
    fn package_import<'a>(&self, schema: &Schema, name: &str) -> Value<'a>;

    /// The model `client.<key>` gives access to.
    fn model_accessor(&self, schema: &Schema, key: &str) -> Option<usize>;

    /// `<namespace>.<key>`.
    fn namespace_member<'a>(&self, schema: &Schema, key: &str) -> Value<'a>;

    /// `<namespace>.<method>(...)`; `None` when it is not one the adapter
    /// knows (the interpreter then treats it as an unknown call).
    fn namespace_call<'a>(
        &self,
        ex: &mut Extractor<'_, 'a>,
        call: &'a CallExpression<'a>,
        method: &str,
    ) -> Option<Value<'a>>;

    /// `<client>.<method>(...)`, on the client or a transaction's client.
    fn client_call<'a>(
        &self,
        ex: &mut Extractor<'_, 'a>,
        call: &'a CallExpression<'a>,
        handle: Handle,
        method: &str,
    ) -> Value<'a>;

    /// `<client>.<model accessor>.<method>(...)`.
    fn model_call<'a>(
        &self,
        ex: &mut Extractor<'_, 'a>,
        call: &'a CallExpression<'a>,
        handle: Handle,
        model: usize,
        method: &str,
    ) -> Value<'a>;

    /// A call on a model, or on a method, chosen at run time
    /// (`client[name]...`); `model` when the model is known.
    fn dynamic_call<'a>(
        &self,
        ex: &mut Extractor<'_, 'a>,
        call: &'a CallExpression<'a>,
        model: Option<usize>,
    ) -> Value<'a>;

    /// A call that looks like one of the library's on a receiver the
    /// interpreter lost track of (`something.order.update(...)`): `Some`
    /// when the adapter took it (made it `havoc`), `None` when it is not one.
    fn lost_call<'a>(
        &self,
        ex: &mut Extractor<'_, 'a>,
        call: &'a CallExpression<'a>,
        object: &'a Expression<'a>,
        method: &str,
    ) -> Option<Value<'a>>;

    /// A tagged template: raw statements on the client, or a statement
    /// fragment. `text` has the template's parts joined by `$1`, `$2`, ...
    /// standing for `params`; `dynamic` when some part is itself a fragment.
    /// `None` when the tag is not one of the library's.
    fn tagged<'a>(
        &self,
        ex: &mut Extractor<'_, 'a>,
        tag: &'a Expression<'a>,
        span: Span,
        text: String,
        params: Vec<Value<'a>>,
        dynamic: bool,
    ) -> Option<Value<'a>>;

    /// Whether an expression builds a statement fragment rather than a value
    /// (`Prisma.raw(...)`, a nested `sql` template).
    fn is_fragment(&self, e: &Expression<'_>) -> bool;

    /// What a call is, read from its shape alone, whatever its receiver is:
    /// the safety nets use it for code the interpreter does not run.
    fn call_shape(&self, schema: &Schema, call: &CallExpression<'_>) -> Option<CallShape>;

    /// Whether `client.<key>` is the library's own member (a model accessor,
    /// a client method): a method of a project subclass of the client with
    /// that name is never taken for it.
    fn client_member(&self, schema: &Schema, key: &str) -> bool;

    /// Whether `client.<method>(callback, options?)` runs `callback` with a
    /// transaction client inside a new transaction (an ambient wrapper's
    /// body opens one this way).
    fn opens_transaction(&self, method: &str) -> bool;

    /// Whether a tag of a tagged template runs a raw statement.
    fn is_raw_tag(&self, tag: &Expression<'_>) -> bool;

    /// Whether the schema's default `default` (a field's `@default(...)`)
    /// draws a value nobody can know before the row exists.
    fn generated_default(&self, default: &str) -> bool;

    /// The key under which an aggregate's result holds its sum
    /// (`paid.<key>.amount`).
    fn sum_key(&self) -> &str;

    /// The key of a bulk write's result holding how many rows it changed.
    fn count_key(&self) -> &str;
}

/// What a call is by its shape ([`DataAccess::call_shape`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum CallShape {
    /// A model method; `writes` when it can create a row or change one.
    Model {
        model: usize,
        method: String,
        writes: bool,
    },
    /// A raw statement.
    Raw,
    /// Opens a transaction.
    Transaction,
}

/// What the decorators of a parameter or field say about its injection.
#[derive(Debug, Clone, Copy)]
pub enum Injection<'a> {
    /// By the token this expression names (`@Inject(TOKEN)`).
    Named(&'a Expression<'a>),
    /// By its declared type (`@Inject()` with no token).
    ByType,
    /// A decorator the adapter does not know may name another token.
    Unknown,
}

/// A dependency-injection token, as the extractor resolved it from the code.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Token {
    /// A class (its declaration).
    Class {
        file: FileId,
        symbol: oxc_semantic::SymbolId,
    },
    /// A string.
    Name(String),
    /// Any other constant of the project (a `Symbol(...)`, an object): its declaration.
    Constant {
        file: FileId,
        symbol: oxc_semantic::SymbolId,
    },
    /// A name imported from a package.
    Package { specifier: String, name: String },
}

/// How a module provides a token.
#[derive(Debug, Clone)]
pub enum Provide<'a> {
    /// An instance of this class.
    Class {
        file: FileId,
        symbol: oxc_semantic::SymbolId,
    },
    /// Whatever another token gives.
    Existing(Token),
    /// A value written in the code (in `file`).
    Value {
        file: FileId,
        value: &'a Expression<'a>,
    },
    /// What a factory returns, called with the providers of `inject`.
    Factory {
        file: FileId,
        factory: &'a Expression<'a>,
        inject: Vec<Token>,
    },
    /// Something the extractor cannot resolve.
    Unknown,
}

/// One module of the dependency-injection container, with its tokens
/// resolved. Built by the extractor from what [`Framework::module`] reads.
#[derive(Debug, Clone)]
pub struct Module<'a> {
    /// The module's class.
    pub class: Token,
    pub providers: Vec<(Token, Provide<'a>)>,
    /// Modules it imports.
    pub imports: Vec<Token>,
    /// Tokens and modules it exports.
    pub exports: Vec<Token>,
    /// Classes it declares besides its providers (NestJS controllers): they
    /// get their dependencies in this module too.
    pub declares: Vec<Token>,
    /// Its providers are visible everywhere.
    pub global: bool,
}

/// Every module of the project, and whether some part of the graph could
/// not be read (a module made at run time, a spread of providers): then a
/// token may have providers the graph does not show.
#[derive(Debug, Clone, Default)]
pub struct ModuleGraph<'a> {
    pub modules: Vec<Module<'a>>,
    pub incomplete: Vec<(FileId, Span, String)>,
    /// Classes the code of a value or factory provider names: it may build
    /// instances of them whose dependencies the container does not inject
    /// (and that the framework still runs, such as a cron on one).
    pub built: Vec<Token>,
}

/// What the container injects for a token.
#[derive(Debug, Clone)]
pub enum Providers<'a> {
    /// One of these, decided by the container's configuration.
    Set(Vec<Provide<'a>>),
    /// Nothing provides it: the container would refuse to start.
    Empty,
    /// The graph does not say.
    Unknown,
}

/// A module declaration as the framework writes it, before its expressions
/// are resolved to tokens.
pub struct ModuleDecl<'a> {
    pub providers: Vec<ProviderDecl<'a>>,
    pub imports: Vec<&'a Expression<'a>>,
    pub exports: Vec<&'a Expression<'a>>,
    pub declares: Vec<&'a Expression<'a>>,
    pub global: bool,
    /// Parts the adapter cannot read, with why.
    pub unreadable: Vec<(Span, String)>,
}

/// One entry of a module's providers.
pub enum ProviderDecl<'a> {
    /// A class under its own token.
    Class(&'a Expression<'a>),
    /// `{ provide: token, use...: ... }`.
    Bound {
        token: &'a Expression<'a>,
        how: ProvideDecl<'a>,
    },
}

/// How a provider entry says to make the value.
pub enum ProvideDecl<'a> {
    Class(&'a Expression<'a>),
    Existing(&'a Expression<'a>),
    Value(&'a Expression<'a>),
    Factory {
        factory: &'a Expression<'a>,
        /// `None` when the list cannot be read.
        inject: Option<Vec<&'a Expression<'a>>>,
    },
}
