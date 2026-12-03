//! Symbolic values: what the interpreter knows about an expression without
//! running it.

use std::collections::{BTreeSet, HashMap};
use std::rc::Rc;

use oxc_ast::ast::{ArrowFunctionExpression, Class, Function};

use super::ops::{BindId, ICond, IRow, Name};
use crate::ir::Loc;
use crate::project::FileId;

/// Which connection a statement runs on: the client (autocommit) or the
/// transaction client of one transaction.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Handle {
    Client,
    Tx(u32),
    /// A configured ambient client: the transaction an ambient wrapper has
    /// open where the client is used, else the client. Resolved on each use
    /// (`Extractor::here`), as the proxy resolves it on each property read.
    Ambient,
}

#[derive(Clone)]
pub enum Value<'a> {
    /// Anything that is not a database handle, as far as the extractor knows.
    Unknown,
    /// A lookup by a key the table lacks: `undefined`, or a member of
    /// `Object.prototype` (`constructor`, `toString`), never one of the
    /// table's values (`lookup`).
    Missing,
    Undefined,
    Null,
    Bool(bool),
    Num(f64),
    Str(String),
    Template(Rc<Vec<TPart<'a>>>),
    Array(Rc<Vec<Value<'a>>>),
    Object(Rc<Obj<'a>>),
    /// A value rooted at the process inputs or at a bind.
    Name(Name),
    /// The `status` of a read or loop element.
    Status(BindId),
    /// The row a read returned (or a loop element).
    Row(Rc<RowVal>),
    /// What a read of many rows returned.
    Rows {
        bind: BindId,
        entity: usize,
        has_status: bool,
        /// The tracked numeric fields the rows carry.
        nums: Rc<BTreeSet<String>>,
    },
    /// `rows.filter(pred)` on what `findMany` returned: the rows whose
    /// status is in `states` (`None`: a predicate the extractor cannot read).
    Filtered {
        list: BindId,
        states: Option<Vec<String>>,
    },
    /// The `length` of such rows: how many have their status in `states`.
    Tally {
        list: BindId,
        states: Option<Vec<String>>,
    },
    /// What a write returned.
    WriteResult(BindId),
    /// How many rows a write changed.
    Count(BindId),
    Cond(ICond),
    Db(Handle),
    /// `client.order`: the accessor of a model (by index in the schema).
    Delegate(Handle, usize),
    Instance(Rc<Instance<'a>>),
    Class(ClassRef<'a>),
    Func(Rc<Func<'a>>),
    /// An enum of the schema (`OrderStatus`).
    Enum(String),
    /// A raw statement fragment the data-access adapter built.
    Sql(Rc<Sql<'a>>),
    /// `client[name]` or `client.order[name]` with a name only known at run
    /// time: any model (`None`) or any method of one model.
    DbDynamic(Handle, Option<usize>),
    /// One of several values chosen at run time (a condition, a fallback, a
    /// reassignment), at least one of which reaches the database. Holds the
    /// candidates the extractor saw, so their database calls count as reached.
    Reaching(Rc<Vec<Value<'a>>>),
    /// The namespace object of the data-access library (its helpers and
    /// enums), which only the data-access adapter reads.
    Namespace,
    /// Exactly one of these values, which one decided by something the
    /// code does not show (the container's configuration). Member access
    /// maps over the alternatives, and a call on it runs each one as an
    /// alternative of the IR: an `if` with an opaque condition per value.
    OneOf(Rc<Vec<Value<'a>>>),
    /// The Decimal.js class the data-access library re-exports.
    DecimalCtor,
    /// A Decimal.js value made from this value (`new Decimal(x)`):
    /// the same number, with Decimal.js methods.
    Decimal(Rc<Value<'a>>),
    /// A number already in the IR's terms (a sum or a difference).
    Number(super::ops::IVal),
    /// A function of a known package that makes a random id (`uuid`'s `v7`).
    IdGenerator,
    /// What such a function returned: a value no other run can know.
    RandomId,
    /// A dependency typed by a project interface or abstract class: the
    /// extractor cannot tell which implementation the container injects.
    Unresolved(Rc<Unresolved>),
    /// An instant or a span of time, in milliseconds (only when a lease
    /// names a time field).
    Time(Rc<TimeLin>),
    /// What `getStore()` returns inside the ambient transaction with this
    /// id when the wrapper keeps an object there: its transaction client and
    /// its after-commit queue (`AmbientStore`). Never nullish.
    AmbientCtx(u32),
    /// The after-commit queue of the ambient transaction with this id:
    /// `push` queues a hook.
    AfterCommit(u32),
    /// An escaped or mutated object/array whose exact properties are unknown.
    /// Behaves like `Unknown` until a DB-reaching value is written into it,
    /// after which it behaves like `Reaching` across all aliases (#73).
    Mutable(u32),
}

/// `now·clock + stamp·(a time field of a read) + k` milliseconds. `Date`
/// objects and the numbers `getTime()` gives are the same thing here.
#[derive(Clone, Debug)]
pub struct TimeLin {
    /// The coefficient of the clock.
    pub now: i64,
    /// When the clock was read (see `Extractor::clock`): `None` when two
    /// readings were mixed.
    pub epoch: Option<u64>,
    /// A time field of a read and its coefficient.
    pub stamp: Option<(Name, i64)>,
    pub k: i64,
    /// Arithmetic the extractor did not follow went into it.
    pub lost: bool,
    /// A `Date` object, not the number it stands for: `+` on it builds a
    /// string.
    pub date: bool,
    /// May be `NaN`: a field that may hold no instant read through `?.`
    /// with no `?? 0` (`undefined` in arithmetic), every comparison false.
    pub nan: bool,
}

impl TimeLin {
    /// `Date.now()`; `new Date()` is the same, as a `Date`.
    pub fn clock(epoch: u64) -> TimeLin {
        TimeLin {
            now: 1,
            epoch: Some(epoch),
            ..TimeLin::constant(0)
        }
    }

    /// A time field of a read: a `Date`.
    pub fn stamp(name: Name) -> TimeLin {
        TimeLin {
            stamp: Some((name, 1)),
            date: true,
            ..TimeLin::constant(0)
        }
    }

    pub fn constant(k: i64) -> TimeLin {
        TimeLin {
            now: 0,
            epoch: None,
            stamp: None,
            k,
            lost: false,
            date: false,
            nan: false,
        }
    }

    /// The same instant as a number (`getTime()`, unary `+`).
    pub fn number(&self) -> TimeLin {
        TimeLin {
            date: false,
            ..self.clone()
        }
    }

    pub fn lost() -> TimeLin {
        TimeLin {
            lost: true,
            ..TimeLin::constant(0)
        }
    }

    /// `self + sign·other`.
    pub fn plus(&self, other: &TimeLin, sign: i64) -> TimeLin {
        let epoch = match (self.now, other.now) {
            (0, _) => other.epoch,
            (_, 0) => self.epoch,
            _ if self.epoch == other.epoch => self.epoch,
            _ => None,
        };
        let (stamp, lost) = match (&self.stamp, &other.stamp) {
            (None, None) => (None, false),
            (Some(s), None) => (Some(s.clone()), false),
            (None, Some((n, c))) => (Some((n.clone(), sign * c)), false),
            (Some((a, ca)), Some((b, cb))) if a == b => {
                let c = ca + sign * cb;
                ((c != 0).then(|| (a.clone(), c)), false)
            }
            _ => (None, true),
        };
        // `+` with a `Date` concatenates strings.
        let concat = sign == 1 && (self.date || other.date);
        TimeLin {
            now: self.now + sign * other.now,
            epoch,
            stamp,
            k: self.k + sign * other.k,
            lost: lost || concat || self.lost || other.lost,
            date: false,
            nan: self.nan || other.nan,
        }
    }
}

pub struct Unresolved {
    /// The type's name, for the report.
    pub name: String,
    /// Where the type is declared.
    pub file: FileId,
    pub symbol: oxc_semantic::SymbolId,
}

#[derive(Clone)]
pub enum TPart<'a> {
    Text(String),
    Value(Value<'a>),
}

/// The members of `Object.prototype`, which a literal has without saying.
const OBJECT_PROTOTYPE: [&str; 12] = [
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
];

/// An object literal. Later properties win; `opaque` means a spread of
/// something unknown came after the properties it may override.
#[derive(Clone, Default)]
pub struct Obj<'a> {
    pub props: Vec<(String, Value<'a>)>,
    pub opaque: bool,
    /// Keys an opaque object surely lacks, whatever its unknown part holds:
    /// the rest of a destructuring (`const { lines, ...rest } = order`) has
    /// every key of its source but the ones the pattern took (#122).
    pub absent: Vec<String>,
}

impl<'a> Obj<'a> {
    pub fn get(&self, key: &str) -> Value<'a> {
        match self.props.iter().rev().find(|(k, _)| k == key) {
            Some((_, v)) => v.clone(),
            None if self.opaque && !self.absent.iter().any(|a| a == key) => Value::Unknown,
            // Every object literal inherits these (#66 review).
            None if OBJECT_PROTOTYPE.contains(&key) => Value::Missing,
            None => Value::Undefined,
        }
    }

    /// What `const { <taken>, ...rest } = <this object>` leaves in `rest`.
    pub fn without(&self, taken: &[String]) -> Obj<'a> {
        let mut absent = Vec::new();
        if self.opaque {
            absent.extend(self.absent.iter().cloned());
            absent.extend(
                taken
                    .iter()
                    .filter(|t| !absent.contains(t))
                    .cloned()
                    .collect::<Vec<_>>(),
            );
        }
        Obj {
            props: self
                .props
                .iter()
                .filter(|(k, _)| !taken.contains(k))
                .cloned()
                .collect(),
            opaque: self.opaque,
            absent,
        }
    }

    pub fn has(&self, key: &str) -> bool {
        self.props.iter().any(|(k, _)| k == key)
    }
}

pub struct RowVal {
    pub bind: BindId,
    pub entity: usize,
    pub row: IRow,
    pub has_status: bool,
    /// The tracked numeric fields the row carries.
    pub nums: Rc<BTreeSet<String>>,
}

#[derive(Clone, Copy)]
pub struct ClassRef<'a> {
    pub file: FileId,
    pub class: &'a Class<'a>,
}

impl ClassRef<'_> {
    pub fn name(&self) -> String {
        self.class
            .id
            .as_ref()
            .map(|id| id.name.as_str().to_owned())
            .unwrap_or_else(|| "<anonymous>".into())
    }

    pub fn key(&self) -> usize {
        std::ptr::from_ref(self.class) as usize
    }
}

pub struct Instance<'a> {
    pub class: ClassRef<'a>,
    /// Fields set by an explicit `new` call; `None` for injected instances,
    /// whose fields come from the constructor's parameter types.
    pub fields: Option<HashMap<String, Value<'a>>>,
    /// Built by the container in a module the graph reads (an entry point,
    /// a provider the graph answered with): its injected dependencies may
    /// come from the graph. An instance the declared type of a field or a
    /// parameter gives (the old rule) was not seen being built there: its
    /// dependencies keep their declared types at every level.
    pub container: bool,
}

#[derive(Clone, Copy)]
pub enum FuncKind<'a> {
    Function(&'a Function<'a>),
    Arrow(&'a ArrowFunctionExpression<'a>),
}

pub struct Func<'a> {
    pub file: FileId,
    pub kind: FuncKind<'a>,
    pub this: Value<'a>,
    /// For a closure, the call sites that led to where it was written; a
    /// named function or method gets the call sites of its caller instead.
    pub lexical_via: Option<Rc<Vec<Loc>>>,
    /// The declared name, for configured transaction wrappers.
    pub name: Option<String>,
    /// For a method, the class that declares it (what `super` refers to).
    pub home: Option<ClassRef<'a>>,
    /// Leading arguments fixed by `.bind`.
    pub bound: Vec<Value<'a>>,
    /// Lexical locals captured from enclosing frames of `file` when the
    /// closure was created, so callbacks that outlive their defining frame
    /// keep their captured handles, services and names (#66).
    pub env: Option<Rc<HashMap<oxc_semantic::SymbolId, Value<'a>>>>,
    /// Whether `.bind(...)` already fixed `this` on a non-arrow function.
    pub this_bound: bool,
}

impl Func<'_> {
    pub fn key(&self) -> usize {
        match self.kind {
            FuncKind::Function(f) => std::ptr::from_ref(f) as usize,
            FuncKind::Arrow(f) => std::ptr::from_ref(f) as usize,
        }
    }
}

pub struct Sql<'a> {
    pub text: String,
    pub params: Vec<Value<'a>>,
    /// Built from other fragments at run time: the text is not the
    /// statement that runs.
    pub dynamic: bool,
}

