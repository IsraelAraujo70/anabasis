//! Walks a flow and gives what it does as one step of the model: a tree of
//! conditions whose leaves say what each field becomes.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::rc::Rc;

use super::ast::{At, Op, Read, SetOp, refuse};
use super::program::{
    Code, EntityId, Flow, Lit, LocalId, MutantId, Over, Program, Step, Swappable, Value, Version,
};

/// A field of an entity, which is a variable of the model.
pub type Var = (EntityId, usize);

/// Paths that one flow may have. Each `if` that is not only a change of values
/// doubles them, so a file could ask for more than any machine holds.
const MAX_PATHS: usize = 20_000;

/// A term in [`Terms`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Id(pub usize);

/// Every term once. A value that was changed many times is built from its last
/// value more than once at each change, so as text it would double each time.
#[derive(Debug, Default)]
pub struct Terms {
    /// What a term is made of comes before it.
    all: Vec<Term>,
    ids: HashMap<Term, Id>,
}

impl Terms {
    pub fn get(&self, id: Id) -> &Term {
        &self.all[id.0]
    }

    fn add(&mut self, term: Term) -> Id {
        if let Some(id) = self.ids.get(&term) {
            return *id;
        }
        let id = Id(self.all.len());
        self.all.push(term.clone());
        self.ids.insert(term, id);
        id
    }
}

/// A value of the model, in terms of the state before the step.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum Term {
    Lit(Lit),
    /// The row that the flow is about.
    Key,
    /// The row of the `some`, `every` or `filter` at this depth.
    Each(usize),
    On(MutantId),
    /// A field after these writes, at a row when the entity has them.
    Read(Var, Vec<(Option<Id>, Id)>, Option<Id>),
    Not(Id),
    Minus(Id),
    If(Id, Id, Id),
    Binary(Op, Id, Id),
    Among(Id, Vec<Id>),
    Rows(Over, EntityId, usize, Id),
}

#[derive(Debug, Clone)]
pub struct Write {
    pub row: Option<Id>,
    pub value: Id,
    /// Where the file says it.
    pub at: Vec<At>,
}

pub type Writes = Vec<(Var, Vec<Write>)>;

#[derive(Debug)]
pub enum Tree {
    /// This path is not a step: nothing changes.
    Off,
    Leaf(Writes),
    If(Id, Box<Tree>, Box<Tree>),
}

#[derive(Clone, Default)]
struct Env {
    writes: Writes,
    locals: HashMap<LocalId, Id>,
    /// Conditions already decided in this path.
    facts: HashMap<Id, bool>,
}

type Next<'a> = Rc<dyn Fn(Env) -> Read<Tree> + 'a>;
type Give<'a> = Rc<dyn Fn(Env, Option<Id>) -> Read<Tree> + 'a>;

#[derive(Clone, Copy)]
struct Walker<'a> {
    program: &'a Program,
    terms: &'a RefCell<Terms>,
    paths: &'a Cell<usize>,
}

fn write(mut env: Env, var: Var, write: Write) -> Env {
    match env.writes.iter_mut().find(|(v, _)| *v == var) {
        Some((_, all)) => {
            all.retain(|w| w.row != write.row);
            all.push(write);
        }
        None => env.writes.push((var, vec![write])),
    }
    env
}

pub fn walk(program: &Program, flow: &Flow, terms: &RefCell<Terms>) -> Read<Tree> {
    let paths = Cell::new(0);
    let walker = Walker {
        program,
        terms,
        paths: &paths,
    };
    let mut env = Env::default();
    if let Some(row) = flow.row {
        env.locals.insert(row, walker.new(Term::Key));
    }
    let end = move |env: Env| {
        walker.path_ends(flow.at)?;
        Ok(if env.writes.is_empty() {
            Tree::Off
        } else {
            Tree::Leaf(env.writes)
        })
    };
    walker.steps(&flow.steps, env, Rc::new(end), Rc::new(move |e, _| end(e)))
}

/// A value outside a flow: a rule, or how a field starts.
pub fn value(program: &Program, value: &Value, terms: &RefCell<Terms>) -> Id {
    let walker = Walker {
        program,
        terms,
        paths: &Cell::new(0),
    };
    walker.eval(value, &Env::default(), 0)
}

