//! The intermediate representation: what the extractor hands to the model
//! generator. `docs/ir.md` describes every field and the rules behind it; this
//! module is its executable form.
//!
//! The IR names no framework, ORM or database: an entity is a kind of record
//! with a state field, a transaction has a standard isolation level, a lock
//! is on a row or on a key. What the stack supplies (NestJS entry points,
//! Prisma's schema and calls, Postgres' SQL and semantics) is translated into
//! these terms by the adapters in `crate::adapter`.
//!
//! The JSON shape is part of the contract (expected IRs in the corpus are
//! compared against it), so the small enums below serialize through explicit
//! representation types instead of serde's defaults.

use std::collections::BTreeMap;
use std::fmt;

use serde::{Deserialize, Serialize};

/// Bumped whenever the JSON shape changes.
pub const VERSION: u32 = 19;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Ir {
    pub ir: u32,
    pub entities: Vec<Entity>,
    pub processes: Vec<Process>,
    pub transition_tables: Vec<TransitionTable>,
    /// From `anabasis.promises.ts`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub promises: Vec<UserPromise>,
    /// Outside systems declared in `anabasis.promises.ts`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub providers: Vec<Provider>,
    /// Declared trust assumptions (`[trust]` in `anabasis.toml`) relied upon
    /// while extracting this IR.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub assumptions: Vec<Assumption>,
    pub uncovered: Vec<Uncovered>,
}

/// One declared assumption (e.g. a `[trust]` package dependency) that
/// extraction relied on. Verdicts hold conditional on every listed assumption.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Assumption {
    /// Where the assumption came from (e.g. `anabasis.toml [trust]`).
    pub origin: String,
    /// The trusted package name (e.g. `ioredis`).
    pub package: String,
    /// Where in the project the assumption was applied.
    pub at: Loc,
    /// Human-readable description of what was assumed.
    pub why: String,
}

/// An outside system (a payment gateway, a carrier, a queue) and what it did
/// with each row of `entity`: nothing yet, then one of `outcomes`, decided
/// once. The database does not hold it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Provider {
    pub name: String,
    pub entity: String,
    pub outcomes: Vec<String>,
    /// Its answers and callbacks say only what it already did. Otherwise
    /// they may say anything.
    pub honest: bool,
    pub at: Loc,
}

/// A process the provider calls to report what it did with a row.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Callback {
    pub provider: String,
    /// The row it reports on, named by the process inputs.
    pub row: Row,
    /// The input that carries the outcome.
    pub outcome: String,
}

/// A kind of record (a table, a model) whose rows have a state field taking
/// one of a fixed list of values, or one a user promise names. The
/// data-access adapter says which records and fields these are.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Entity {
    pub name: String,
    /// `None` for a model with no status enum (then `states` is empty).
    pub status: Option<StatusField>,
    /// In enum order.
    pub states: Vec<State>,
    /// The state a create gives the row when it names none (the schema's
    /// default).
    pub default: Option<String>,
    /// From `anabasis.toml`.
    pub terminal: Vec<String>,
    /// Unique fields whose value is drawn at random when the row is created
    /// and that no create in the code sets: no run can name the row by them
    /// before a create made it. In schema order.
    pub generated: Vec<String>,
    /// Unique fields with no default that no create sets and nothing the
    /// extractor cannot follow may set: the row has no value in them until a
    /// write sets one (`Op::Write::sets`), so no run can find the row by them
    /// before that. In schema order.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub set_later: Vec<String>,
    /// The fields some user promise names besides the status, in schema
    /// order: integers, and enums (`values`). Only these fields are in the IR.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub fields: Vec<NumField>,
    /// The time fields some lease names, in schema order: each holds an
    /// instant the clock gave, or none.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub times: Vec<NumField>,
    /// Foreign keys to other entities: a field whose value is the id of a
    /// row of `entity`. In schema order.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub relations: Vec<Relation>,
    /// For the related rows a promise totals or counts (`rows<Child>`): the
    /// unique keys of the model a create may collide on, each as its
    /// fields, in schema order. A key made only of `generated` fields is
    /// left out: no two creates draw the same value.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub keys: Vec<Vec<String>>,
}

/// A field of an entity whose value names a row of another entity: the row
/// whose `references` field (its id) equals it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Relation {
    pub field: String,
    pub entity: String,
    pub references: String,
    /// The foreign key may be null: then it names no row.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub optional: bool,
    pub at: Loc,
}

/// A field a user promise names: an integer, or, with `values`, an enum
/// that is not the status (a discriminator such as a ledger line's type).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(try_from = "NumFieldRepr", into = "NumFieldRepr")]
pub struct NumField {
    pub name: String,
    /// The enum's type name, for an enum field.
    pub enum_name: Option<String>,
    /// The enum's values, in order, for an enum field.
    pub values: Vec<String>,
    pub at: Loc,
    /// For a decimal field, the places its column keeps: the model counts
    /// its values in units of `10^-scale`. `None` for an integer field.
    pub scale: Option<u32>,
}

/// `{"name", "at"}` for an integer; `{"name", "enum", "values", "at"}`
/// for an enum; `{"name", "at", "type": "decimal", "scale"}` for a decimal.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct NumFieldRepr {
    name: String,
    #[serde(default, rename = "enum", skip_serializing_if = "Option::is_none")]
    enum_name: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    values: Vec<String>,
    at: Loc,
    #[serde(default, rename = "type", skip_serializing_if = "Option::is_none")]
    ty: Option<NumType>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    scale: Option<u32>,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum NumType {
    Decimal,
}

impl From<NumField> for NumFieldRepr {
    fn from(f: NumField) -> Self {
        NumFieldRepr {
            name: f.name,
            enum_name: f.enum_name,
            values: f.values,
            at: f.at,
            ty: f.scale.map(|_| NumType::Decimal),
            scale: f.scale,
        }
    }
}

impl TryFrom<NumFieldRepr> for NumField {
    type Error = String;
    fn try_from(r: NumFieldRepr) -> Result<Self, String> {
        match (&r.ty, r.scale) {
            (Some(NumType::Decimal), Some(_)) | (None, None) => Ok(NumField {
                name: r.name,
                enum_name: r.enum_name,
                values: r.values,
                at: r.at,
                scale: r.scale,
            }),
            _ => Err(format!(
                "field `{}`: a decimal has a `scale`, and only a decimal",
                r.name
            )),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StatusField {
    pub field: String,
    /// The name of the type that lists the states.
    #[serde(rename = "enum")]
    pub enum_name: String,
    pub at: Loc,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct State {
    pub name: String,
    pub at: Loc,
}

/// An entry point that can run at any time, any number of times, with any input.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Process {
    /// `Class.method`.
    pub id: String,
    pub trigger: Trigger,
    pub at: Loc,
    /// The provider calls it to report what it did with a row.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub callback: Option<Callback>,
    /// It runs only for rows of an outbox a committed transaction wrote.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delivery: Option<Delivery>,
    pub body: Vec<Op>,
}

/// A consumer fed by an outbox (`delivers` in `anabasis.promises.ts`): it
/// runs only for a row of `entity`, matching `filter`, that a committed
/// transaction created, any number of times; its parameter `param` holds
/// that row's fields, by name.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Delivery {
    pub entity: String,
    pub param: String,
    /// Text fields of the row the filter compares with a literal.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub filter: BTreeMap<String, String>,
    pub at: Loc,
}

/// What starts a process, for the report: the model treats every kind alike
/// (any time, any number of times, any input), which covers duplicate and
/// out-of-order delivery.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum Trigger {
    /// A request: `"POST /orders/:id/ship"`.
    Http { route: String },
    /// A message or job delivered from outside: a topic, a pattern, a queue.
    Message {
        /// The messaging system, as the framework adapter names it (`kafka`,
        /// `bullmq`); absent when the framework does not say.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        transport: Option<String>,
        channel: String,
    },
    /// A schedule: the expression, or the name of a constant for it.
    Cron { schedule: String },
    /// Generic mode: an exported function, or a method of an exported
    /// class, that reaches the database. What calls it is unknown.
    Exported,
}

/// What found an entry point: the framework adapter, or generic mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum FoundBy {
    Framework,
    Generic,
}

