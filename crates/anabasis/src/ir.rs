//! The intermediate representation: what the extractor hands to the model
//! generator. `docs/ir.md` describes every field and the rules behind it; this
//! module is its executable form.
//!
//! The JSON shape is part of the contract (expected IRs in the corpus are
//! compared against it), so the small enums below serialize through explicit
//! representation types instead of serde's defaults.

use std::fmt;

use serde::{Deserialize, Serialize};

/// Bumped whenever the JSON shape changes.
pub const VERSION: u32 = 2;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Ir {
    pub ir: u32,
    pub entities: Vec<Entity>,
    pub processes: Vec<Process>,
    pub transition_tables: Vec<TransitionTable>,
    pub uncovered: Vec<Uncovered>,
}

/// A Prisma model with a `status` field typed by an enum.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Entity {
    pub name: String,
    pub status: StatusField,
    /// In enum order.
    pub states: Vec<State>,
    /// From `@default(...)` on the status field.
    pub default: Option<String>,
    /// From `anabasis.toml`.
    pub terminal: Vec<String>,
    /// Unique fields whose value is drawn at random when the row is created
    /// (`@default(uuid())`, `cuid()`, `nanoid()`, `ulid()`) and that no create
    /// in the code sets: no run can name the row by them before a create made
    /// it. In schema order.
    pub generated: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StatusField {
    pub field: String,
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
    pub body: Vec<Op>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum Trigger {
    Http {
        route: String,
    },
    Kafka {
        topic: String,
    },
    /// A microservice message on a transport other than Kafka.
    Event {
        pattern: String,
    },
    Bullmq {
        queue: String,
    },
    Cron {
        schedule: String,
    },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum Op {
    Create {
        entity: String,
        status: CreateStatus,
        at: Loc,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        via: Vec<Loc>,
    },
    Read {
        entity: String,
        row: Row,
        #[serde(rename = "where")]
        filter: Where,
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
        to: To,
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
        at: Loc,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        via: Vec<Loc>,
    },
    Transaction {
        isolation: String,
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
    /// Code the extractor could not follow may create, write or delete rows
    /// of `entity`, any number of times, with any status.
    Havoc {
        entity: String,
        at: Loc,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        via: Vec<Loc>,
    },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Lock {
    /// `SELECT ... FOR UPDATE` on one row.
    Row { entity: String, row: Row },
    /// `pg_advisory_xact_lock`.
    Advisory { key: Key },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OnNoMatch {
    Throw,
    Noop,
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
}

impl From<Where> for WhereRepr {
    fn from(value: Where) -> Self {
        match value {
            Where::Any => WhereRepr::Any("any".into()),
            Where::In(states) => WhereRepr::In { states },
            Where::NotIn(not_in) => WhereRepr::NotIn { not_in },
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

/// An advisory lock key. Two keys conflict only when they are equal, and
/// `Unknown` is equal to nothing.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "KeyRepr", into = "KeyRepr")]
pub enum Key {
    Unknown,
    Known {
        /// The SQL function around the concatenated parts (`hashtext`), if any.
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
/// exactly. Each entry either sits behind an "any status" operation in the
/// IR or is not in the model at all; the report must show it either way.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Uncovered {
    pub at: Loc,
    pub why: String,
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