impl<'a> Walker<'a> {
    fn path_ends(self, at: At) -> Read<()> {
        self.paths.set(self.paths.get() + 1);
        if self.paths.get() <= MAX_PATHS {
            return Ok(());
        }
        refuse(
            at,
            format!(
                "this flow has more than {MAX_PATHS} paths. Each `if` with a `return` or a call \
                 inside doubles them: split the flow, or return earlier"
            ),
        )
    }

    fn new(self, term: Term) -> Id {
        self.terms.borrow_mut().add(term)
    }

    fn bool(self, b: bool) -> Id {
        self.new(Term::Lit(Lit::Bool(b)))
    }

    fn lit_of(self, id: Id) -> Option<Lit> {
        match self.terms.borrow().get(id) {
            Term::Lit(l) => Some(l.clone()),
            _ => None,
        }
    }

    fn bool_of(self, id: Id) -> Option<bool> {
        match self.lit_of(id) {
            Some(Lit::Bool(b)) => Some(b),
            _ => None,
        }
    }

    fn read(self, env: &Env, var: Var, row: Option<Id>) -> Id {
        let writes = env.writes.iter().find(|(v, _)| *v == var);
        let writes = writes.map(|(_, w)| w.as_slice()).unwrap_or_default();
        if let [only] = writes
            && only.row == row
        {
            return only.value;
        }
        let writes = writes.iter().map(|w| (w.row, w.value)).collect();
        self.new(Term::Read(var, writes, row))
    }