impl Trigger {
    pub fn found_by(&self) -> FoundBy {
        match self {
            Trigger::Exported => FoundBy::Generic,
            Trigger::Http { .. } | Trigger::Message { .. } | Trigger::Cron { .. } => {
                FoundBy::Framework
            }
        }
    }
}

impl fmt::Display for Trigger {
    /// For the report: `POST /orders`, `message order.paid`, `cron ...`,
    /// `exported`.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Trigger::Http { route } => write!(f, "{route}"),
            Trigger::Message { channel, .. } => write!(f, "message {channel}"),
            Trigger::Cron { schedule } => write!(f, "cron {schedule}"),
            Trigger::Exported => write!(f, "exported"),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum Op {
    Create {
        entity: String,
        status: CreateStatus,
        /// The value of every tracked numeric field of the new row.
        #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
        set: BTreeMap<String, Val>,
        /// For an outbox row: the text fields a delivery filters on, set to
        /// a literal. A field left out may hold anything.
        #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
        tags: BTreeMap<String, String>,
        /// What the create does when a unique key of the new row is taken:
        /// fail (`create`, `createMany`), or insert nothing and go on
        /// (`createMany` with `skipDuplicates`).
        #[serde(default, skip_serializing_if = "OnConflict::is_throw")]
        on_conflict: OnConflict,
        /// Name given to the created row when a later operation references its
        /// identity (e.g. `tx.id`).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        bind: Option<String>,
        at: Loc,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        via: Vec<Loc>,
    },
    Read {
        entity: String,
        row: Row,
        #[serde(rename = "where")]
        filter: Where,
        /// What the filter says about tracked fields (numbers and
        /// relations): every one must hold for a row to match.
        #[serde(default, rename = "match", skip_serializing_if = "Vec::is_empty")]
        matches: Vec<FieldCmp>,
        /// Every part of the filter is in `where` and `match`: the read
        /// finds a row whenever one matches.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        exact: bool,
        bind: String,
        on_no_match: OnNoMatch,
        at: Loc,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        via: Vec<Loc>,
    },
    ReadMany {
        entity: String,
        #[serde(rename = "where")]
        filter: Where,
        /// What the filter says about relations, as on `read`.
        #[serde(default, rename = "match", skip_serializing_if = "Vec::is_empty")]
        matches: Vec<FieldCmp>,
        /// The whole `where` is in `where` and `match`: a row the model holds
        /// is in the list exactly when it matches them.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        exact: bool,
        bind: String,
        at: Loc,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        via: Vec<Loc>,
    },
    Write {
        entity: String,
        row: Row,
        #[serde(rename = "where")]
        filter: Where,
        /// What the filter says about tracked numeric fields: every one must
        /// hold for the row to match.
        #[serde(default, rename = "match", skip_serializing_if = "Vec::is_empty")]
        matches: Vec<FieldCmp>,
        /// The status it sets; absent when it leaves the status alone.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        to: Option<To>,
        /// What it does to tracked numeric fields.
        #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
        set: BTreeMap<String, Update>,
        /// The `set_later` fields of the entity it gives a value.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        sets: Vec<String>,
        /// What the filter says about a related row (`queue: { status:
        /// ACTIVE }`): the row matches only while that row does too.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        related: Vec<Related>,
        on_no_match: OnNoMatch,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        bind: Option<String>,
        at: Loc,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        via: Vec<Loc>,
    },
    Lock {
        #[serde(flatten)]
        lock: Lock,
        /// A row lock that throws when it finds no row: Prisma's `update`
        /// of a row it only locks (`data` changes nothing tracked).
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        throws: bool,
        at: Loc,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        via: Vec<Loc>,
    },
    Transaction {
        isolation: Isolation,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        wrapper: Option<String>,
        at: Loc,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        via: Vec<Loc>,
        body: Vec<Op>,
    },
    If {
        cond: Cond,
        at: Loc,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        via: Vec<Loc>,
        then: Vec<Op>,
        #[serde(default, rename = "else", skip_serializing_if = "Vec::is_empty")]
        otherwise: Vec<Op>,
    },
    ForEach {
        /// The `read_many` bind the loop walks; absent when it walks
        /// something the extractor does not track.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        source: Option<String>,
        bind: String,
        at: Loc,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        via: Vec<Loc>,
        body: Vec<Op>,
    },
    Throw {
        at: Loc,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        via: Vec<Loc>,
    },
    /// `body`, which a `leave` with this `label` inside it leaves, going on
    /// after the block. Where the code joins again (after a `return` in one
    /// branch and not the other, after a catch): what follows is written
    /// once. Never left from inside a loop or a transaction.
    /// `at` is where the code that joins is: the function, the `try`, the
    /// loop or the labeled block.
    Block {
        label: u32,
        at: Loc,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        via: Vec<Loc>,
        body: Vec<Op>,
    },
    /// Goes on after the block around it with this `label`; `at` is that
    /// block's.
    Leave {
        label: u32,
        at: Loc,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        via: Vec<Loc>,
    },
    /// A call that asks `provider` about one row and returns what it did
    /// with it, or nothing; `bind` names the answer. Not a database
    /// statement.
    Ask {
        provider: String,
        row: Row,
        bind: String,
        at: Loc,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        via: Vec<Loc>,
    },
    /// `count` or `sum` over the rows of `entity` the filter matches: the
    /// number of rows, or the total of `sum` over them (0 when none match).
    /// `bind` names the number. Only reads: no lock, no row named.
    Aggregate {
        entity: String,
        #[serde(rename = "where")]
        filter: Where,
        /// What the filter says about tracked fields and relations: every
        /// one must hold for a row to count.
        #[serde(default, rename = "match", skip_serializing_if = "Vec::is_empty")]
        matches: Vec<FieldCmp>,
        /// The field it totals; absent for a count.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        sum: Option<String>,
        bind: String,
        at: Loc,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        via: Vec<Loc>,
    },
    /// An insert that skips a duplicate key (`createMany` with
    /// `skipDuplicates`, `INSERT ... ON CONFLICT DO NOTHING`) of one row of
    /// `entity` whose unique fields are `key`; `bind` says whether it
    /// inserted (`matched`). A second insert of a key waits for the
    /// transaction of the first, then inserts nothing if it committed.
    Claim {
        entity: String,
        key: BTreeMap<String, String>,
        bind: String,
        at: Loc,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        via: Vec<Loc>,
    },
    /// A call to `target`, a function some promise counts the calls of
    /// (`calls`), with the values of the argument fields that promise names.
    /// Not a database statement, and no rollback undoes it.
    Call {
        target: String,
        args: BTreeMap<String, Val>,
        at: Loc,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        via: Vec<Loc>,
    },
    /// Code the extractor could not follow may create, write or delete rows
    /// of `entity`, any number of times, with any status. With `fields`, a
    /// write summary (work started without waiting for it): it only
    /// updates rows of `entity` that exist, and only these fields of them,
    /// to any value, any number of times; it creates and deletes none.
    Havoc {
        entity: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        fields: Option<Vec<String>>,
        at: Loc,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        via: Vec<Loc>,
    },
}

/// An exclusive lock held until the transaction around it ends.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Lock {
    /// On one row: excludes every write to it and every other lock on it.
    Row { entity: String, row: Row },
    /// On a key the code computes: excludes only holders of an equal key.
    Key { key: Key },
}

