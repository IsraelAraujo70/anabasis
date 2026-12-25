//! Walks a flow and gives what it does as one step of the model: a tree of
//! conditions whose leaves say what each field becomes.

use std::collections::HashMap;
use std::rc::Rc;

use super::ast::{At, Op, Read, SetOp, refuse};
use super::program::{
    Code, EntityId, Flow, Lit, LocalId, MutantId, Over, Program, Step, Swappable, Value, Version,
};

/// A field of an entity, which is a variable of the model.
pub type Var = (EntityId, usize);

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
    Read(Var, Vec<Write>, Option<Rc<Term>>),
    Not(Rc<Term>),
    Minus(Rc<Term>),
    If(Rc<Term>, Rc<Term>, Rc<Term>),
    Binary(Op, Rc<Term>, Rc<Term>),
    Among(Rc<Term>, Vec<Rc<Term>>),
    Rows(Over, EntityId, usize, Rc<Term>),
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Write {
    pub row: Option<Rc<Term>>,
    pub value: Rc<Term>,
    /// Where the file says it.
    pub at: Vec<At>,
}

pub type Writes = Vec<(Var, Vec<Write>)>;

#[derive(Debug)]
pub enum Tree {
    /// This path is not a step: nothing changes.
    Off,
    Leaf(Writes),
    If(Rc<Term>, Box<Tree>, Box<Tree>),
}

#[derive(Clone, Default)]
struct Env {
    writes: Writes,
    locals: HashMap<LocalId, Rc<Term>>,
    /// Conditions already decided in this path.
    facts: HashMap<Rc<Term>, bool>,
}

type Next<'a> = Rc<dyn Fn(Env) -> Read<Tree> + 'a>;
type Give<'a> = Rc<dyn Fn(Env, Option<Rc<Term>>) -> Read<Tree> + 'a>;

#[derive(Clone, Copy)]
pub struct Walker<'a> {
    program: &'a Program,
}

fn bool_of(t: &Term) -> Option<bool> {
    match t {
        Term::Lit(Lit::Bool(b)) => Some(*b),
        _ => None,
    }
}

fn lit(l: Lit) -> Rc<Term> {
    Rc::new(Term::Lit(l))
}