    fn steps(self, list: &'a [Step], env: Env, next: Next<'a>, ret: Give<'a>) -> Read<Tree> {
        let Some((step, rest)) = list.split_first() else {
            return next(env);
        };
        let after: Next<'a> = {
            let ret = ret.clone();
            Rc::new(move |e| self.steps(rest, e, next.clone(), ret.clone()))
        };
        match step {
            Step::If(cond, yes, no) => {
                if let Some(both) = self.join(cond, yes, no, &env) {
                    return after(both);
                }
                let cond = self.eval(cond, &env, 0);
                self.branch(
                    cond,
                    env,
                    |e| self.steps(yes, e, after.clone(), ret.clone()),
                    |e| self.steps(no, e, after.clone(), ret.clone()),
                )
            }
            Step::Local(..) | Step::Field { .. } => {
                let value = changed_to(step).expect("it changes something");
                self.give(
                    value,
                    env,
                    Rc::new(move |e, v| {
                        after(self.change(step, e, v.expect("the reader checked it")))
                    }),
                )
            }
            Step::Do(f, args) => self.inline(
                &self.program.functions[*f],
                args,
                env,
                Rc::new(move |e, _| after(e)),
            ),
            Step::Return(None) => ret(env, None),
            Step::Return(Some(value)) => self.give(value, env, ret),
            Step::Refused(at) => {
                if env.writes.is_empty() {
                    self.path_ends(*at)?;
                    return Ok(Tree::Off);
                }
                refuse(
                    *at,
                    "`refused()` says that nothing changed, but in this path something already \
                     changed. Refuse before the first change",
                )
            }
        }
    }

    /// A value that may be a call to a function with steps.
    fn give(self, value: &'a Value, env: Env, then: Give<'a>) -> Read<Tree> {
        if let Value::Call(f, args) = value
            && !self.program.functions[*f].is_value()
        {
            return self.inline(&self.program.functions[*f], args, env, then);
        }
        let v = self.eval(value, &env, 0);
        then(env, Some(v))
    }

    fn inline(
        self,
        function: &'a Swappable<Version>,
        args: &'a [Value],
        env: Env,
        then: Give<'a>,
    ) -> Read<Tree> {
        let args: Vec<_> = args.iter().map(|a| self.eval(a, &env, 0)).collect();
        self.versions(function, &function.swaps, &args, env, then)
    }

    fn versions(
        self,
        function: &'a Swappable<Version>,
        swaps: &'a [(MutantId, Version)],
        args: &[Id],
        env: Env,
        then: Give<'a>,
    ) -> Read<Tree> {
        let run = |version: &'a Version, mut env: Env| {
            for (p, a) in version.params.iter().zip(args) {
                env.locals.insert(*p, a.clone());
            }
            match &version.code {
                Code::Value(v) => {
                    let v = self.eval(v, &env, 0);
                    then(env, Some(v))
                }
                Code::Steps(steps) => {
                    let end = then.clone();
                    self.steps(steps, env, Rc::new(move |e| end(e, None)), then.clone())
                }
            }
        };
        match swaps.split_first() {
            None => run(&function.real, env),
            Some(((mutant, other), more)) => self.branch(
                self.new(Term::On(*mutant)),
                env,
                |e| run(other, e),
                |e| self.versions(function, more, args, e, then.clone()),
            ),
        }
    }

    fn change(self, step: &Step, mut env: Env, value: Id) -> Env {
        let with = |now: Id, op: SetOp| match op {
            SetOp::To => value.clone(),
            SetOp::Add => self.new(Term::Binary(Op::Plus, now, value.clone())),
            SetOp::Take => self.new(Term::Binary(Op::Minus, now, value.clone())),
        };
        match step {
            Step::Local(id, op, _) => {
                let new = match op {
                    SetOp::To => value.clone(),
                    _ => with(env.locals[id].clone(), *op),
                };
                env.locals.insert(*id, new);
                env
            }
            Step::Field {
                entity,
                field,
                row,
                op,
                at,
                ..
            } => {
                let var = (*entity, *field);
                let row = row.as_ref().map(|r| self.eval(r, &env, 0));
                let value = with(self.read(&env, var, row.clone()), *op);
                let at = vec![*at];
                write(env, var, Write { row, value, at })
            }
            _ => unreachable!("only what changes something"),
        }
    }

    /// An `if` that only changes values is one value for each place, not two
    /// paths, so that the step stays small.
    fn join(self, cond: &Value, yes: &[Step], no: &[Step], env: &Env) -> Option<Env> {
        if !self.only_changes(yes) || !self.only_changes(no) {
            return None;
        }
        let cond = self.eval(cond, env, 0);
        if let Some(known) = self.bool_of(cond).or_else(|| env.facts.get(&cond).copied()) {
            return self.run(if known { yes } else { no }, env.clone());
        }
        let a = self.run(yes, env.clone())?;
        let b = self.run(no, env.clone())?;
        let pick = |x: Id, y: Id| {
            if x == y {
                x
            } else {
                self.new(Term::If(cond.clone(), x, y))
            }
        };
        let mut out = env.clone();
        let mut vars: Vec<Var> = Vec::new();
        for (v, _) in a.writes.iter().chain(&b.writes) {
            if !vars.contains(v) {
                vars.push(*v);
            }
        }
        for var in vars {
            let mut rows: Vec<Option<Id>> = Vec::new();
            let mut at: Vec<At> = Vec::new();
            for (_, writes) in a.writes.iter().chain(&b.writes).filter(|(v, _)| *v == var) {
                for w in writes {
                    if !rows.contains(&w.row) {
                        rows.push(w.row.clone());
                    }
                    at.extend(&w.at);
                }
            }
            at.sort();
            at.dedup();
            // Two rows that may be the same one: the order of the writes matters.
            let named = |r: &Option<Id>| r.is_some_and(|r| self.lit_of(r).is_some());
            if rows.len() > 1 && !rows.iter().all(named) {
                return None;
            }
            for row in rows {
                let value = pick(
                    self.read(&a, var, row.clone()),
                    self.read(&b, var, row.clone()),
                );
                let at = at.clone();
                out = write(out, var, Write { row, value, at });
            }
        }
        for id in env.locals.keys() {
            let value = pick(a.locals[id].clone(), b.locals[id].clone());
            out.locals.insert(*id, value);
        }
        Some(out)
    }

    /// Whether the steps have one path: no return, and no call that has steps.
    fn only_changes(self, steps: &[Step]) -> bool {
        steps.iter().all(|s| match s {
            Step::If(_, yes, no) => self.only_changes(yes) && self.only_changes(no),
            Step::Local(..) | Step::Field { .. } => match changed_to(s) {
                Some(Value::Call(f, _)) => self.program.functions[*f].is_value(),
                _ => true,
            },
            _ => false,
        })
    }

    fn run(self, steps: &[Step], mut env: Env) -> Option<Env> {
        for s in steps {
            env = match s {
                Step::If(cond, yes, no) => self.join(cond, yes, no, &env)?,
                _ => {
                    let value = self.eval(changed_to(s)?, &env, 0);
                    self.change(s, env, value)
                }
            };
        }
        Some(env)
    }

    fn eval(self, value: &Value, env: &Env, depth: usize) -> Id {
        let go = |v: &Value| self.eval(v, env, depth);
        match value {
            Value::Lit(l) => self.new(Term::Lit(l.clone())),
            Value::Defect(m) => self.new(Term::On(*m)),
            Value::Const(c) => {
                let constant = &self.program.constants[*c];
                self.swapped(&constant.swaps, go(&constant.real), go)
            }
            Value::Local(id) => env.locals[id].clone(),
            Value::Field(entity, field, row) => {
                self.read(env, (*entity, *field), row.as_ref().map(|r| go(r)))
            }
            Value::Not(a) => {
                let a = go(a);
                match self.bool_of(a) {
                    Some(b) => self.bool(!b),
                    None => self.new(Term::Not(a)),
                }
            }
            Value::Minus(a) => {
                let a = go(a);
                match self.lit_of(a) {
                    Some(Lit::Number(n)) => self.new(Term::Lit(Lit::Number(-n))),
                    _ => self.new(Term::Minus(a)),
                }
            }
            Value::Choose(c, a, b) => {
                let c = go(c);
                match self.bool_of(c) {
                    Some(true) => go(a),
                    Some(false) => go(b),
                    None => self.new(Term::If(c, go(a), go(b))),
                }
            }
            Value::Binary(op, a, b) => self.binary(*op, go(a), go(b)),
            Value::Among(a, items) => self.new(Term::Among(go(a), items.iter().map(go).collect())),
            Value::Rows(over, entity, row, body) => {
                let mut inner = env.clone();
                inner.locals.insert(*row, self.new(Term::Each(depth)));
                let body = self.eval(body, &inner, depth + 1);
                self.new(Term::Rows(*over, *entity, depth, body))
            }
            Value::Call(f, args) => {
                let args: Vec<_> = args.iter().map(go).collect();
                let version = |v: &Version| {
                    let mut inner = env.clone();
                    inner
                        .locals
                        .extend(v.params.iter().copied().zip(args.clone()));
                    match &v.code {
                        Code::Value(v) => self.eval(v, &inner, depth),
                        Code::Steps(_) => unreachable!("the reader gives it a line of its own"),
                    }
                };
                let function = &self.program.functions[*f];
                self.swapped(&function.swaps, version(&function.real), version)
            }
        }
    }
}