/// A transaction's isolation level, in the SQL standard's names. The
/// database adapter says which level a transaction gets when the code asks
/// for none, and which one it really gets for each level the code asks for.
/// Only `Serializable` changes the model: such a transaction is one atomic
/// step. Every other level, `Unknown` included, lets each statement be its
/// own step, which allows the most interleavings.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Isolation {
    ReadUncommitted,
    ReadCommitted,
    RepeatableRead,
    Snapshot,
    Serializable,
    /// Not a literal the extractor could read.
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OnNoMatch {
    Throw,
    Noop,
}

/// What a create does when a unique key of the new row is taken.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OnConflict {
    /// The statement fails: the run stops, its transaction rolls back.
    #[default]
    Throw,
    /// Nothing is inserted and the run goes on.
    Skip,
}

impl OnConflict {
    fn is_throw(&self) -> bool {
        *self == Self::Throw
    }
}

/// The status a `create` gives the new row.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "CreateStatusRepr", into = "CreateStatusRepr")]
pub enum CreateStatus {
    /// The schema's `@default`.
    Default,
    State(String),
    Unknown,
}

#[derive(Serialize, Deserialize)]
#[serde(untagged)]
enum CreateStatusRepr {
    Default { default: bool },
    Name(String),
}

impl From<CreateStatus> for CreateStatusRepr {
    fn from(value: CreateStatus) -> Self {
        match value {
            CreateStatus::Default => CreateStatusRepr::Default { default: true },
            CreateStatus::State(s) => CreateStatusRepr::Name(s),
            CreateStatus::Unknown => CreateStatusRepr::Name(UNKNOWN.into()),
        }
    }
}

impl TryFrom<CreateStatusRepr> for CreateStatus {
    type Error = String;
    fn try_from(value: CreateStatusRepr) -> Result<Self, String> {
        match value {
            CreateStatusRepr::Default { default: true } => Ok(CreateStatus::Default),
            CreateStatusRepr::Default { default: false } => Err("`default` must be true".into()),
            CreateStatusRepr::Name(s) if s == UNKNOWN => Ok(CreateStatus::Unknown),
            CreateStatusRepr::Name(s) => Ok(CreateStatus::State(s)),
        }
    }
}

const UNKNOWN: &str = "unknown";

/// The status a write sets.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(from = "String", into = "String")]
pub enum To {
    State(String),
    /// Any status: the extractor cannot tell which.
    Unknown,
}

impl From<String> for To {
    fn from(value: String) -> Self {
        if value == UNKNOWN {
            To::Unknown
        } else {
            To::State(value)
        }
    }
}

impl From<To> for String {
    fn from(value: To) -> Self {
        match value {
            To::State(s) => s,
            To::Unknown => UNKNOWN.into(),
        }
    }
}

/// Which row a statement targets.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "RowRepr", into = "RowRepr")]
pub enum Row {
    /// Whatever rows the status filter (and filters the IR drops) match.
    All,
    /// The row whose unique `field` equals `value`, a name rooted at the
    /// process inputs and binds (`"?"` when the extractor cannot name it).
    Unique { field: String, value: String },
}

#[derive(Serialize, Deserialize)]
#[serde(untagged)]
enum RowRepr {
    All(String),
    Unique(std::collections::BTreeMap<String, String>),
}

impl From<Row> for RowRepr {
    fn from(value: Row) -> Self {
        match value {
            Row::All => RowRepr::All("*".into()),
            Row::Unique { field, value } => RowRepr::Unique([(field, value)].into()),
        }
    }
}

impl TryFrom<RowRepr> for Row {
    type Error = String;
    fn try_from(value: RowRepr) -> Result<Self, String> {
        match value {
            RowRepr::All(s) if s == "*" => Ok(Row::All),
            RowRepr::All(s) => Err(format!("row must be \"*\" or an object, not {s:?}")),
            RowRepr::Unique(map) => {
                let mut entries = map.into_iter();
                match (entries.next(), entries.next()) {
                    (Some((field, value)), None) => Ok(Row::Unique { field, value }),
                    _ => Err("a row object names exactly one unique field".into()),
                }
            }
        }
    }
}

/// What a statement's `where` says about the status.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "WhereRepr", into = "WhereRepr")]
pub enum Where {
    Any,
    In(Vec<String>),
    NotIn(Vec<String>),
    /// The status an earlier read (the bind) saw: a compare-and-set.
    SameAs(String),
}

#[derive(Serialize, Deserialize)]
#[serde(untagged)]
enum WhereRepr {
    Any(String),
    In {
        #[serde(rename = "in")]
        states: Vec<String>,
    },
    NotIn {
        not_in: Vec<String>,
    },
    SameAs {
        same_as: String,
    },
}

impl From<Where> for WhereRepr {
    fn from(value: Where) -> Self {
        match value {
            Where::Any => WhereRepr::Any("any".into()),
            Where::In(states) => WhereRepr::In { states },
            Where::NotIn(not_in) => WhereRepr::NotIn { not_in },
            Where::SameAs(same_as) => WhereRepr::SameAs { same_as },
        }
    }
}

impl TryFrom<WhereRepr> for Where {
    type Error = String;
    fn try_from(value: WhereRepr) -> Result<Self, String> {
        match value {
            WhereRepr::Any(s) if s == "any" => Ok(Where::Any),
            WhereRepr::Any(s) => Err(format!("where must be \"any\" or an object, not {s:?}")),
            WhereRepr::In { states } => Ok(Where::In(states)),
            WhereRepr::NotIn { not_in } => Ok(Where::NotIn(not_in)),
            WhereRepr::SameAs { same_as } => Ok(Where::SameAs(same_as)),
        }
    }
}

