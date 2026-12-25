//! Walks a flow from one wait to the next. What is between two of them is one
//! step of the model: a tree of conditions and choices whose leaves say what
//! each field becomes and where the flow waits next.

use std::cell::{Cell, RefCell};
use std::collections::{BTreeSet, HashMap};
use std::rc::Rc;

use super::ast::{At, Op, Read, SetOp, refuse};
use super::program::{
    Code, Consumer, EntityId, Flow, FunctionId, Lit, LocalId, MutantId, Over, Program, Step,
    Swappable, TopicId, Value, Version, Wait, WaitKind,
};

/// A variable of the model.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Var {
    /// A field of an entity.
    Field(EntityId, usize),
    /// How many messages of a topic wait, for each try.
    Queue(TopicId),
}

/// Where in a variable: a row, or a row and a try of a topic.
pub type Path = Vec<Id>;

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

    pub fn has(&self, term: &Term) -> bool {
        self.ids.contains_key(term)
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
    /// Whether the data are those of this mutant. A check of its data without
    /// its defect has this one on and not the other.
    Data(MutantId),
    /// A field after these writes, at a row when the entity has them.
    Read(Var, Vec<(Path, Id)>, Path),
    Not(Id),
    Minus(Id),
    If(Id, Id, Id),
    Binary(Op, Id, Id),
    Among(Id, Vec<Id>),
    Rows(Over, EntityId, usize, Id),
    /// A local, with the value it had when the flow began to wait.
    Kept(LocalId),
    Quiet,
    Running(FunctionId),
    /// Which try of its message a consumer is at, from 0.
    Try,
    /// Whether what may go wrong does. In a scenario nothing does.
    Faults,
}

#[derive(Debug, Clone)]
pub struct Write {
    pub path: Path,
    pub value: Id,
    /// Where the file says it.
    pub at: Vec<At>,
}

pub type Writes = Vec<(Var, Vec<Write>)>;

/// Conditions, and whether each one holds.
pub type Conditions = Vec<(Id, bool)>;

/// `P` is what is known about the place where a path waits.
#[derive(Debug)]
pub enum Tree<P = Stop> {
    /// This path is not a step: nothing changes, or it has to wait more.
    Off,
    /// The request is refused here, which is not a step either.
    Refused(At),
    Leaf(Writes, Option<P>),
    If(Id, Box<Tree<P>>, Box<Tree<P>>),
    /// Any of them. The words are what each one stands for in the file.
    Or(Vec<(Option<String>, Tree<P>)>),
    /// A `maybe`: the first when it does not happen, and either when things may
    /// go wrong, which the term says.
    May(Id, Box<Tree<P>>, Box<Tree<P>>),
    /// What follows this answer of a provider, which may depend on the state.
    Answered(Id, Box<Tree<P>>),
}

/// Where a path stops: a wait of the flow, and the locals by then.
#[derive(Debug)]
pub struct Stop {
    pub pause: usize,
    pub locals: HashMap<LocalId, Id>,
}

/// What a flow does.
#[derive(Debug)]
pub struct Walked {
    /// When a consumer takes its message, if it does not take any.
    pub when: Option<Id>,
    pub start: Tree,
    pub pauses: Vec<Pause>,
}

/// A place where the flow waits, and what it does from there.
#[derive(Debug)]
pub struct Pause {
    pub what: String,
    pub at: At,
    pub asks_provider: bool,
    /// The provider that is asked, when it has a name.
    pub provider: Option<FunctionId>,
    /// The functions it waits in.
    pub inside: Vec<FunctionId>,
    pub tree: Tree,
    /// What is left when the process dies here.
    pub crash: Option<Tree>,
    /// The locals that something reads later.
    pub keeps: BTreeSet<LocalId>,
}

/// A path that waits, before its place has a number.
struct Arrival<'a> {
    key: PauseKey,
    wait: &'a Wait,
    inside: Vec<FunctionId>,
    calls: Calls,
    locals: HashMap<LocalId, Id>,
    then: Give<'a>,
}

/// The wait, and the calls that lead to it: a function called in two places
/// waits in two.
type PauseKey = (Vec<usize>, usize);

/// The calls that are open, from the flow in, and the turn of each open loop.
#[derive(Clone, Default)]
struct Calls(Vec<(usize, Option<FunctionId>)>);

struct Draft<'a> {
    from: Arrival<'a>,
    /// Locals that have one same known value whenever the flow gets here.
    known: HashMap<LocalId, Id>,
    tree: Option<Tree>,
}

impl Tree {
    /// Whether no path of it is a step.
    pub fn is_off(&self) -> bool {
        match self {
            Tree::Off | Tree::Refused(_) => true,
            Tree::Leaf(..) => false,
            Tree::If(_, yes, no) => yes.is_off() && no.is_off(),
            Tree::Or(all) => all.iter().all(|(_, t)| t.is_off()),
            Tree::May(_, no, yes) => no.is_off() && yes.is_off(),
            Tree::Answered(_, t) => t.is_off(),
        }
    }