fn read(env: &Env, var: Var, row: Option<Rc<Term>>) -> Rc<Term> {
    let writes = env.writes.iter().find(|(v, _)| *v == var);
    let writes = writes.map(|(_, w)| w.as_slice()).unwrap_or_default();
    if let [only] = writes
        && only.row == row
    {
        return only.value.clone();
    }
    Rc::new(Term::Read(var, writes.to_vec(), row))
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

pub fn walk(program: &Program, flow: &Flow) -> Read<Tree> {
    let mut env = Env::default();
    if let Some(row) = flow.row {
        env.locals.insert(row, Rc::new(Term::Key));
    }
    let end = |env: Env| {
        Ok(if env.writes.is_empty() {
            Tree::Off
        } else {
            Tree::Leaf(env.writes)
        })
    };
    Walker { program }.steps(&flow.steps, env, Rc::new(end), Rc::new(move |e, _| end(e)))
}

/// A value outside a flow: a rule, or how a field starts.
pub fn value(program: &Program, value: &Value) -> Rc<Term> {
    Walker { program }.eval(value, &Env::default(), 0)
}

impl<'a> Walker<'a> {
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
                branch(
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
        args: &[Rc<Term>],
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
            Some(((mutant, other), more)) => branch(
                Rc::new(Term::On(*mutant)),
                env,
                |e| run(other, e),
                |e| self.versions(function, more, args, e, then.clone()),
            ),
        }
    }

    fn change(self, step: &Step, mut env: Env, value: Rc<Term>) -> Env {
        let with = |now: Rc<Term>, op: SetOp| match op {
            SetOp::To => value.clone(),
            SetOp::Add => Rc::new(Term::Binary(Op::Plus, now, value.clone())),
            SetOp::Take => Rc::new(Term::Binary(Op::Minus, now, value.clone())),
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
                let value = with(read(&env, var, row.clone()), *op);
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
        if let Some(known) = bool_of(&cond).or_else(|| env.facts.get(&cond).copied()) {
            return self.run(if known { yes } else { no }, env.clone());
        }
        let a = self.run(yes, env.clone())?;
        let b = self.run(no, env.clone())?;
        let pick = |x: Rc<Term>, y: Rc<Term>| {
            if x == y {
                x
            } else {
                Rc::new(Term::If(cond.clone(), x, y))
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
            let mut rows: Vec<Option<Rc<Term>>> = Vec::new();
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
            let named = |r: &Option<Rc<Term>>| matches!(r.as_deref(), Some(Term::Lit(_)));
            if rows.len() > 1 && !rows.iter().all(named) {
                return None;
            }
            for row in rows {
                let value = pick(read(&a, var, row.clone()), read(&b, var, row.clone()));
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

    fn eval(self, value: &Value, env: &Env, depth: usize) -> Rc<Term> {
        let go = |v: &Value| self.eval(v, env, depth);
        match value {
            Value::Lit(l) => lit(l.clone()),
            Value::Defect(m) => Rc::new(Term::On(*m)),
            Value::Const(c) => {
                let constant = &self.program.constants[*c];
                swapped(&constant.swaps, go(&constant.real), go)
            }
            Value::Local(id) => env.locals[id].clone(),
            Value::Field(entity, field, row) => {
                read(env, (*entity, *field), row.as_ref().map(|r| go(r)))
            }
            Value::Not(a) => {
                let a = go(a);
                match bool_of(&a) {
                    Some(b) => lit(Lit::Bool(!b)),
                    None => Rc::new(Term::Not(a)),
                }
            }
            Value::Minus(a) => match &*go(a) {
                Term::Lit(Lit::Number(n)) => lit(Lit::Number(-n)),
                other => Rc::new(Term::Minus(Rc::new(other.clone()))),
            },
            Value::Choose(c, a, b) => {
                let c = go(c);
                match bool_of(&c) {
                    Some(true) => go(a),
                    Some(false) => go(b),
                    None => Rc::new(Term::If(c, go(a), go(b))),
                }
            }
            Value::Binary(op, a, b) => binary(*op, go(a), go(b)),
            Value::Among(a, items) => {
                Rc::new(Term::Among(go(a), items.iter().map(go).collect()))
            }
            Value::Rows(over, entity, row, body) => {
                let mut inner = env.clone();
                inner.locals.insert(*row, Rc::new(Term::Each(depth)));
                let body = self.eval(body, &inner, depth + 1);
                Rc::new(Term::Rows(*over, *entity, depth, body))
            }
            Value::Call(f, args) => {
                let args: Vec<_> = args.iter().map(go).collect();
                let version = |v: &Version| {
                    let mut inner = env.clone();
                    inner.locals.extend(v.params.iter().copied().zip(args.clone()));
                    match &v.code {
                        Code::Value(v) => self.eval(v, &inner, depth),
                        Code::Steps(_) => unreachable!("the reader gives it a line of its own"),
                    }
                };
                let function = &self.program.functions[*f];
                swapped(&function.swaps, version(&function.real), version)
            }
        }
    }
}

/// The real value, or what the mutant that is on puts in its place.
fn swapped<T>(
    swaps: &[(MutantId, T)],
    real: Rc<Term>,
    eval: impl Fn(&T) -> Rc<Term>,
) -> Rc<Term> {
    swaps.iter().rev().fold(real, |real, (mutant, other)| {
        Rc::new(Term::If(Rc::new(Term::On(*mutant)), eval(other), real))
    })
}

fn changed_to(step: &Step) -> Option<&Value> {
    match step {
        Step::Local(_, _, value) | Step::Field { value, .. } => Some(value),
        _ => None,
    }
}

fn branch(
    cond: Rc<Term>,
    env: Env,
    yes: impl FnOnce(Env) -> Read<Tree>,
    no: impl FnOnce(Env) -> Read<Tree>,
) -> Read<Tree> {
    if let Some(known) = bool_of(&cond).or_else(|| env.facts.get(&cond).copied()) {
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

fn binary(op: Op, a: Rc<Term>, b: Rc<Term>) -> Rc<Term> {
    let (la, lb) = (bool_of(&a), bool_of(&b));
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
            if let (Term::Lit(x), Term::Lit(y)) = (&*a, &*b) {
                return lit(Lit::Bool((x == y) == (op == Op::Equal)));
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
    Rc::new(Term::Binary(op, a, b))
}