/// A branch condition, as far as the model can see it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "CondRepr", into = "CondRepr")]
pub enum Cond {
    /// Depends on data outside the model: both branches are possible.
    Opaque,
    /// The status of a read (or loop element) is in / not in `states`.
    Status {
        bind: String,
        negated: bool,
        states: Vec<String>,
    },
    /// The read found its row, or the write matched at least one row.
    Matched(String),
    /// Two integers compare so. A field of a read that found no row makes it
    /// false (and its negation true).
    Cmp {
        left: Val,
        op: CmpOp,
        right: Val,
    },
    /// At least `ms` milliseconds have passed since the instant `stamp` (a
    /// time field of a read) holds, by the clock read where the test runs.
    /// A stamp that holds none, or a read that found no row, counts as
    /// long ago: the test holds.
    Elapsed {
        stamp: String,
        ms: i64,
    },
    /// An answer of a provider or the outcome input of a callback is in /
    /// not in `outcomes`; `None` is no answer.
    Outcome {
        value: String,
        negated: bool,
        outcomes: Vec<Option<String>>,
    },
    /// Some row of the list `read_many` `list` returned has its status in
    /// `states` (`rows.some(r => r.status === S)`, `rows.filter(...).length
    /// > 0`).
    Some {
        list: String,
        states: Vec<String>,
    },
    Not(Box<Cond>),
    And(Vec<Cond>),
    Or(Vec<Cond>),
}

#[derive(Serialize, Deserialize)]
#[serde(untagged)]
enum CondRepr {
    Opaque(String),
    In {
        status: String,
        #[serde(rename = "in")]
        states: Vec<String>,
    },
    NotIn {
        status: String,
        not_in: Vec<String>,
    },
    Matched {
        matched: String,
    },
    Cmp {
        cmp: (Val, CmpOp, Val),
    },
    Elapsed {
        elapsed: String,
        ms: i64,
    },
    OutcomeIn {
        outcome: String,
        #[serde(rename = "in")]
        outcomes: Vec<Option<String>>,
    },
    OutcomeNotIn {
        outcome: String,
        not_in: Vec<Option<String>>,
    },
    Some {
        some: String,
        #[serde(rename = "in")]
        states: Vec<String>,
    },
    Not {
        not: Box<CondRepr>,
    },
    And {
        and: Vec<CondRepr>,
    },
    Or {
        or: Vec<CondRepr>,
    },
}

impl From<Cond> for CondRepr {
    fn from(value: Cond) -> Self {
        match value {
            Cond::Opaque => CondRepr::Opaque("opaque".into()),
            Cond::Status {
                bind,
                negated: false,
                states,
            } => CondRepr::In {
                status: bind,
                states,
            },
            Cond::Status {
                bind,
                negated: true,
                states,
            } => CondRepr::NotIn {
                status: bind,
                not_in: states,
            },
            Cond::Matched(bind) => CondRepr::Matched { matched: bind },
            Cond::Cmp { left, op, right } => CondRepr::Cmp {
                cmp: (left, op, right),
            },
            Cond::Elapsed { stamp, ms } => CondRepr::Elapsed { elapsed: stamp, ms },
            Cond::Outcome {
                value,
                negated: false,
                outcomes,
            } => CondRepr::OutcomeIn {
                outcome: value,
                outcomes,
            },
            Cond::Outcome {
                value,
                negated: true,
                outcomes,
            } => CondRepr::OutcomeNotIn {
                outcome: value,
                not_in: outcomes,
            },
            Cond::Some { list, states } => CondRepr::Some { some: list, states },
            Cond::Not(inner) => CondRepr::Not {
                not: Box::new((*inner).into()),
            },
            Cond::And(items) => CondRepr::And {
                and: items.into_iter().map(Into::into).collect(),
            },
            Cond::Or(items) => CondRepr::Or {
                or: items.into_iter().map(Into::into).collect(),
            },
        }
    }
}

impl TryFrom<CondRepr> for Cond {
    type Error = String;
    fn try_from(value: CondRepr) -> Result<Self, String> {
        Ok(match value {
            CondRepr::Opaque(s) if s == "opaque" => Cond::Opaque,
            CondRepr::Opaque(s) => return Err(format!("unknown condition {s:?}")),
            CondRepr::In { status, states } => Cond::Status {
                bind: status,
                negated: false,
                states,
            },
            CondRepr::NotIn { status, not_in } => Cond::Status {
                bind: status,
                negated: true,
                states: not_in,
            },
            CondRepr::Matched { matched } => Cond::Matched(matched),
            CondRepr::Cmp {
                cmp: (left, op, right),
            } => Cond::Cmp { left, op, right },
            CondRepr::Elapsed { elapsed, ms } => Cond::Elapsed { stamp: elapsed, ms },
            CondRepr::OutcomeIn { outcome, outcomes } => Cond::Outcome {
                value: outcome,
                negated: false,
                outcomes,
            },
            CondRepr::OutcomeNotIn { outcome, not_in } => Cond::Outcome {
                value: outcome,
                negated: true,
                outcomes: not_in,
            },
            CondRepr::Some { some, states } => Cond::Some { list: some, states },
            CondRepr::Not { not } => Cond::Not(Box::new(Cond::try_from(*not)?)),
            CondRepr::And { and } => Cond::And(
                and.into_iter()
                    .map(Cond::try_from)
                    .collect::<Result<_, _>>()?,
            ),
            CondRepr::Or { or } => Cond::Or(
                or.into_iter()
                    .map(Cond::try_from)
                    .collect::<Result<_, _>>()?,
            ),
        })
    }
}

/// The text a lock on a parent row opens its key with: `FOR UPDATE` of the
/// `parent` row whose `column` is the `fk` of a `child` row, which the key's
/// row part names. The data-access adapter writes it; trace conformance
/// reads it back to find which row a lock query was about.
pub fn parent_lock_text(child: &str, fk: &str, parent: &str, column: &str) -> String {
    format!("{child}.{fk} -> {parent}.{column} FOR UPDATE of ")
}

/// The child entity and foreign key of a key opened by [`parent_lock_text`].
pub fn parse_parent_lock(text: &str) -> Option<(&str, &str)> {
    let (left, rest) = text.split_once(" -> ")?;
    rest.ends_with(" FOR UPDATE of ").then_some(())?;
    left.split_once('.')
}

