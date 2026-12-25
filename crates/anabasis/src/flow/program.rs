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
    /// One of these words, any of them.
    OneOf(Vec<String>),
    /// True or false, either of them.
    Maybe,
    /// What a wait gives. Others may get in while it lasts.
    Wait(Box<Wait>),
    /// Nothing is in the middle.
    Quiet,
    /// Some run is waiting inside this function.
    Running(FunctionId),
}

#[derive(Debug, Clone)]
pub struct Wait {
    pub kind: WaitKind,
    /// What it waits for, in the words of the file.
    pub what: String,
    pub at: At,
}

#[derive(Debug, Clone)]
pub enum WaitKind {
    /// The write is saved, or time passes, or someone does something.
    Turn,
    Until(Value),
    /// A provider that only answers, with one of these.
    Answers(Vec<String>),
    /// A provider that does something on its side.
    Provider(FunctionId),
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
    /// Calls a function, or waits, for what happens there.
    Do(Value),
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

impl Value {
    /// Whether it gives a word and changes nothing.
    pub fn only_answers(&self) -> bool {
        match self {
            Value::OneOf(_) => true,
            Value::Wait(w) => matches!(w.kind, WaitKind::Answers(_)),
            _ => false,
        }
    }

    /// Whether a `maybe` inside makes it two paths.
    pub fn is_choice(&self) -> bool {
        match self {
            Value::Maybe => true,
            Value::Not(a) => a.is_choice(),
            Value::Binary(Op::And | Op::Or, a, b) => a.is_choice() || b.is_choice(),
            _ => false,
        }
    }
}

/// Every `return refused()` of a list of steps.
pub fn refusals(steps: &[Step], out: &mut Vec<At>) {
    for s in steps {
        match s {
            Step::Refused(at) => out.push(*at),
            Step::If(_, yes, no) => {
                refusals(yes, out);
                refusals(no, out);
            }
            _ => {}
        }
    }
}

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
    /// Whether it swaps a function that some flow uses.
    pub swaps_steps: bool,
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
    /// How many runs may be in the middle at once, when the file says it.
    pub at_once: Option<(i64, At)>,
    pub steps: Vec<Step>,
    pub start: Start,
    /// Where the file says what starts it.
    pub at: At,
}

/// What starts a flow.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Start {
    Request,
    /// Time, which passes by itself.
    Clock,
    /// A provider that calls, or a person.
    Event,
}

/// A path that has to be possible, from its first step to its last.
#[derive(Debug)]
pub struct Scenario {
    pub label: String,
    pub at: At,
    pub steps: Vec<Scene>,
}

#[derive(Debug)]
pub struct Scene {
    pub at: At,
    pub kind: SceneKind,
}

#[derive(Debug)]
pub enum SceneKind {
    /// Flows that begin, in any order, each with its row.
    Calls(Vec<(usize, Option<String>)>),
    /// Some run waits for this provider.
    Called(FunctionId),
    /// The provider answers this.
    Answers(FunctionId, String),
    /// The path goes on when this is true, and time may pass until then.
    Until(Value),
    /// Whatever the order of events that got here, this value is as expected.
    Expect { value: Value, is: Value },
}

/// What stands for a provider in a test: a file of `providers/`, or a program
/// with a mode for each answer.
#[derive(Debug)]
pub struct StandIn {
    pub at: At,
    pub name: String,
    pub words: Vec<String>,
    pub has_modes: bool,
}

/// The process may die while a flow waits.
#[derive(Debug)]
pub struct Crashes {
    pub at: At,
    pub times: i64,
    /// Whether it also dies while a provider is asked.
    pub during_provider: Value,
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
    pub crashes: Option<Crashes>,
    pub scenarios: Vec<Scenario>,
    pub stand_ins: Vec<StandIn>,
    /// Files that have to exist beside this one.
    pub files: Vec<(At, String)>,
    /// The names of the locals, by id.
    pub locals: Vec<String>,
    /// Whether each local is a parameter.
    pub is_param: Vec<bool>,
    /// Each `running(f)`, which needs a wait inside `f`.
    pub running: Vec<(FunctionId, At)>,
    /// What is probably a mistake, though the file has a meaning.
    pub warnings: Vec<(At, String)>,
}

/// What a piece of the program is made of, before what it calls is in its place.
#[derive(Debug, Default)]
pub struct Uses {
    /// Each call and each constant, as many times as it is written.
    pub functions: Vec<FunctionId>,
    pub constants: Vec<ConstId>,
    /// Whether it reads or changes a field.
    pub state: bool,
    pub parts: usize,
}

impl Uses {
    pub fn value(&mut self, v: &Value) {
        self.parts += 1;
        match v {
            Value::Lit(_) | Value::Defect(_) | Value::Local(_) | Value::OneOf(_) | Value::Maybe => {
            }
            Value::Quiet | Value::Running(_) => self.state = true,
            Value::Wait(w) => match &w.kind {
                WaitKind::Until(v) => self.value(v),
                WaitKind::Provider(f) => self.functions.push(*f),
                WaitKind::Turn | WaitKind::Answers(_) => {}
            },
            Value::Const(c) => self.constants.push(*c),
            Value::Field(_, _, row) => {
                self.state = true;
                row.iter().for_each(|r| self.value(r));
            }
            Value::Not(a) | Value::Minus(a) | Value::Rows(_, _, _, a) => self.value(a),
            Value::Choose(a, b, c) => [a, b, c].into_iter().for_each(|v| self.value(v)),
            Value::Binary(_, a, b) => [a, b].into_iter().for_each(|v| self.value(v)),
            Value::Among(a, items) => {
                self.value(a);
                items.iter().for_each(|i| self.value(i));
            }
            Value::Call(f, args) => {
                self.functions.push(*f);
                args.iter().for_each(|a| self.value(a));
            }
        }
    }

    pub fn steps(&mut self, steps: &[Step]) {
        for s in steps {
            self.parts += 1;
            match s {
                Step::If(cond, yes, no) => {
                    self.value(cond);
                    self.steps(yes);
                    self.steps(no);
                }
                Step::Local(_, _, value) => self.value(value),
                Step::Field { row, value, .. } => {
                    self.state = true;
                    row.iter().for_each(|r| self.value(r));
                    self.value(value);
                }
                Step::Do(value) => self.value(value),
                Step::Return(value) => value.iter().for_each(|v| self.value(v)),
                Step::Refused(_) => {}
            }
        }
    }

    pub fn code(&mut self, code: &Code) {
        match code {
            Code::Value(v) => self.value(v),
            Code::Steps(steps) => self.steps(steps),
        }
    }
}