    /// The branches of a choice between words, when it begins with one.
    pub fn words(&self) -> Option<Vec<(&str, &Tree)>> {
        match self {
            Tree::Or(all) => (all.iter())
                .map(|(word, t)| word.as_deref().map(|w| (w, t)))
                .collect(),
            Tree::Answered(_, t) => t.words(),
            _ => None,
        }
    }

    /// The answers of a provider that lead somewhere in it.
    pub fn answers(&self, out: &mut BTreeSet<Id>) {
        match self {
            Tree::Off | Tree::Refused(_) | Tree::Leaf(..) => {}
            Tree::If(_, yes, no) | Tree::May(_, no, yes) => {
                yes.answers(out);
                no.answers(out);
            }
            Tree::Or(all) => all.iter().for_each(|(_, t)| t.answers(out)),
            Tree::Answered(answer, _) => {
                out.insert(*answer);
            }
        }
    }

    /// The conditions, held or not, that lead to each path that is not a step,
    /// with its `refused()` when it is one.
    pub fn no_steps(&self, path: &mut Vec<(Id, bool)>, out: &mut Vec<(Option<At>, Conditions)>) {
        match self {
            Tree::Leaf(..) => {}
            Tree::Off => out.push((None, path.clone())),
            Tree::Refused(at) => out.push((Some(*at), path.clone())),
            Tree::Or(all) => all.iter().for_each(|(_, t)| t.no_steps(path, out)),
            Tree::Answered(_, t) => t.no_steps(path, out),
            Tree::May(faults, no, yes) => {
                no.no_steps(path, out);
                path.push((*faults, true));
                yes.no_steps(path, out);
                path.pop();
            }
            Tree::If(cond, yes, no) => {
                for (tree, holds) in [(yes, true), (no, false)] {
                    path.push((*cond, holds));
                    tree.no_steps(path, out);
                    path.pop();
                }
            }
        }
    }
}

#[derive(Clone, Default)]
struct Env {
    writes: Writes,
    locals: HashMap<LocalId, Id>,
    /// Conditions already decided in this path.
    facts: HashMap<Id, bool>,
    calls: Calls,
    /// Whether the flow has waited already.
    waited: bool,
}

type Raw<'a> = Tree<Arrival<'a>>;
type Next<'a> = Rc<dyn Fn(Env) -> Read<Raw<'a>> + 'a>;
type Give<'a> = Rc<dyn Fn(Env, Option<Id>) -> Read<Raw<'a>> + 'a>;
/// What follows a condition that holds, or does not.
type Decide<'a> = Rc<dyn Fn(Env, bool) -> Read<Raw<'a>> + 'a>;

#[derive(Clone, Copy)]
struct Walker<'a> {
    program: &'a Program,
    /// The flow that is walked; none for a value outside of one.
    flow: Option<&'a Flow>,
    terms: &'a RefCell<Terms>,
    paths: &'a Cell<usize>,
    joins: bool,
    /// Whether it reads how things start, or a rule: what a mutant changes there
    /// is its data, and never a defect of a flow.
    outside: bool,
    /// Whether it reads the design as it is, without what the mutants change.
    real: bool,
}

fn write(mut env: Env, var: Var, write: Write) -> Env {
    match env.writes.iter_mut().find(|(v, _)| *v == var) {
        Some((_, all)) => {
            all.retain(|w| w.path != write.path);
            all.push(write);
        }
        None => env.writes.push((var, vec![write])),
    }
    env
}

pub fn walk(program: &Program, flow: &Flow, terms: &RefCell<Terms>) -> Read<Walked> {
    // A joined `if` writes in both its paths, so a `refused()` after it may seem
    // to come after a change. Only without joins is that certain.
    walk_with(program, flow, terms, true).or_else(|_| walk_with(program, flow, terms, false))
}

fn walk_with(program: &Program, flow: &Flow, terms: &RefCell<Terms>, joins: bool) -> Read<Walked> {
    let paths = Cell::new(0);
    let walker = Walker {
        program,
        flow: Some(flow),
        terms,
        paths: &paths,
        joins,
        outside: false,
        real: false,
    };
    let mut env = Env::default();
    if let Some(row) = flow.row {
        env.locals.insert(row, walker.term(Term::Key));
    }
    if flow.consumer.is_some() {
        env = walker.message(env, walker.term(Term::Try), Op::Minus);
    }
    let when = flow.consumer.as_ref().and_then(|c| c.when.as_ref());
    let when = when.map(|w| walker.eval(w, &env, 0));
    let end = move |env: Env| walker.end(env);
    let first = walker.steps(&flow.steps, env, Rc::new(end), Rc::new(move |e, _| end(e)))?;
    let mut drafts: Vec<Draft> = Vec::new();
    let start = walker.arrive(first, &mut drafts);
    while let Some(i) = drafts.iter().rposition(|d| d.tree.is_none()) {
        let env = walker.back(&drafts[i]);
        let (wait, then) = (drafts[i].from.wait, drafts[i].from.then.clone());
        let raw = walker.resume(wait, env, then)?;
        let tree = walker.arrive(raw, &mut drafts);
        drafts[i].tree = Some(tree);
    }
    let mut pauses = Vec::new();
    for d in &drafts {
        let crash = walker
            .crash(d)?
            .map(|raw| walker.arrive(raw, &mut Vec::new()));
        pauses.push(crash);
    }
    let mut pauses: Vec<Pause> = drafts
        .into_iter()
        .zip(pauses)
        .map(|(d, crash)| Pause {
            what: d.from.wait.what.clone(),
            at: d.from.wait.at,
            asks_provider: d.from.wait.kind.asks_provider(),
            provider: match &d.from.wait.kind {
                WaitKind::Provider(f) => Some(*f),
                _ => None,
            },
            inside: d.from.inside,
            tree: d.tree.expect("every place was walked"),
            crash,
            keeps: BTreeSet::new(),
        })
        .collect();
    walker.keep_what_is_read(&mut pauses);
    Ok(Walked {
        when,
        start,
        pauses,
    })
}