/// A lock key. Two keys conflict only when they are equal, and `Unknown` is
/// equal to nothing.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "KeyRepr", into = "KeyRepr")]
pub enum Key {
    Unknown,
    Known {
        /// The function the database adapter found applied to the
        /// concatenated parts (`hashtext`), if any: compared, never evaluated.
        func: Option<String>,
        parts: Vec<KeyPart>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum KeyPart {
    Text(String),
    /// The value of `field` of a `row` (entity) row: the one whose `field`
    /// is `value`, a name of this process (see `Row::Unique`).
    Row {
        row: String,
        field: String,
        value: String,
    },
}

#[derive(Serialize, Deserialize)]
#[serde(untagged)]
enum KeyRepr {
    Unknown(String),
    Known {
        #[serde(rename = "fn")]
        func: Option<String>,
        parts: Vec<KeyPart>,
    },
}

impl From<Key> for KeyRepr {
    fn from(value: Key) -> Self {
        match value {
            Key::Unknown => KeyRepr::Unknown(UNKNOWN.into()),
            Key::Known { func, parts } => KeyRepr::Known { func, parts },
        }
    }
}

impl TryFrom<KeyRepr> for Key {
    type Error = String;
    fn try_from(value: KeyRepr) -> Result<Self, String> {
        match value {
            KeyRepr::Unknown(s) if s == UNKNOWN => Ok(Key::Unknown),
            KeyRepr::Unknown(s) => Err(format!("a key is \"unknown\" or an object, not {s:?}")),
            KeyRepr::Known { func, parts } => Ok(Key::Known { func, parts }),
        }
    }
}

/// A number the IR can name: a literal, or a name rooted at the process
/// inputs and binds (`"qty"`, `"product.stock"`). `"?"` is a value the
/// extractor could not name: any value. A literal that is not an integer is
/// `{"dec": "10.5"}`, exact, in canonical form (see [`Dec`]); a sum or a
/// difference of two values is `{"plus": [a, b]}` or `{"minus": [a, b]}`. A
/// value of an enum field is a label (`{"label": "DEBIT"}`), or the name of
/// such a field of a read.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(untagged)]
pub enum Val {
    Int(i64),
    Name(String),
    Dec {
        dec: Dec,
    },
    /// `a + b` (Decimal.js `.plus`), exact.
    Plus {
        plus: Box<[Val; 2]>,
    },
    /// `a - b` (Decimal.js `.minus`; `.negated()` is `0 - a`), exact.
    Minus {
        minus: Box<[Val; 2]>,
    },
    Label {
        label: String,
    },
    /// For a time field: the instant the clock gives when the statement
    /// runs (`{"now": true}`).
    Now(Now),
    /// For a time field: no instant (`null`).
    Null,
}

/// The marker of [`Val::Now`]: serialized as `{"now": true}`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct Now;

impl Serialize for Now {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeMap;
        let mut map = s.serialize_map(Some(1))?;
        map.serialize_entry("now", &true)?;
        map.end()
    }
}

impl<'de> Deserialize<'de> for Now {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Repr {
            now: bool,
        }
        match Repr::deserialize(d)? {
            Repr { now: true } => Ok(Now),
            Repr { now: false } => Err(serde::de::Error::custom("`now` is always true")),
        }
    }
}

/// An exact decimal literal that is not an integer: digits with one `.`,
/// an optional leading `-`, no trailing zero after the point, and no
/// leading zero before it but one (`"0.5"`, `"-10.25"`).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct Dec(String);

/// A decimal literal as code or a trace writes it (`"10.50"`, `-3`, `1e2`
/// is not one), as an integer or a canonical [`Dec`]; `None` when it is not
/// a plain decimal number.
pub fn parse_decimal(text: &str) -> Option<Val> {
    let t = text.trim();
    let (neg, digits) = match t.strip_prefix('-') {
        Some(rest) => (true, rest),
        None => (false, t.strip_prefix('+').unwrap_or(t)),
    };
    let (int, frac) = digits.split_once('.').unwrap_or((digits, ""));
    if (int.is_empty() && frac.is_empty())
        || !int.bytes().all(|b| b.is_ascii_digit())
        || !frac.bytes().all(|b| b.is_ascii_digit())
    {
        return None;
    }
    let int = int.trim_start_matches('0');
    let frac = frac.trim_end_matches('0');
    let sign = if neg && !(int.is_empty() && frac.is_empty()) {
        "-"
    } else {
        ""
    };
    if frac.is_empty() {
        let n: i64 = format!("{sign}{}", if int.is_empty() { "0" } else { int })
            .parse()
            .ok()?;
        return Some(Val::Int(n));
    }
    let int = if int.is_empty() { "0" } else { int };
    Some(Val::Dec {
        dec: Dec(format!("{sign}{int}.{frac}")),
    })
}

impl Dec {
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// The value in units of `10^-scale`, when it is a whole number of them
    /// and fits an `i64`.
    pub fn units(&self, scale: u32) -> Option<i64> {
        let (neg, rest) = match self.0.strip_prefix('-') {
            Some(r) => (true, r),
            None => (false, self.0.as_str()),
        };
        let (int, frac) = rest.split_once('.')?;
        if frac.len() > scale as usize {
            return None;
        }
        let digits = format!("{int}{frac}{}", "0".repeat(scale as usize - frac.len()));
        let n: i64 = digits.parse().ok().filter(|n: &i64| *n <= MAX_UNITS)?;
        Some(if neg { -n } else { n })
    }
}

impl TryFrom<String> for Dec {
    type Error = String;
    fn try_from(value: String) -> Result<Self, String> {
        match parse_decimal(&value) {
            Some(Val::Dec { dec }) if dec.0 == value => Ok(dec),
            _ => Err(format!(
                "{value:?} is not a canonical decimal that is not an integer"
            )),
        }
    }
}

impl From<Dec> for String {
    fn from(value: Dec) -> Self {
        value.0
    }
}

/// The finest unit a model counts in: `10^-6`. A column with more places
/// (Prisma's default `Decimal(65, 30)`) is counted in millionths, so real
/// amounts stay within the 32-bit integers TLC computes with; a value with
/// more places is not followed, which the report says.
pub const MAX_UNIT_SCALE: u32 = 6;

/// The scale a model counts a column of `scale` places in.
pub fn unit_scale(scale: u32) -> u32 {
    scale.min(MAX_UNIT_SCALE)
}

/// `n` in units of `10^-scale`, when it fits an `i64`.
pub fn scaled(n: i64, scale: u32) -> Option<i64> {
    10i64
        .checked_pow(scale)
        .and_then(|f| n.checked_mul(f))
        .filter(|u| u.abs() <= MAX_UNITS)
}

/// The largest number of units a model holds: TLC computes with 32-bit
/// integers, and the NaN marker (`check::model::NAN`) lies beyond it. A
/// literal past it is any value (and noted); a promise literal past it is
/// an error; a trace value past it cannot be told.
pub const MAX_UNITS: i64 = 1_000_000_000;

impl Val {
    pub fn unknown() -> Val {
        Val::Name("?".into())
    }

    pub fn is_unknown(&self) -> bool {
        matches!(self, Val::Name(n) if n == "?")
    }
}

/// What a write does to a numeric field: sets it, or adds or subtracts.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "UpdateRepr", into = "UpdateRepr")]
pub enum Update {
    Set(Val),
    Add(Val),
    Sub(Val),
}

#[derive(Serialize, Deserialize)]
#[serde(untagged)]
enum UpdateRepr {
    Add { add: Val },
    Sub { sub: Val },
    Set(Val),
}

impl From<Update> for UpdateRepr {
    fn from(value: Update) -> Self {
        match value {
            Update::Set(v) => UpdateRepr::Set(v),
            Update::Add(v) => UpdateRepr::Add { add: v },
            Update::Sub(v) => UpdateRepr::Sub { sub: v },
        }
    }
}