impl<'a> Value<'a> {
    pub fn as_str(&self) -> Option<&str> {
        match self {
            Value::Str(s) => Some(s),
            _ => None,
        }
    }

    /// Whether two values are known to be the same, for merging the return
    /// values of different paths.
    pub fn same(&self, other: &Value<'a>) -> bool {
        match (self, other) {
            (Value::Undefined, Value::Undefined)
            | (Value::Null, Value::Null)
            | (Value::Missing, Value::Missing) => true,
            (Value::Bool(a), Value::Bool(b)) => a == b,
            (Value::Num(a), Value::Num(b)) => a == b,
            (Value::Str(a), Value::Str(b)) => a == b,
            (Value::Name(a), Value::Name(b)) => a == b,
            (Value::Status(a), Value::Status(b))
            | (Value::WriteResult(a), Value::WriteResult(b))
            | (Value::Count(a), Value::Count(b)) => a == b,
            (Value::Cond(a), Value::Cond(b)) => a == b,
            (Value::Db(a), Value::Db(b)) => a == b,
            (Value::Row(a), Value::Row(b)) => a.bind == b.bind,
            (Value::Rows { bind: a, .. }, Value::Rows { bind: b, .. }) => a == b,
            (Value::Delegate(h1, m1), Value::Delegate(h2, m2)) => h1 == h2 && m1 == m2,
            (Value::DbDynamic(h1, m1), Value::DbDynamic(h2, m2)) => h1 == h2 && m1 == m2,
            (Value::Enum(a), Value::Enum(b)) => a == b,
            (Value::Class(a), Value::Class(b)) => a.key() == b.key(),
            (Value::Instance(a), Value::Instance(b)) => {
                a.container == b.container
                    && a.class.key() == b.class.key()
                    && match (&a.fields, &b.fields) {
                        (None, None) => true,
                        (Some(fa), Some(fb)) => {
                            fa.len() == fb.len()
                                && fa
                                    .iter()
                                    .all(|(k, va)| fb.get(k).is_some_and(|vb| va.same(vb)))
                        }
                        _ => false,
                    }
            }
            (Value::Func(a), Value::Func(b)) => Rc::ptr_eq(a, b),
            (Value::Object(a), Value::Object(b)) => Rc::ptr_eq(a, b),
            (Value::Namespace, Value::Namespace) => true,
            (Value::DecimalCtor, Value::DecimalCtor) => true,
            (Value::Decimal(a), Value::Decimal(b)) => a.same(b),
            (Value::Number(a), Value::Number(b)) => a == b,
            (Value::Mutable(a), Value::Mutable(b)) => a == b,
            _ => false,
        }
    }
}

/// The canonical name of a value used to select a row, if it has one.
pub(crate) fn name_of(v: &Value<'_>) -> Option<Name> {
    match v {
        Value::Name(n) => Some(n.clone()),
        _ => None,
    }
}
