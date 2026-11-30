//! The stack adapters: what a framework, a data-access library and a
//! database supply, translated into the generic terms of the IR
//! (`docs/ir.md#adapters`).
//!
//! The core (`crate::ir`, `crate::check`, and the model side of
//! `crate::conform`) knows no framework, ORM or database. Each kind of
//! adapter answers one question:
//!
//! | Kind | Question | v1 |
//! |---|---|---|
//! | framework | where are the entry points, and what starts each one | [`nestjs`] |
//! | data access | which records and fields exist, and which calls read, write, lock or open a transaction | [`prisma`] |
//! | database | what a statement, an isolation level and a lock mean under concurrency | [`postgres`] |
//!
//! The framework and the database sit behind a trait each ([`Framework`],
//! [`Database`]): they are the next to get a second implementation (v2.0
//! and v2.2). The data-access adapter is the Prisma schema reader
//! ([`prisma::schema`]), the names in [`prisma`], and the call layer the
//! extractor runs (`crate::extract::prisma`); it gets its trait when a
//! second library shows where the seam is (v2.1).
//!
//! An adapter must keep the contract: what it cannot translate becomes
//! `havoc` or an `uncovered` entry, never nothing, and a meaning it maps to
//! must allow at least every behaviour of the real stack.

pub mod nestjs;
pub mod postgres;
pub mod prisma;

use oxc_ast::ast::Argument;

use crate::ir::{Isolation, Trigger};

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

    /// Undecorated methods the framework calls by name (lifecycle hooks):
    /// code that runs without being an entry point.
    fn lifecycle_hooks(&self) -> &'static [&'static str];

    /// The entry points it recognizes, in words, for `uncovered` entries.
    fn entry_points(&self) -> &'static str;
}