impl TryFrom<UpdateRepr> for Update {
    type Error = String;
    fn try_from(value: UpdateRepr) -> Result<Self, String> {
        Ok(match value {
            UpdateRepr::Set(v) => Update::Set(v),
            UpdateRepr::Add { add } => Update::Add(add),
            UpdateRepr::Sub { sub } => Update::Sub(sub),
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum CmpOp {
    #[serde(rename = "=")]
    Eq,
    #[serde(rename = "!=")]
    Ne,
    #[serde(rename = "<")]
    Lt,
    #[serde(rename = "<=")]
    Le,
    #[serde(rename = ">")]
    Gt,
    #[serde(rename = ">=")]
    Ge,
}

impl CmpOp {
    /// `a op b` is `b flipped a`.
    pub fn flipped(self) -> CmpOp {
        match self {
            CmpOp::Lt => CmpOp::Gt,
            CmpOp::Le => CmpOp::Ge,
            CmpOp::Gt => CmpOp::Lt,
            CmpOp::Ge => CmpOp::Le,
            other => other,
        }
    }
}

/// A filter on a row of another entity that the written row relates to
/// through a foreign key (`queue: { status: ACTIVE }` on a job): the write
/// matches a row only while its related row satisfies `where` and `match`.
/// Postgres reads the related row at the statement's snapshot, without
/// locking it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Related {
    pub entity: String,
    /// The written row's foreign key the filter goes through (`queueId`).
    pub fk: String,
    /// The related row, named by the foreign key's value in the same
    /// `where` (`queueId`), or `"?"`.
    pub row: Row,
    #[serde(rename = "where")]
    pub filter: Where,
    #[serde(default, rename = "match", skip_serializing_if = "Vec::is_empty")]
    pub matches: Vec<FieldCmp>,
}

/// One condition of a filter on a numeric field: `field op value`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FieldCmp {
    pub field: String,
    pub op: CmpOp,
    pub value: Val,
}

/// A promise from `anabasis.promises.ts`: what must hold for every row of
/// `entity`, at every moment (`promise`), or for every step that changes
/// one (`step`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(try_from = "UserPromiseRepr", into = "UserPromiseRepr")]
pub struct UserPromise {
    pub name: String,
    pub entity: String,
    #[serde(default, skip_serializing_if = "PromiseKind::is_always")]
    pub kind: PromiseKind,
    pub at: Loc,
    /// The names of the rows the promise speaks of, when it speaks of two
    /// different rows at once (`(a, b) => ...`); empty for one row.
    pub rows: Vec<String>,
    pub rule: Rule,
}

/// What a user promise asks.
#[derive(Debug, Clone, PartialEq)]
pub enum Rule {
    /// `holds` must be true of every committed row, at every moment.
    Holds(Expr),
    /// One of the two promises of a lease.
    Lease(Lease),
}

impl UserPromise {
    /// The fields of `entity` the promise reads: its own row's, when it is
    /// a promise on `entity`, and those of the related rows of `entity` it
    /// counts or sums.
    pub fn fields_of(&self, entity: &str, out: &mut std::collections::BTreeSet<String>) {
        if self.entity == entity {
            self.fields(out);
        }
        // A promise whose model rewrites its related rows reads their keys
        // and the fields its terms test or total. (A plain count is read
        // through the counted keys alone.)
        if self.rewrites_related() {
            for r in self.related() {
                if r.entity == entity {
                    r.fields(out);
                }
            }
        }
    }

    /// Its model is built on the IR rewritten for its related rows: some
    /// term filters or totals them (`check::related`). A promise with plain
    /// counts only is checked with the counts of #45.
    pub fn rewrites_related(&self) -> bool {
        self.related().iter().any(|r| r.rewritten())
    }

    /// The related-rows terms of the promise.
    pub fn related(&self) -> Vec<&RelatedRows> {
        let mut out = Vec::new();
        if let Rule::Holds(e) = &self.rule {
            e.related(&mut out);
        }
        out
    }

    /// Every field the promise is about: those `holds` names, or the
    /// lease's time field.
    pub fn fields(&self, out: &mut std::collections::BTreeSet<String>) {
        match &self.rule {
            Rule::Holds(e) => e.fields(out),
            Rule::Lease(l) => {
                out.insert(l.field.clone());
            }
        }
    }
}

/// A lease (`lease<Row>(name, r => r.takenAt, ms)`): a run that writes the
/// clock into `field` owns the row for `ms` milliseconds, or until another
/// run writes it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Lease {
    pub field: String,
    pub ms: i64,
    pub kind: LeaseKind,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LeaseKind {
    /// A run takes a row another run holds only once that lease ran out.
    AfterExpiry,
    /// A run whose lease another run took writes the row no more.
    Fenced,
}

impl LeaseKind {
    pub const ALL: [LeaseKind; 2] = [LeaseKind::AfterExpiry, LeaseKind::Fenced];

    /// The suffix of the promise's name: `job-lease/after-expiry`.
    pub fn suffix(self) -> &'static str {
        match self {
            LeaseKind::AfterExpiry => "after-expiry",
            LeaseKind::Fenced => "fenced",
        }
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct UserPromiseRepr {
    name: String,
    entity: String,
    #[serde(default, skip_serializing_if = "PromiseKind::is_always")]
    kind: PromiseKind,
    at: Loc,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    rows: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    holds: Option<Expr>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    lease: Option<Lease>,
}

impl From<UserPromise> for UserPromiseRepr {
    fn from(p: UserPromise) -> Self {
        let (holds, lease) = match p.rule {
            Rule::Holds(e) => (Some(e), None),
            Rule::Lease(l) => (None, Some(l)),
        };
        UserPromiseRepr {
            name: p.name,
            entity: p.entity,
            kind: p.kind,
            at: p.at,
            rows: p.rows,
            holds,
            lease,
        }
    }
}

impl TryFrom<UserPromiseRepr> for UserPromise {
    type Error = String;
    fn try_from(r: UserPromiseRepr) -> Result<Self, String> {
        let rule = match (r.holds, r.lease) {
            (Some(_), None) if r.kind == PromiseKind::Step && !r.rows.is_empty() => {
                return Err(format!("promise {}: a step is about one row", r.name));
            }
            (Some(e), None) => {
                rows_are_named(&e, &r.rows, r.kind, false)
                    .map_err(|why| format!("promise {}: {why}", r.name))?;
                Rule::Holds(e)
            }
            (None, Some(l)) if r.kind == PromiseKind::Always => Rule::Lease(l),
            _ => {
                return Err(format!(
                    "promise {}: give exactly one of `holds` and `lease`",
                    r.name
                ));
            }
        };
        Ok(UserPromise {
            name: r.name,
            entity: r.entity,
            kind: r.kind,
            at: r.at,
            rows: r.rows,
            rule,
        })
    }
}

/// Every field of `e` names a row the promise has: none for a promise over
/// one row (or inside `ever`), one of `rows` for a promise over two rows,
/// [`BEFORE`] or [`AFTER`] in a step; and `ever` and provider reads appear
/// only where the model computes them (one row; a provider outside `ever`
/// and outside a step). The parser writes nothing else; an IR read from a
/// file may, and would otherwise be checked with another meaning.
fn rows_are_named(
    e: &Expr,
    rows: &[String],
    kind: PromiseKind,
    in_ever: bool,
) -> Result<(), String> {
    if !(rows.is_empty() || rows.len() == 2 && rows[0] != rows[1]) {
        return Err("`rows` names two different rows, or none".into());
    }
    match e {
        Expr::Cmp { left, right, .. } => {
            for t in [left, right] {
                let Term::Field { field, row, .. } = t else {
                    continue;
                };
                let ok = match (row.as_deref(), in_ever, kind) {
                    (None, true, _) => true,
                    (Some(_), true, _) => false,
                    (Some(r), false, PromiseKind::Step) => r == BEFORE || r == AFTER,
                    (Some(r), false, PromiseKind::Always) => rows.iter().any(|n| n == r),
                    (None, false, PromiseKind::Step) => false,
                    (None, false, PromiseKind::Always) => rows.is_empty(),
                };
                if !ok {
                    return Err(format!(
                        "the field `{field}` names no row of the promise ({row:?})"
                    ));
                }
            }
            Ok(())
        }
        Expr::Outcome { .. } => {
            if !rows.is_empty() || kind == PromiseKind::Step || in_ever {
                return Err(
                    "a provider is read only in a promise over one row, outside `ever`".into(),
                );
            }
            Ok(())
        }
        Expr::Ever(inner) => {
            if !rows.is_empty() {
                return Err("a promise over two rows cannot ask `ever`".into());
            }
            rows_are_named(inner, rows, kind, true)
        }
        Expr::Not(e) => rows_are_named(e, rows, kind, in_ever),
        Expr::And(es) | Expr::Or(es) => es
            .iter()
            .try_for_each(|e| rows_are_named(e, rows, kind, in_ever)),
    }
}

/// What a promise is about.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PromiseKind {
    /// The row at every moment: its fields name the row.
    #[default]
    Always,
    /// Every step that changes the committed row: its fields name the row
    /// before or after the step (`row`), and `ever` is about the moments up
    /// to `before`.
    Step,
}

impl PromiseKind {
    fn is_always(&self) -> bool {
        *self == PromiseKind::Always
    }
}

/// A promise's expression: comparisons of the row's fields and literals,
/// and `ever`, which asks about the row's past.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(try_from = "ExprRepr", into = "ExprRepr")]
pub enum Expr {
    Cmp {
        left: Term,
        op: CmpOp,
        right: Term,
    },
    /// What `provider` did with the row is in / not in `outcomes`; `None` is
    /// nothing yet.
    Outcome {
        provider: String,
        negated: bool,
        outcomes: Vec<Option<String>>,
    },
    Not(Box<Expr>),
    And(Vec<Expr>),
    Or(Vec<Expr>),
    /// The expression held on the committed row at some moment since it was
    /// created, up to the one the enclosing expression is about. Its fields
    /// name that moment's row (they have no `row`).
    Ever(Box<Expr>),
}

/// A field of the row (the status, or a tracked number or enum), a number,
/// or a status or enum value name.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(untagged)]
pub enum Term {
    /// `row` names which row: in a promise over two rows, one of their
    /// names; in a step promise, outside `ever`, [`BEFORE`] or [`AFTER`].
    Field {
        field: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        row: Option<String>,
        /// The foreign key the field is read through: `j.queue.status` is
        /// the `status` of the row `queueId` names.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        via: Option<String>,
    },
    Int(i64),
    Dec {
        dec: Dec,
    },
    State(String),
    /// `rows<Child>((c) => c.field === p.id && ...).count()`: how many
    /// committed rows of `entity` are tied to the promise's row and pass
    /// `where`.
    Count {
        count: RelatedRows,
    },
    /// `rows<Child>(...).sum((c) => c.of)`: the total of `of` over them.
    Sum {
        sum: RelatedRows,
    },
    /// `calls(Client.prototype.fn, (c) => c.arg === p.id && ...)`: how many
    /// calls to a function named the promise's row in an argument field.
    Calls {
        calls: CallCount,
    },
}

/// The rows of another entity tied to the promise's row: those whose
/// foreign key `field` holds the row's id, and that pass `where`, a test of
/// their status and enum fields (absent: all of them). `of`, for a sum: the
/// integer field it totals.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RelatedRows {
    pub entity: String,
    pub field: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub references: Option<String>,
    #[serde(default, rename = "where", skip_serializing_if = "Option::is_none")]
    pub filter: Option<Box<Expr>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub of: Option<String>,
}

impl RelatedRows {
    /// A count of every row tied by `field`.
    pub fn all(entity: String, field: String) -> RelatedRows {
        RelatedRows {
            entity,
            field,
            references: None,
            filter: None,
            of: None,
        }
    }