/// A value outside a flow: a rule, or how a field starts.
pub fn value(program: &Program, value: &Value, terms: &RefCell<Terms>) -> Id {
    outside(program, value, terms, false)
}

/// A value of a scenario, where no mutant is on.
pub fn real_value(program: &Program, value: &Value, terms: &RefCell<Terms>) -> Id {
    outside(program, value, terms, true)
}

fn outside(program: &Program, value: &Value, terms: &RefCell<Terms>, real: bool) -> Id {
    let walker = Walker {
        program,
        flow: None,
        terms,
        paths: &Cell::new(0),
        joins: true,
        outside: true,
        real,
    };
    walker.eval(value, &Env::default(), 0)
}

impl<'a> Walker<'a> {
    fn consumer(self) -> Option<&'a Consumer> {
        self.flow.and_then(|f| f.consumer.as_ref())
    }

    /// The flow is over.
    fn end(self, env: Env) -> Read<Raw<'a>> {
        self.path_ends(self.flow.map_or(At(0), |f| f.at))?;
        // In its first step a flow that changes nothing did not happen. A
        // consumer took its message at least.
        Ok(if env.writes.is_empty() && !env.waited {
            Tree::Off
        } else {
            Tree::Leaf(env.writes, None)
        })
    }

    /// One message more, or less, at a try of the topic of this consumer.
    fn message(self, env: Env, level: Id, op: Op) -> Env {
        let consumer = self.consumer().expect("only a consumer has a message");
        let row = self.flow.and_then(|f| f.row).map(|row| env.locals[&row]);
        self.count(env, consumer.topic, row, level, op, None)
    }

    fn count(
        self,
        env: Env,
        topic: TopicId,
        row: Option<Id>,
        level: Id,
        op: Op,
        at: Option<At>,
    ) -> Env {
        let path: Path = row.into_iter().chain([level]).collect();
        let var = Var::Queue(topic);
        let now = self.read(&env, var, path.clone());
        let one = self.number(1);
        let value = self.term(Term::Binary(op, now, one));
        let at = at.into_iter().collect();
        write(env, var, Write { path, value, at })
    }

    fn number(self, n: i64) -> Id {
        self.term(Term::Lit(Lit::Number(n)))
    }

    /// An error. The message goes to its next try, and after the last one to the
    /// DLQ. What was written stays.
    fn throw(self, defer: bool, at: At, env: Env) -> Read<Raw<'a>> {
        let Some(consumer) = self.consumer() else {
            if env.writes.is_empty() {
                return self.end(env);
            }
            return refuse(
                at,
                "in this path something already changed, and whether an error undoes it depends on \
                 the service. Throw before the change, or `await commit()` after it if it stays",
            );
        };
        let now = self.term(Term::Try);
        if defer {
            return self.end(self.message(env, now, Op::Plus));
        }
        let last = self.binary(Op::Equal, now, self.number(consumer.retries));
        self.branch(
            last,
            env,
            |e| self.dead_letter(consumer, e),
            |e| {
                let next = self.term(Term::Binary(Op::Plus, now, self.number(1)));
                self.end(self.message(e, next, Op::Plus))
            },
        )
    }

    fn dead_letter(self, consumer: &'a Consumer, mut env: Env) -> Read<Raw<'a>> {
        let Some(version) = &consumer.dead_letter else {
            return self.end(env);
        };
        if let (Some(to), Some(row)) = (version.params.first(), self.flow.and_then(|f| f.row)) {
            env.locals.insert(*to, env.locals[&row]);
        }
        match &version.code {
            Code::Value(_) => self.end(env),
            Code::Steps(steps) => {
                let end = move |e: Env| self.end(e);
                self.steps(steps, env, Rc::new(end), Rc::new(move |e, _| end(e)))
            }
        }
    }

    /// Gives a number to each place where a path waits.
    fn arrive(self, raw: Raw<'a>, drafts: &mut Vec<Draft<'a>>) -> Tree {
        match raw {
            Tree::Off => Tree::Off,
            Tree::Refused(at) => Tree::Refused(at),
            Tree::Leaf(writes, None) => Tree::Leaf(writes, None),
            Tree::Leaf(writes, Some(from)) => {
                let locals = from.locals.clone();
                let known = |id: &Id| match self.terms.borrow().get(*id) {
                    Term::Lit(_) => true,
                    // The row of a message is only known when it is taken.
                    Term::Key => self.consumer().is_none(),
                    _ => false,
                };
                let pause = match drafts.iter().position(|d| d.from.key == from.key) {
                    Some(i) => {
                        let draft = &mut drafts[i];
                        let before = draft.known.len();
                        draft.known.retain(|l, v| from.locals.get(l) == Some(v));
                        if draft.known.len() != before {
                            // It was walked with a value that is not always that one.
                            draft.tree = None;
                        }
                        i
                    }
                    None => {
                        drafts.push(Draft {
                            known: (from.locals.iter())
                                .filter(|(l, v)| self.program.is_param[**l] && known(v))
                                .map(|(l, v)| (*l, *v))
                                .collect(),
                            from,
                            tree: None,
                        });
                        drafts.len() - 1
                    }
                };
                Tree::Leaf(writes, Some(Stop { pause, locals }))
            }
            Tree::If(cond, yes, no) => {
                let yes = self.arrive(*yes, drafts);
                let no = self.arrive(*no, drafts);
                Tree::If(cond, Box::new(yes), Box::new(no))
            }
            Tree::May(faults, no, yes) => {
                let no = self.arrive(*no, drafts);
                let yes = self.arrive(*yes, drafts);
                Tree::May(faults, Box::new(no), Box::new(yes))
            }
            Tree::Answered(answer, t) => Tree::Answered(answer, Box::new(self.arrive(*t, drafts))),
            Tree::Or(all) => Tree::Or(
                all.into_iter()
                    .map(|(word, t)| (word, self.arrive(t, drafts)))
                    .collect(),
            ),
        }
    }

    /// How things are when the wait ends: others may have changed every field.
    fn back(self, d: &Draft<'a>) -> Env {
        let kept = |l: &LocalId| match d.known.get(l) {
            Some(value) => *value,
            None => self.term(Term::Kept(*l)),
        };
        Env {
            locals: d.from.locals.keys().map(|l| (*l, kept(l))).collect(),
            calls: d.from.calls.clone(),
            waited: true,
            ..Env::default()
        }
    }

    fn wait(self, wait: &'a Wait, env: Env, then: Give<'a>) -> Read<Raw<'a>> {
        self.path_ends(wait.at)?;
        let calls: Vec<usize> = env.calls.0.iter().map(|(call, _)| *call).collect();
        let arrival = Arrival {
            key: (calls, std::ptr::from_ref(wait) as usize),
            wait,
            inside: env.calls.0.iter().filter_map(|(_, f)| *f).collect(),
            calls: env.calls,
            locals: env.locals,
            then,
        };
        Ok(Tree::Leaf(env.writes, Some(arrival)))
    }

    /// What the flow does when what it waits for comes.
    fn resume(self, wait: &'a Wait, env: Env, then: Give<'a>) -> Read<Raw<'a>> {
        match &wait.kind {
            WaitKind::Turn => then(env, None),
            WaitKind::Until(is) => {
                let is = self.eval(is, &env, 0);
                self.branch(is, env, |e| then(e, None), |_| Ok(Tree::Off))
            }
            WaitKind::Answers(words) => self.one_of(words, env, self.answered(then)),
            WaitKind::Provider(f) => self.provider(wait, *f, env, self.answered(then)),
        }
    }

    /// Remembers what the provider answered.
    fn answered(self, then: Give<'a>) -> Give<'a> {
        Rc::new(move |env, answer| {
            let after = then(env, answer)?;
            Ok(match answer {
                Some(answer) => Tree::Answered(answer, Box::new(after)),
                None => after,
            })
        })
    }

    fn provider(self, wait: &'a Wait, f: FunctionId, env: Env, then: Give<'a>) -> Read<Raw<'a>> {
        self.inline(std::ptr::from_ref(wait) as usize, f, &[], env, then)
    }

    fn one_of(self, words: &[String], env: Env, then: Give<'a>) -> Read<Raw<'a>> {
        let mut all = Vec::new();
        for w in words {
            let word = self.term(Term::Lit(Lit::Text(w.clone())));
            all.push((Some(w.clone()), then(env.clone(), Some(word))?));
        }
        Ok(Tree::Or(all))
    }

    /// The process dies while it waits: what was written stays, and the run is gone.
    fn crash(self, d: &Draft<'a>) -> Read<Option<Raw<'a>>> {
        let Some(crashes) = &self.program.crashes else {
            return Ok(None);
        };
        // The message of a consumer is delivered again.
        let end = move |env: Env| {
            let env = match self.consumer() {
                Some(_) => self.message(env, self.term(Term::Try), Op::Plus),
                None => env,
            };
            Ok(Tree::Leaf(env.writes, None))
        };
        let (env, wait) = (self.back(d), d.from.wait);
        if !wait.kind.asks_provider() {
            return end(env).map(Some);
        }
        let during = self.eval(&crashes.during_provider, &env, 0);
        if self.bool_of(during) == Some(false) {
            return Ok(None);
        }
        // The provider had not begun, or had done its part and nobody got the answer.
        let both = |env: Env| {
            let after = match &wait.kind {
                WaitKind::Provider(f) => {
                    self.provider(wait, *f, env.clone(), Rc::new(move |e, _| end(e)))?
                }
                _ => end(env.clone())?,
            };
            Ok(Tree::Or(vec![(None, end(env)?), (None, after)]))
        };
        self.branch(during, env, both, |_| Ok(Tree::Off)).map(Some)
    }

    /// A local is kept at a wait only when some path from there reads it, so
    /// that two states which can do the same are one.
    fn keep_what_is_read(self, pauses: &mut [Pause]) {
        let mut kept = HashMap::new();
        loop {
            let mut changed = false;
            for i in 0..pauses.len() {
                // A message says of which row it is, also when nothing reads it
                // any more: it is what tells one message from another.
                let message = self.consumer().and_then(|_| self.flow?.row);
                let mut reads: BTreeSet<LocalId> = message.into_iter().collect();
                let trees = [Some(&pauses[i].tree), pauses[i].crash.as_ref()];
                for t in trees.into_iter().flatten() {
                    self.reads(t, pauses, &mut kept, &mut reads);
                }
                if reads != pauses[i].keeps {
                    pauses[i].keeps = reads;
                    changed = true;
                }
            }
            if !changed {
                return;
            }
        }
    }

    fn reads(
        self,
        t: &Tree,
        pauses: &[Pause],
        kept: &mut HashMap<Id, Rc<BTreeSet<LocalId>>>,
        out: &mut BTreeSet<LocalId>,
    ) {
        match t {
            Tree::Off | Tree::Refused(_) => {}
            Tree::Leaf(writes, stop) => {
                for w in writes.iter().flat_map(|(_, w)| w) {
                    out.extend(self.kept_in(w.value, kept).iter());
                    out.extend(
                        w.path.iter().flat_map(|r| {
                            self.kept_in(*r, kept).iter().copied().collect::<Vec<_>>()
                        }),
                    );
                }
                if let Some(stop) = stop {
                    for local in &pauses[stop.pause].keeps {
                        if let Some(value) = stop.locals.get(local) {
                            out.extend(self.kept_in(*value, kept).iter());
                        }
                    }
                }
            }
            Tree::If(cond, yes, no) => {
                out.extend(self.kept_in(*cond, kept).iter());
                self.reads(yes, pauses, kept, out);
                self.reads(no, pauses, kept, out);
            }
            Tree::Or(all) => all
                .iter()
                .for_each(|(_, t)| self.reads(t, pauses, kept, out)),
            Tree::May(_, no, yes) => {
                self.reads(no, pauses, kept, out);
                self.reads(yes, pauses, kept, out);
            }
            Tree::Answered(_, t) => self.reads(t, pauses, kept, out),
        }
    }

    fn kept_in(
        self,
        id: Id,
        known: &mut HashMap<Id, Rc<BTreeSet<LocalId>>>,
    ) -> Rc<BTreeSet<LocalId>> {
        if let Some(found) = known.get(&id) {
            return found.clone();
        }
        let mut inside = Vec::new();
        let mut all = BTreeSet::new();
        {
            let terms = self.terms.borrow();
            let term = terms.get(id);
            if let Term::Kept(local) = term {
                all.insert(*local);
            }
            term.parts(&mut inside);
        }
        for p in inside {
            all.extend(self.kept_in(p, known).iter());
        }
        let all = Rc::new(all);
        known.insert(id, all.clone());
        all
    }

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

    fn term(self, term: Term) -> Id {
        self.terms.borrow_mut().add(term)
    }

    /// Whether a mutant is on. How things start and the rules are its data, and so
    /// are the constants that it swaps beside a function that a flow uses.
    fn on(self, mutant: MutantId, constant: bool) -> Id {
        let data = self.outside || (constant && self.program.mutants[mutant].swaps_steps);
        self.term(match data {
            true => Term::Data(mutant),
            false => Term::On(mutant),
        })
    }

    fn bool(self, b: bool) -> Id {
        self.term(Term::Lit(Lit::Bool(b)))
    }

    /// What a condition says, and whether it says that it holds. Without joins,
    /// `!a` and `a` are one fact, and so are `a !== b` and `a === b`.
    fn fact(self, cond: Id) -> (Id, bool) {
        if self.joins {
            return (cond, true);
        }
        let term = self.terms.borrow().get(cond).clone();
        match term {
            Term::Not(a) => {
                let (fact, holds) = self.fact(a);
                (fact, !holds)
            }
            Term::Binary(Op::Different, a, b) => {
                let (fact, holds) = self.fact(self.binary(Op::Equal, a, b));
                (fact, !holds)
            }
            _ => (cond, true),
        }
    }

    /// Whether the condition was decided already in this path.
    fn known(self, cond: Id, env: &Env) -> Option<bool> {
        self.bool_of(cond).or_else(|| {
            let (fact, holds) = self.fact(cond);
            env.facts.get(&fact).map(|known| *known == holds)
        })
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

    fn read(self, env: &Env, var: Var, path: Path) -> Id {
        let writes = env.writes.iter().find(|(v, _)| *v == var);
        let writes = writes.map(|(_, w)| w.as_slice()).unwrap_or_default();
        if let [only] = writes
            && only.path == path
        {
            return only.value;
        }
        let writes = writes.iter().map(|w| (w.path.clone(), w.value)).collect();
        self.term(Term::Read(var, writes, path))
    }

    fn steps(self, list: &'a [Step], env: Env, next: Next<'a>, ret: Give<'a>) -> Read<Raw<'a>> {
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
                let arm = move |e: Env, holds: bool| {
                    let steps = if holds { yes } else { no };
                    self.steps(steps, e, after.clone(), ret.clone())
                };
                self.decide(cond, env, Rc::new(arm))
            }
            Step::Local(..) | Step::Field { .. } => {
                let value = changed_to(step).expect("it changes something");
                // `a.n += f()` reads `a.n` before it calls `f`, which may change it.
                let target = self.target(step, &env);
                self.give(
                    value,
                    env,
                    Rc::new(move |e, v| {
                        let v = v.expect("the reader checked it");
                        // What was read before a wait is gone; `=` reads nothing.
                        let target = match step.sets() {
                            true => self.target(step, &e),
                            false => target.clone(),
                        };
                        after(self.change(step, target, e, v))
                    }),
                )
            }
            Step::Do(value) => self.give(value, env, Rc::new(move |e, _| after(e))),
            Step::Send { topic, row, at } => after(self.send(*topic, row.as_ref(), *at, env)),
            Step::Each(row, entity, _, body) => {
                let ids = self.program.entities[*entity]
                    .rows
                    .as_ref()
                    .expect("a many");
                self.turn(step, (*row, body), ids, env, after, ret)
            }
            Step::Throw { defer, at } => self.throw(*defer, *at, env),
            Step::Return(None) => ret(env, None),
            Step::Return(Some(value)) => self.give(value, env, ret),
            Step::Refused(at) => {
                if env.waited {
                    return refuse(
                        *at,
                        "`refused()` says that nothing changed, and after a wait nobody knows: \
                         refuse before the first `await`",
                    );
                }
                if env.writes.is_empty() {
                    self.path_ends(*at)?;
                    return Ok(Tree::Refused(*at));
                }
                refuse(
                    *at,
                    "`refused()` says that nothing changed, but in this path something already \
                     changed. Refuse before the first change",
                )
            }
        }
    }

    fn send(self, topic: TopicId, row: Option<&Value>, at: At, env: Env) -> Env {
        let row = row.map(|r| self.eval(r, &env, 0));
        self.count(env, topic, row, self.number(0), Op::Plus, Some(at))
    }

    /// The turns of a loop that are left, one for each id.
    fn turn(
        self,
        step: &'a Step,
        (row, body): (LocalId, &'a [Step]),
        ids: &'a [String],
        mut env: Env,
        after: Next<'a>,
        ret: Give<'a>,
    ) -> Read<Raw<'a>> {
        let Some((id, rest)) = ids.split_first() else {
            return after(env);
        };
        env.locals
            .insert(row, self.term(Term::Lit(Lit::Text(id.clone()))));
        // A wait inside is another place in each turn.
        let outside = env.calls.clone();
        env.calls.0.push((std::ptr::from_ref(step) as usize, None));
        env.calls.0.push((ids.len(), None));
        let returns = ret.clone();
        let next = move |mut e: Env| {
            e.calls = outside.clone();
            self.turn(step, (row, body), rest, e, after.clone(), ret.clone())
        };
        self.steps(body, env, Rc::new(next), returns)
    }

    /// A value that may wait, choose, or call a function with steps.
    fn give(self, value: &'a Value, env: Env, then: Give<'a>) -> Read<Raw<'a>> {
        match value {
            Value::Call(f, args) if !self.program.functions[*f].is_value() => {
                self.inline(std::ptr::from_ref(value) as usize, *f, args, env, then)
            }
            Value::Wait(wait) => self.wait(wait, env, then),
            Value::OneOf(words) => self.one_of(words, env, then),
            v if v.is_choice() => {
                self.decide(v, env, Rc::new(move |e, is| then(e, Some(self.bool(is)))))
            }
            _ => {
                let v = self.eval(value, &env, 0);
                then(env, Some(v))
            }
        }
    }

    /// Follows a condition. A `maybe` in it is asked only when it is reached.
    fn decide(self, cond: &'a Value, env: Env, then: Decide<'a>) -> Read<Raw<'a>> {
        if !cond.is_choice() {
            let cond = self.eval(cond, &env, 0);
            return self.branch(cond, env, |e| then(e, true), |e| then(e, false));
        }
        match cond {
            Value::Maybe => {
                let (no, yes) = (then(env.clone(), false)?, then(env, true)?);
                let faults = self.term(Term::Faults);
                Ok(Tree::May(faults, Box::new(no), Box::new(yes)))
            }
            Value::Not(a) => self.decide(a, env, Rc::new(move |e, is| then(e, !is))),
            Value::Binary(op, a, b) => {
                // The side that decides without the other one.
                let enough = *op == Op::Or;
                let rest = move |e: Env, is: bool| match is == enough {
                    true => then(e, enough),
                    false => self.decide(b, e, then.clone()),
                };
                self.decide(a, env, Rc::new(rest))
            }
            _ => unreachable!("only these have a `maybe` inside"),
        }
    }

    fn inline(
        self,
        call: usize,
        f: FunctionId,
        args: &'a [Value],
        mut env: Env,
        then: Give<'a>,
    ) -> Read<Raw<'a>> {
        let function = &self.program.functions[f];
        let args: Vec<_> = args.iter().map(|a| self.eval(a, &env, 0)).collect();
        let outside = env.calls.clone();
        env.calls.0.push((call, Some(f)));
        let back = move |mut e: Env, v| {
            e.calls = outside.clone();
            then(e, v)
        };
        self.versions(function, &function.swaps, &args, env, Rc::new(back))
    }

    fn versions(
        self,
        function: &'a Swappable<Version>,
        swaps: &'a [(MutantId, Version)],
        args: &[Id],
        env: Env,
        then: Give<'a>,
    ) -> Read<Raw<'a>> {
        let run = |version: &'a Version, mut env: Env| {
            for (p, a) in version.params.iter().zip(args) {
                env.locals.insert(*p, *a);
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
                self.on(*mutant, false),
                env,
                |e| run(other, e),
                |e| self.versions(function, more, args, e, then.clone()),
            ),
        }
    }

    /// The row that a step changes, and the value there before it.
    fn target(self, step: &Step, env: &Env) -> (Path, Option<Id>) {
        match step {
            Step::Local(id, _, _) => (Path::new(), env.locals.get(id).copied()),
            Step::Field {
                entity, field, row, ..
            } => {
                let path: Path = row.iter().map(|r| self.eval(r, env, 0)).collect();
                let now = self.read(env, Var::Field(*entity, *field), path.clone());
                (path, Some(now))
            }
            _ => (Path::new(), None),
        }
    }

    fn change(self, step: &Step, target: (Path, Option<Id>), mut env: Env, by: Id) -> Env {
        let (path, before) = target;
        let new = |op: &SetOp| {
            let op = match op {
                SetOp::To => return by,
                SetOp::Add => Op::Plus,
                SetOp::Take => Op::Minus,
            };
            let before = before.expect("what goes up or down has a value");
            self.term(Term::Binary(op, before, by))
        };
        match step {
            Step::Local(id, op, _) => {
                env.locals.insert(*id, new(op));
                env
            }
            Step::Field {
                entity,
                field,
                op,
                at,
                ..
            } => {
                let (value, at) = (new(op), vec![*at]);
                write(env, Var::Field(*entity, *field), Write { path, value, at })
            }
            _ => unreachable!("only what changes something"),
        }
    }

    /// An `if` that only changes values is one value for each place, not two
    /// paths, so that the step stays small.
    fn join(self, cond: &Value, yes: &[Step], no: &[Step], env: &Env) -> Option<Env> {
        if !self.joins || cond.is_choice() || !self.only_changes(yes) || !self.only_changes(no) {
            return None;
        }
        let cond = self.eval(cond, env, 0);
        if let Some(known) = self.known(cond, env) {
            return self.run(if known { yes } else { no }, env.clone());
        }
        let a = self.run(yes, env.clone())?;
        let b = self.run(no, env.clone())?;
        let pick = |x: Id, y: Id| {
            if x == y {
                x
            } else {
                self.term(Term::If(cond, x, y))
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
            let mut paths: Vec<Path> = Vec::new();
            let mut at: Vec<At> = Vec::new();
            for (_, writes) in a.writes.iter().chain(&b.writes).filter(|(v, _)| *v == var) {
                for w in writes {
                    if !paths.contains(&w.path) {
                        paths.push(w.path.clone());
                    }
                    at.extend(&w.at);
                }
            }
            at.sort();
            at.dedup();
            // Two rows that may be the same one: the order of the writes matters.
            let named = |p: &Path| p.iter().all(|i| self.lit_of(*i).is_some());
            if paths.len() > 1 && !paths.iter().all(named) {
                return None;
            }
            for path in paths {
                let there = |e: &Env| self.read(e, var, path.clone());
                let value = pick(there(&a), there(&b));
                let at = at.clone();
                out = write(out, var, Write { path, value, at });
            }
        }
        for id in env.locals.keys() {
            let value = pick(a.locals[id], b.locals[id]);
            out.locals.insert(*id, value);
        }
        Some(out)
    }

    /// Whether the steps have one path: no return, and no call that has steps.
    fn only_changes(self, steps: &[Step]) -> bool {
        steps.iter().all(|s| match s {
            Step::If(cond, yes, no) => {
                !cond.is_choice() && self.only_changes(yes) && self.only_changes(no)
            }
            Step::Local(..) | Step::Field { .. } => match changed_to(s) {
                Some(Value::Call(f, _)) => self.program.functions[*f].is_value(),
                Some(Value::Wait(_) | Value::OneOf(_)) => false,
                Some(v) => !v.is_choice(),
                None => true,
            },
            Step::Send { .. } => true,
            Step::Each(_, _, _, body) => self.only_changes(body),
            _ => false,
        })
    }

    fn run(self, steps: &[Step], mut env: Env) -> Option<Env> {
        for s in steps {
            env = match s {
                Step::If(cond, yes, no) => self.join(cond, yes, no, &env)?,
                Step::Send { topic, row, at } => self.send(*topic, row.as_ref(), *at, env),
                Step::Each(row, entity, _, body) => {
                    for id in self.program.entities[*entity].rows.iter().flatten() {
                        let id = self.term(Term::Lit(Lit::Text(id.clone())));
                        env.locals.insert(*row, id);
                        env = self.run(body, env)?;
                    }
                    env
                }
                _ => {
                    let value = self.eval(changed_to(s)?, &env, 0);
                    self.change(s, self.target(s, &env), env, value)
                }
            };
        }
        Some(env)
    }

    fn eval(self, value: &Value, env: &Env, depth: usize) -> Id {
        let go = |v: &Value| self.eval(v, env, depth);
        match value {
            Value::Lit(l) => self.term(Term::Lit(l.clone())),
            Value::Defect(_) if self.real => self.bool(false),
            Value::Defect(m) => self.on(*m, false),
            Value::Const(c) => {
                let constant = &self.program.constants[*c];
                self.swapped(&constant.swaps, true, go(&constant.real), go)
            }
            Value::Local(id) => env.locals[id],
            Value::Field(entity, field, row) => {
                let path = row.iter().map(|r| go(r)).collect();
                self.read(env, Var::Field(*entity, *field), path)
            }
            Value::Not(a) => {
                let a = go(a);
                match self.bool_of(a) {
                    Some(b) => self.bool(!b),
                    None => self.term(Term::Not(a)),
                }
            }
            Value::Minus(a) => {
                let a = go(a);
                match self.lit_of(a) {
                    Some(Lit::Number(n)) => self.term(Term::Lit(Lit::Number(-n))),
                    _ => self.term(Term::Minus(a)),
                }
            }
            Value::Choose(c, a, b) => {
                let c = go(c);
                match self.bool_of(c) {
                    Some(true) => go(a),
                    Some(false) => go(b),
                    None => self.term(Term::If(c, go(a), go(b))),
                }
            }
            Value::Binary(op, a, b) => self.binary(*op, go(a), go(b)),
            Value::Among(a, items) => self.term(Term::Among(go(a), items.iter().map(go).collect())),
            Value::Rows(over, entity, row, body) => {
                let mut inner = env.clone();
                inner.locals.insert(*row, self.term(Term::Each(depth)));
                let body = self.eval(body, &inner, depth + 1);
                self.term(Term::Rows(*over, *entity, depth, body))
            }
            Value::LastTry => {
                let retries = self.consumer().map_or(0, |c| c.retries);
                self.binary(Op::Equal, self.term(Term::Try), self.number(retries))
            }
            Value::Quiet => self.term(Term::Quiet),
            Value::Running(f) => self.term(Term::Running(*f)),
            Value::OneOf(_) | Value::Maybe | Value::Wait(_) => {
                unreachable!("the reader gives them a line of their own")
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
                self.swapped(&function.swaps, false, version(&function.real), version)
            }
        }
    }
}