fn changed_to(step: &Step) -> Option<&Value> {
    match step {
        Step::Local(_, _, value) | Step::Field { value, .. } => Some(value),
        _ => None,
    }
}

impl Walker<'_> {
    /// The real value, or what the mutant that is on puts in its place.
    fn swapped<T>(self, swaps: &[(MutantId, T)], real: Id, eval: impl Fn(&T) -> Id) -> Id {
        swaps.iter().rev().fold(real, |real, (mutant, other)| {
            self.new(Term::If(self.new(Term::On(*mutant)), eval(other), real))
        })
    }

    fn branch(
        self,
        cond: Id,
        env: Env,
        yes: impl FnOnce(Env) -> Read<Tree>,
        no: impl FnOnce(Env) -> Read<Tree>,
    ) -> Read<Tree> {
        if let Some(known) = self.bool_of(cond).or_else(|| env.facts.get(&cond).copied()) {
            return if known { yes(env) } else { no(env) };
        }
        let (mut y, mut n) = (env.clone(), env);
        y.facts.insert(cond.clone(), true);
        n.facts.insert(cond.clone(), false);
        let (yes, no) = (yes(y)?, no(n)?);
        if matches!((&yes, &no), (Tree::Off, Tree::Off)) {
            return Ok(Tree::Off);
        }
        Ok(Tree::If(cond, Box::new(yes), Box::new(no)))
    }

    fn binary(self, op: Op, a: Id, b: Id) -> Id {
        let (la, lb) = (self.bool_of(a), self.bool_of(b));
        match op {
            Op::And | Op::Or => {
                // The value that leaves the other side as it is.
                let neutral = op == Op::And;
                if la == Some(neutral) {
                    return b;
                }
                if lb == Some(neutral) || la.is_some() {
                    return a;
                }
                if lb.is_some() {
                    return b;
                }
            }
            Op::Equal | Op::Different => {
                if let (Some(x), Some(y)) = (self.lit_of(a), self.lit_of(b)) {
                    return self.bool((x == y) == (op == Op::Equal));
                }
                if op == Op::Equal && la == Some(true) {
                    return b;
                }
                if op == Op::Equal && lb == Some(true) {
                    return a;
                }
            }
            _ => {}
        }
        self.new(Term::Binary(op, a, b))
    }
}
