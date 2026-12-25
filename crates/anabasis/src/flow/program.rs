//! A flow file whose names and types were checked (`resolve.rs`). What is here
//! has a meaning in the model, so the later stages have nothing to refuse
//! except what depends on the path taken.

use super::ast::{At, Op, SetOp};

pub type EntityId = usize;
pub type LocalId = usize;
pub type FunctionId = usize;
pub type ConstId = usize;
pub type MutantId = usize;

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum Lit {
    Number(i64),
    Bool(bool),
    Text(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Type {
    Number,
    Bool,
    Text(Words),
    Row(EntityId),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Words {
    Any,
    These(Vec<String>),
}

#[derive(Debug)]
pub struct Entity {
    /// The name of its constant, which the model keeps.
    pub name: String,
    /// The ids of a `many`; `None` for a `one`.
    pub rows: Option<Vec<String>>,
    pub fields: Vec<Field>,
}

#[derive(Debug)]
pub struct Field {
    pub name: String,
    pub ty: Type,
    pub start: Value,
}

#[derive(Debug, Clone)]
pub enum Value {
    Lit(Lit),
    /// Whether this mutant is on.
    Defect(MutantId),
    Const(ConstId),
    Local(LocalId),
    /// A field of a `one`, or of the row that the value gives.
    Field(EntityId, usize, Option<Box<Value>>),
    Not(Box<Value>),
    Minus(Box<Value>),
    Choose(Box<Value>, Box<Value>, Box<Value>),
    Binary(Op, Box<Value>, Box<Value>),
    Among(Box<Value>, Vec<Value>),
    Rows(Over, EntityId, LocalId, Box<Value>),
    Call(FunctionId, Vec<Value>),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Over {
    Some,
    Every,
    Count,
}

#[derive(Debug, Clone)]
pub enum Step {
    If(Value, Vec<Step>, Vec<Step>),
    /// A new local, or a new value for one.
    Local(LocalId, SetOp, Value),
    Field {
        entity: EntityId,
        field: usize,
        row: Option<Value>,
        op: SetOp,
        value: Value,
        at: At,
    },
    /// Calls a function for what it changes.
    Do(FunctionId, Vec<Value>),
    Return(Option<Value>),
    Refused(At),
}

#[derive(Debug, Clone)]
pub struct Version {
    pub params: Vec<LocalId>,
    pub code: Code,
}

#[derive(Debug, Clone)]
pub enum Code {
    /// One expression that only gives a value.
    Value(Value),
    Steps(Vec<Step>),
}

/// A function or a constant, and what each mutant puts in its place.
#[derive(Debug, Clone)]
pub struct Swappable<T> {
    pub real: T,
    pub swaps: Vec<(MutantId, T)>,
}

pub type Function = Swappable<Version>;

impl Function {
    /// Whether it only gives a value. No mutant puts steps in the place of one.
    pub fn is_value(&self) -> bool {
        matches!(self.real.code, Code::Value(_))
    }
}

#[derive(Debug)]
pub struct Mutant {
    pub label: String,
    /// The rules it breaks, each in a check of its own.
    pub breaks: Vec<usize>,
    pub at: At,
}

#[derive(Debug)]
pub struct Flow {
    pub label: String,
    /// The `many` it is about.
    pub each: Option<EntityId>,
    pub times: Option<i64>,
    /// The local with the row it is about.
    pub row: Option<LocalId>,
    pub steps: Vec<Step>,
    /// The request that starts it.
    pub at: At,
}

#[derive(Debug)]
pub struct Never {
    pub label: String,
    pub is: Value,
    pub at: At,
}

#[derive(Debug)]
pub struct Program {
    pub entities: Vec<Entity>,
    pub constants: Vec<Swappable<Value>>,
    pub functions: Vec<Function>,
    pub mutants: Vec<Mutant>,
    pub flows: Vec<Flow>,
    pub nevers: Vec<Never>,
}