    /// The fields of the related entity it reads.
    pub fn fields(&self, out: &mut std::collections::BTreeSet<String>) {
        out.insert(self.field.clone());
        out.extend(self.of.iter().cloned());
        if let Some(f) = &self.filter {
            f.fields(out);
        }
    }

    /// More than a count of every row tied by the key: the model of a
    /// promise over it rewrites the related rows (`check::related`).
    pub fn rewritten(&self) -> bool {
        self.filter.is_some() || self.of.is_some()
    }
}

/// The calls to `target` whose argument field `row` holds the promise row's
/// id and, for each of `match`, whose argument field `arg` equals the row's
/// field `field` (when the promise is checked).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CallCount {
    pub target: String,
    pub row: String,
    #[serde(default, rename = "match", skip_serializing_if = "Vec::is_empty")]
    pub matches: Vec<ArgField>,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ArgField {
    pub arg: String,
    pub field: String,
}

/// The `row` of a field of the row before a step.
pub const BEFORE: &str = "before";
/// The `row` of a field of the row after a step.
pub const AFTER: &str = "after";

#[derive(Serialize, Deserialize)]
#[serde(untagged)]
enum ExprRepr {
    Cmp {
        cmp: (Term, CmpOp, Term),
    },
    OutcomeIn {
        provider: String,
        #[serde(rename = "in")]
        outcomes: Vec<Option<String>>,
    },
    OutcomeNotIn {
        provider: String,
        not_in: Vec<Option<String>>,
    },
    Not {
        not: Box<ExprRepr>,
    },
    And {
        and: Vec<ExprRepr>,
    },
    Or {
        or: Vec<ExprRepr>,
    },
    Ever {
        ever: Box<ExprRepr>,
    },
}

impl From<Expr> for ExprRepr {
    fn from(value: Expr) -> Self {
        match value {
            Expr::Cmp { left, op, right } => ExprRepr::Cmp {
                cmp: (left, op, right),
            },
            Expr::Outcome {
                provider,
                negated: false,
                outcomes,
            } => ExprRepr::OutcomeIn { provider, outcomes },
            Expr::Outcome {
                provider,
                negated: true,
                outcomes,
            } => ExprRepr::OutcomeNotIn {
                provider,
                not_in: outcomes,
            },
            Expr::Not(e) => ExprRepr::Not {
                not: Box::new((*e).into()),
            },
            Expr::And(es) => ExprRepr::And {
                and: es.into_iter().map(Into::into).collect(),
            },
            Expr::Or(es) => ExprRepr::Or {
                or: es.into_iter().map(Into::into).collect(),
            },
            Expr::Ever(e) => ExprRepr::Ever {
                ever: Box::new((*e).into()),
            },
        }
    }
}

impl TryFrom<ExprRepr> for Expr {
    type Error = String;
    fn try_from(value: ExprRepr) -> Result<Self, String> {
        Ok(match value {
            ExprRepr::Cmp {
                cmp: (left, op, right),
            } => Expr::Cmp { left, op, right },
            ExprRepr::OutcomeIn { provider, outcomes } => Expr::Outcome {
                provider,
                negated: false,
                outcomes,
            },
            ExprRepr::OutcomeNotIn { provider, not_in } => Expr::Outcome {
                provider,
                negated: true,
                outcomes: not_in,
            },
            ExprRepr::Not { not } => Expr::Not(Box::new(Expr::try_from(*not)?)),
            ExprRepr::And { and } => Expr::And(
                and.into_iter()
                    .map(Expr::try_from)
                    .collect::<Result<_, _>>()?,
            ),
            ExprRepr::Or { or } => Expr::Or(
                or.into_iter()
                    .map(Expr::try_from)
                    .collect::<Result<_, _>>()?,
            ),
            ExprRepr::Ever { ever } => Expr::Ever(Box::new(Expr::try_from(*ever)?)),
        })
    }
}

impl Expr {
    /// Every field the expression names.
    pub fn fields(&self, out: &mut std::collections::BTreeSet<String>) {
        match self {
            Expr::Cmp { left, right, .. } => {
                for t in [left, right] {
                    match t {
                        // Read through a relation: the row's own field it
                        // names is the foreign key.
                        Term::Field { via: Some(fk), .. } => {
                            out.insert(fk.clone());
                        }
                        Term::Field { field, .. } => {
                            out.insert(field.clone());
                        }
                        // The fields of the row a call count compares with.
                        Term::Calls { calls } => {
                            out.extend(calls.matches.iter().map(|m| m.field.clone()));
                        }
                        _ => {}
                    }
                }
            }
            Expr::Outcome { .. } => {}
            Expr::Not(e) | Expr::Ever(e) => e.fields(out),
            Expr::And(es) | Expr::Or(es) => es.iter().for_each(|e| e.fields(out)),
        }
    }

