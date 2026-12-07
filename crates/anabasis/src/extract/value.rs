//! Symbolic values: what the interpreter knows about an expression without
//! running it.

use std::collections::{BTreeSet, HashMap};
use std::rc::Rc;

use oxc_ast::ast::{ArrowFunctionExpression, Class, Function};

use super::ops::{BindId, ICond, IRow, Name, Site};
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
    /// The row a read or create returned (or a loop element).
    Row(Rc<RowVal<'a>>),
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
    /// Some defined non-nullish scalar value (e.g. a created row's `@id`
    /// column): never `undefined` or `null`, and never equal to any other
    /// value.
    DefinedScalar,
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
    /// A bounded decision tree of statically-known non-opaque objects (from
    /// conditional spreads such as `...(cond ? { status: S } : {})` or
    /// `...(cond && { status: S })`, #100).
    CondObj(Rc<CondObj<'a>>),
    /// A bounded decision tree of string literal tags returned by a pure
    /// classifier helper (e.g. `if (a) return 'DISCARD'; if (b) return 'APPLY'; ...`).
    CondStr(Rc<CondStr>),
    /// A provably truthy non-nullish scalar (e.g. `Decimal`) guarded by `cond`,
    /// falling back to `Null`/`Undefined` when `cond` does not hold (e.g.
    /// `parsed.greaterThan(0) ? parsed : null`).
    Guarded {
        cond: ICond,
        value: Rc<Value<'a>>,
        fallback: Rc<Value<'a>>,
        /// Name proven to hold a JS primitive when `cond` holds.
        prim: Option<Name>,
    },
    /// An argument (or value derived from an argument) of a `void`-started
    /// method currently being summarized (#131). Represents plain data from
    /// the caller while tracking values that could choose a callee or
    /// constructor inside the detached summary run.
    SummaryArg,
}

/// One leaf of a conditional object value (#100).
#[derive(Clone)]
pub enum CondLeaf<'a> {
    /// A statically-known non-opaque object literal.
    Obj(Rc<Obj<'a>>),
    /// `null`: spreads as empty `{}`, passes directly as `Value::Null`.
    Null,
    /// `undefined`: spreads as empty `{}`, passes directly as `Value::Undefined`.
    Undefined,
    /// A falsy primitive (`false`, or the falsy arm of `cond && obj`): spreads as
    /// empty `{}`, passes directly as `Unknown`.
    Falsy,
}

/// A bounded decision tree of statically-known object values (#100).
#[derive(Clone)]
pub enum CondObj<'a> {
    Leaf(CondLeaf<'a>),
    Branch {
        cond: ICond,
        site: Site,
        then: Rc<CondObj<'a>>,
        otherwise: Rc<CondObj<'a>>,
    },
}

/// A bounded decision tree of string literal tags (from pure classifier helpers
/// and ternary string expressions).
#[derive(Clone, Debug)]
pub enum CondStr {
    Leaf(String),
    Branch {
        cond: ICond,
        then: Rc<CondStr>,
        otherwise: Rc<CondStr>,
    },
}

impl CondStr {
    pub fn leaves(&self) -> usize {
        match self {
            CondStr::Leaf(_) => 1,
            CondStr::Branch {
                then, otherwise, ..
            } => then.leaves() + otherwise.leaves(),
        }
    }

    pub fn from_value(v: &Value<'_>) -> Option<Rc<CondStr>> {
        match v {
            Value::Str(s) => Some(Rc::new(CondStr::Leaf(s.clone()))),
            Value::CondStr(c) => Some(c.clone()),
            _ => None,
        }
    }

    /// Combines two string decision trees under `cond`, collapsing identical
    /// leaves and capping total leaves at `max_leaves`.
    pub fn branch(
        cond: ICond,
        then: Rc<CondStr>,
        otherwise: Rc<CondStr>,
        max_leaves: usize,
    ) -> Option<Rc<CondStr>> {
        if let (CondStr::Leaf(a), CondStr::Leaf(b)) = (then.as_ref(), otherwise.as_ref())
            && a == b
        {
            return Some(then);
        }
        if then.leaves() + otherwise.leaves() > max_leaves {
            return None;
        }
        Some(Rc::new(CondStr::Branch {
            cond,
            then,
            otherwise,
        }))
    }
}

/// Maximum number of leaves kept for conditional object spreads before
/// collapsing soundly to an opaque object (#100).
pub const MAX_COND_LEAVES: usize = 8;

impl<'a> CondObj<'a> {
    pub fn leaf_count(&self) -> usize {
        match self {
            CondObj::Leaf(_) => 1,
            CondObj::Branch {
                then, otherwise, ..
            } => then.leaf_count() + otherwise.leaf_count(),
        }
    }

    pub fn has_obj(&self) -> bool {
        match self {
            CondObj::Leaf(CondLeaf::Obj(_)) => true,
            CondObj::Leaf(_) => false,
            CondObj::Branch {
                then, otherwise, ..
            } => then.has_obj() || otherwise.has_obj(),
        }
    }

    pub fn all_objs_present(&self) -> bool {
        match self {
            CondObj::Leaf(CondLeaf::Obj(_)) => true,
            CondObj::Leaf(_) => false,
            CondObj::Branch {
                then, otherwise, ..
            } => then.all_objs_present() && otherwise.all_objs_present(),
        }
    }

    pub fn has_falsy(&self) -> bool {
        match self {
            CondObj::Leaf(CondLeaf::Falsy) => true,
            CondObj::Leaf(_) => false,
            CondObj::Branch {
                then, otherwise, ..
            } => then.has_falsy() || otherwise.has_falsy(),
        }
    }

    pub fn visit_leaves(&self, f: &mut impl FnMut(&CondLeaf<'a>)) {
        match self {
            CondObj::Leaf(leaf) => f(leaf),
            CondObj::Branch {
                then, otherwise, ..
            } => {
                then.visit_leaves(f);
                otherwise.visit_leaves(f);
            }
        }
    }

    pub fn map_leaves(&self, f: &mut impl FnMut(&CondLeaf<'a>) -> CondLeaf<'a>) -> CondObj<'a> {
        match self {
            CondObj::Leaf(leaf) => CondObj::Leaf(f(leaf)),
            CondObj::Branch {
                cond,
                site,
                then,
                otherwise,
            } => CondObj::Branch {
                cond: cond.clone(),
                site: site.clone(),
                then: Rc::new(then.map_leaves(f)),
                otherwise: Rc::new(otherwise.map_leaves(f)),
            },
        }
    }

    /// Converts a clean non-opaque object, conditional object, nullish value,
    /// or `false` into a `CondObj` suitable for spreading.
    pub fn as_spread_value(v: &Value<'a>) -> Option<Rc<CondObj<'a>>> {
        match v {
            Value::Object(o) if !o.opaque => Some(Rc::new(CondObj::Leaf(CondLeaf::Obj(o.clone())))),
            Value::CondObj(c) => Some(c.clone()),
            Value::Null => Some(Rc::new(CondObj::Leaf(CondLeaf::Null))),
            Value::Undefined => Some(Rc::new(CondObj::Leaf(CondLeaf::Undefined))),
            Value::Bool(false) => Some(Rc::new(CondObj::Leaf(CondLeaf::Falsy))),
            _ => None,
        }
    }

    /// Spreads `ext` onto every `Obj` leaf of `self`, respecting `max_leaves`.
    pub fn spread_onto(&self, ext: &CondObj<'a>, max_leaves: usize) -> Option<CondObj<'a>> {
        if self.leaf_count().saturating_mul(ext.leaf_count()) > max_leaves {
            return None;
        }
        fn apply<'a>(base: &CondObj<'a>, ext: &CondObj<'a>) -> CondObj<'a> {
            match base {
                CondObj::Leaf(CondLeaf::Obj(base_obj)) => ext.map_leaves(&mut |leaf| match leaf {
                    CondLeaf::Obj(ext_obj) => {
                        let mut props = base_obj.props.clone();
                        props.extend(ext_obj.props.iter().cloned());
                        CondLeaf::Obj(Rc::new(Obj {
                            props,
                            opaque: false,
                            absent: Vec::new(),
                        }))
                    }
                    CondLeaf::Null | CondLeaf::Undefined | CondLeaf::Falsy => {
                        CondLeaf::Obj(base_obj.clone())
                    }
                }),
                CondObj::Leaf(other) => CondObj::Leaf(other.clone()),
                CondObj::Branch {
                    cond,
                    site,
                    then,
                    otherwise,
                } => CondObj::Branch {
                    cond: cond.clone(),
                    site: site.clone(),
                    then: Rc::new(apply(then, ext)),
                    otherwise: Rc::new(apply(otherwise, ext)),
                },
            }
        }
        Some(apply(self, ext))
    }

    /// Replaces `Nullish` leaves with `fallback` (for `condObj ?? fallback`).
    pub fn replace_nullish(
        &self,
        fallback: &CondObj<'a>,
        max_leaves: usize,
    ) -> Option<CondObj<'a>> {
        let mut nullish_count = 0usize;
        self.visit_leaves(&mut |l| {
            if matches!(l, CondLeaf::Null | CondLeaf::Undefined) {
                nullish_count += 1;
            }
        });
        let total = self
            .leaf_count()
            .saturating_sub(nullish_count)
            .saturating_add(nullish_count.saturating_mul(fallback.leaf_count()));
        if total > max_leaves {
            return None;
        }
        fn apply<'a>(node: &CondObj<'a>, fallback: &CondObj<'a>) -> CondObj<'a> {
            match node {
                CondObj::Leaf(CondLeaf::Null | CondLeaf::Undefined) => fallback.clone(),
                CondObj::Leaf(other) => CondObj::Leaf(other.clone()),
                CondObj::Branch {
                    cond,
                    site,
                    then,
                    otherwise,
                } => CondObj::Branch {
                    cond: cond.clone(),
                    site: site.clone(),
                    then: Rc::new(apply(then, fallback)),
                    otherwise: Rc::new(apply(otherwise, fallback)),
                },
            }
        }
        Some(apply(self, fallback))
    }

    /// Value of a leaf when used directly (not spread into an object literal).
    pub fn leaf_to_value(leaf: &CondLeaf<'a>) -> Value<'a> {
        match leaf {
            CondLeaf::Obj(o) => Value::Object(o.clone()),
            CondLeaf::Null => Value::Null,
            CondLeaf::Undefined => Value::Undefined,
            CondLeaf::Falsy => Value::Unknown,
        }
    }
}

/// Replaces any `ICond::Elapsed` inside `cond` with `ICond::Opaque`, since a
/// conditional object may be stored and consumed after later statements advance
/// the abstract clock (#100).
pub fn strip_elapsed(cond: ICond) -> ICond {
    match cond {
        ICond::Elapsed { .. } => ICond::Opaque,
        ICond::Not(c) => ICond::Not(Box::new(strip_elapsed(*c))),
        ICond::And(cs) => ICond::And(cs.into_iter().map(strip_elapsed).collect()),
        ICond::Or(cs) => ICond::Or(cs.into_iter().map(strip_elapsed).collect()),
        other => other,
    }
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

pub struct RowVal<'a> {
    pub bind: BindId,
    pub entity: usize,
    pub row: IRow,
    pub has_status: bool,
    /// The tracked numeric fields the row carries.
    pub nums: Rc<BTreeSet<String>>,
    /// `ProcessDbState::written_epoch` when this row was read.
    pub written_epoch: u64,
    /// For a row returned by `create`, the scalar fields written into it
    /// (plus enum defaults), when no `select` clause narrowed the result.
    pub created_fields: Option<Rc<Obj<'a>>>,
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
        fn inner<'a>(
            a: &Value<'a>,
            b: &Value<'a>,
            seen: &mut std::collections::HashSet<(usize, usize)>,
        ) -> bool {
            match (a, b) {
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
                    if Rc::ptr_eq(a, b) {
                        return true;
                    }
                    if a.container != b.container || a.class.key() != b.class.key() {
                        return false;
                    }
                    let pair = (Rc::as_ptr(a) as usize, Rc::as_ptr(b) as usize);
                    if !seen.insert(pair) {
                        return true;
                    }
                    match (&a.fields, &b.fields) {
                        (None, None) => true,
                        (Some(fa), Some(fb)) => {
                            fa.len() == fb.len()
                                && fa
                                    .iter()
                                    .all(|(k, va)| fb.get(k).is_some_and(|vb| inner(va, vb, seen)))
                        }
                        _ => false,
                    }
                }
                (Value::Func(a), Value::Func(b)) => Rc::ptr_eq(a, b),
                (Value::Object(a), Value::Object(b)) => Rc::ptr_eq(a, b),
                (Value::CondObj(a), Value::CondObj(b)) => Rc::ptr_eq(a, b),
                (Value::CondStr(a), Value::CondStr(b)) => Rc::ptr_eq(a, b),
                (
                    Value::Guarded {
                        cond: ca,
                        value: va,
                        fallback: fa,
                        prim: pa,
                    },
                    Value::Guarded {
                        cond: cb,
                        value: vb,
                        fallback: fb,
                        prim: pb,
                    },
                ) => ca == cb && pa == pb && inner(va, vb, seen) && inner(fa, fb, seen),
                (Value::Array(a), Value::Array(b)) => Rc::ptr_eq(a, b),
                (Value::Reaching(a), Value::Reaching(b)) => Rc::ptr_eq(a, b),
                (Value::OneOf(a), Value::OneOf(b)) => Rc::ptr_eq(a, b),
                (Value::Namespace, Value::Namespace) => true,
                (Value::DecimalCtor, Value::DecimalCtor) => true,
                (Value::Decimal(a), Value::Decimal(b)) => Rc::ptr_eq(a, b) || inner(a, b, seen),
                (Value::Number(a), Value::Number(b)) => a == b,
                (Value::Mutable(a), Value::Mutable(b)) => a == b,
                _ => false,
            }
        }
        // `HashSet::new()` allocates nothing until two distinct `Rc<Instance>`s are compared.
        inner(self, other, &mut std::collections::HashSet::new())
    }
}

/// The canonical name of a value used to select a row, if it has one.
pub(crate) fn name_of(v: &Value<'_>) -> Option<Name> {
    match v {
        Value::Name(n) => Some(n.clone()),
        _ => None,
    }
}