impl WaitKind {
    fn asks_provider(&self) -> bool {
        matches!(self, WaitKind::Answers(_) | WaitKind::Provider(_))
    }
}

impl Step {
    /// Whether it gives a new value without reading the one before.
    fn sets(&self) -> bool {
        matches!(
            self,
            Step::Local(_, SetOp::To, _) | Step::Field { op: SetOp::To, .. }
        )
    }
}

impl Term {
    /// The terms that a term is made of.
    pub fn parts(&self, out: &mut Vec<Id>) {
        match self {
            Term::Lit(_)
            | Term::Key
            | Term::Each(_)
            | Term::On(_)
            | Term::Data(_)
            | Term::Kept(_)
            | Term::Quiet
            | Term::Faults
            | Term::Try
            | Term::Running(_) => {}
            Term::Read(_, writes, path) => {
                out.extend(path);
                for (path, value) in writes {
                    out.extend(path);
                    out.push(*value);
                }
            }
            Term::Not(a) | Term::Minus(a) | Term::Rows(_, _, _, a) => out.push(*a),
            Term::If(a, b, c) => out.extend([a, b, c]),
            Term::Binary(_, a, b) => out.extend([a, b]),
            Term::Among(a, items) => {
                out.push(*a);
                out.extend(items);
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

impl<'a> Walker<'a> {
    /// The real value, or what the mutant that is on puts in its place.
    fn swapped<T>(
        self,
        swaps: &[(MutantId, T)],
        constant: bool,
        real: Id,
        eval: impl Fn(&T) -> Id,
    ) -> Id {
        if self.real {
            return real;
        }
        swaps.iter().rev().fold(real, |real, (mutant, other)| {
            self.term(Term::If(self.on(*mutant, constant), eval(other), real))
        })
    }

    fn branch(
        self,
        cond: Id,
        env: Env,
        yes: impl FnOnce(Env) -> Read<Raw<'a>>,
        no: impl FnOnce(Env) -> Read<Raw<'a>>,
    ) -> Read<Raw<'a>> {
        if let Some(known) = self.known(cond, &env) {
            return if known { yes(env) } else { no(env) };
        }
        let (mut y, mut n) = (env.clone(), env);
        let (fact, holds) = self.fact(cond);
        y.facts.insert(fact, holds);
        n.facts.insert(fact, !holds);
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
        self.term(Term::Binary(op, a, b))
    }
}