    /// Every related-rows term (count or sum) of the expression, in order.
    pub fn related<'e>(&'e self, out: &mut Vec<&'e RelatedRows>) {
        match self {
            Expr::Cmp { left, right, .. } => {
                for t in [left, right] {
                    if let Term::Count { count: r } | Term::Sum { sum: r } = t {
                        out.push(r);
                    }
                }
            }
            Expr::Outcome { .. } => {}
            Expr::Not(e) | Expr::Ever(e) => e.related(out),
            Expr::And(es) | Expr::Or(es) => es.iter().for_each(|e| e.related(out)),
        }
    }

    /// The foreign keys the expression reads a related row through, in
    /// order, once each.
    pub fn vias(&self) -> Vec<String> {
        fn walk(e: &Expr, out: &mut Vec<String>) {
            match e {
                Expr::Cmp { left, right, .. } => {
                    for t in [left, right] {
                        if let Term::Field { via: Some(fk), .. } = t
                            && !out.contains(fk)
                        {
                            out.push(fk.clone());
                        }
                    }
                }
                Expr::Outcome { .. } => {}
                Expr::Not(e) | Expr::Ever(e) => walk(e, out),
                Expr::And(es) | Expr::Or(es) => es.iter().for_each(|e| walk(e, out)),
            }
        }
        let mut out = Vec::new();
        walk(self, &mut out);
        out
    }

    /// Every count of related rows or of calls the expression reads.
    pub fn counts<'e>(&'e self, out: &mut Vec<&'e Term>) {
        match self {
            Expr::Cmp { left, right, .. } => {
                for t in [left, right] {
                    if matches!(t, Term::Count { .. } | Term::Calls { .. }) && !out.contains(&t) {
                        out.push(t);
                    }
                }
            }
            Expr::Outcome { .. } => {}
            Expr::Not(e) => e.counts(out),
            Expr::And(es) | Expr::Or(es) => es.iter().for_each(|e| e.counts(out)),
            Expr::Ever(e) => e.counts(out),
        }
    }

    /// Every `ever` in the expression, inner ones before the `ever` that
    /// holds them, each once.
    pub fn evers(&self, out: &mut Vec<Expr>) {
        match self {
            Expr::Cmp { .. } | Expr::Outcome { .. } => {}
            Expr::Not(e) => e.evers(out),
            Expr::And(es) | Expr::Or(es) => es.iter().for_each(|e| e.evers(out)),
            Expr::Ever(e) => {
                e.evers(out);
                if !out.contains(e) {
                    out.push((**e).clone());
                }
            }
        }
    }

    /// Every provider the expression reads.
    pub fn providers(&self, out: &mut std::collections::BTreeSet<String>) {
        match self {
            Expr::Cmp { .. } => {}
            Expr::Outcome { provider, .. } => {
                out.insert(provider.clone());
            }
            Expr::Not(e) | Expr::Ever(e) => e.providers(out),
            Expr::And(es) | Expr::Or(es) => es.iter().for_each(|e| e.providers(out)),
        }
    }
}

/// A `*_PREDECESSORS` table: for each status, the statuses it may come from.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TransitionTable {
    pub name: String,
    pub entity: String,
    pub at: Loc,
    /// In enum order.
    #[serde(with = "ordered_map")]
    pub predecessors: Vec<(String, Vec<String>)>,
}

mod ordered_map {
    use serde::de::{MapAccess, Visitor};
    use serde::ser::SerializeMap;
    use serde::{Deserializer, Serializer};

    type Entries = Vec<(String, Vec<String>)>;

    pub fn serialize<S: Serializer>(entries: &Entries, s: S) -> Result<S::Ok, S::Error> {
        let mut map = s.serialize_map(Some(entries.len()))?;
        for (k, v) in entries {
            map.serialize_entry(k, v)?;
        }
        map.end()
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Entries, D::Error> {
        struct V;
        impl<'de> Visitor<'de> for V {
            type Value = Entries;
            fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
                f.write_str("a map from status to statuses")
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Entries, A::Error> {
                let mut out = Vec::new();
                while let Some(entry) = map.next_entry()? {
                    out.push(entry);
                }
                Ok(out)
            }
        }
        d.deserialize_map(V)
    }
}

/// Code that touches a tracked entity in a way the IR does not model
/// completely, or leaves out. Each entry either sits behind an "any status"
/// operation in the IR, is not in the model at all, or is omitted because
/// leaving it out matches database runtime semantics (`exact: true`); the
/// report must show it either way.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Uncovered {
    pub at: Loc,
    pub why: String,
    /// Leaving this construct out of the IR matches database runtime semantics
    /// (for example, a pure single-statement transaction-scoped lock taken on
    /// the plain client outside any transaction is released when its statement
    /// ends). Absent (`false`) by default: conservative, non-exact.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub exact: bool,
}

impl Uncovered {
    /// A non-exact uncovered entry (conservative default).
    pub fn new(at: Loc, why: impl Into<String>) -> Self {
        Self {
            at,
            why: why.into(),
            exact: false,
        }
    }

    /// An uncovered entry whose omission from the IR matches database runtime
    /// semantics exactly.
    pub fn exact(at: Loc, why: impl Into<String>) -> Self {
        Self {
            at,
            why: why.into(),
            exact: true,
        }
    }
}

/// `file:line:column`, relative to the project root, 1-based. The column
/// counts characters.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct Loc {
    pub file: String,
    pub line: u32,
    pub column: u32,
}

impl fmt::Display for Loc {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}:{}:{}", self.file, self.line, self.column)
    }
}

impl From<Loc> for String {
    fn from(value: Loc) -> Self {
        value.to_string()
    }
}

impl TryFrom<String> for Loc {
    type Error = String;
    fn try_from(value: String) -> Result<Self, String> {
        let mut parts = value.rsplitn(3, ':');
        let column = parts.next().and_then(|c| c.parse().ok());
        let line = parts.next().and_then(|l| l.parse().ok());
        match (parts.next(), line, column) {
            (Some(file), Some(line), Some(column)) if !file.is_empty() => Ok(Loc {
                file: file.into(),
                line,
                column,
            }),
            _ => Err(format!("{value:?} is not file:line:column")),
        }
    }
}
