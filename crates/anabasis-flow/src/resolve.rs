//! Gives each name its meaning and checks every type, in all the code of the
//! file, including what no flow reaches. There is no TypeScript compiler here:
//! a name that does not exist, a field that is not declared, a word that is not
//! in a status or a missing `await` is found by this pass or by nobody.

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};

use super::ast::{
    At, Body, Expr, ExprKind, Function as Source, Item, Op, Prop, Read, SetOp, Stmt, StmtKind,
    TypeExpr, TypeKind, refuse,
};
use super::program::{
    Code, ConstId, Consumer, Crashes, Entity, EntityId, Field, Flow, Function, FunctionId, Limits,
    Lit, LocalId, Mutant, MutantId, Never, Origin, Over, Places, Program, Reading, Request,
    Scenario, Scene, SceneKind, Sent, StandIn, Start, Step, Swappable, Topic, TopicId, Trigger,
    Type, Uses, Value, Version, Wait, WaitKind, Who, Words,
};

/// The word that says where something is in the service.
const READ_FROM: &str = "readFrom";

/// What a flow file may import.
pub const WORDS: &[&str] = &[
    "one",
    "many",
    "flow",
    "POST",
    "PUT",
    "PATCH",
    "DELETE",
    "webhook",
    "clock",
    "someone",
    "refused",
    "commit",
    "until",
    "provider",
    "oneOf",
    "maybe",
    "crashes",
    "limits",
    "running",
    "quiet",
    "topic",
    "consumer",
    "defer",
    "lastTry",
    "never",
    "mutant",
    "combined",
    "finding",
    "swap",
    "scenario",
    "regression",
    "together",
    "expect",
    "answers",
    "fake",
    "setup",
    "service",
    "GET",
    "table",
    READ_FROM,
    "trigger",
    "sql",
    "command",
    "as",
    "Each",
];

/// Words of a file of `providers/`, which is not a flow file.
pub const OF_PROVIDERS: &[&str] = &["standsFor", "on", "reply"];

const REQUESTS: &[&str] = &["POST", "PUT", "PATCH", "DELETE"];

/// What starts a flow that is not a request, and may also be waited for in the middle.
const EVENTS: &[&str] = &["webhook", "clock", "someone"];

/// Ids that `many('Tx', 100, ...)` may make; the search is hopeless long before.
const MAX_ROWS: i64 = 100;

/// How large a flow or a function may be once what it calls is in its place. A
/// function that calls another twice, which calls another twice, doubles each time.
const MAX_SIZE: usize = 5_000;

const NO_WORDS: &str = "it has to answer words that are known here: `return oneOf('paid', 'refused')`. A \
                        `let` with a text may be any text: say `let answer: 'paid' | 'refused'`";
const SCENE: &str = "a step is `await pay('t1')`, with a flow of this file, `await together(...)`, \
                     `await charge.answers('paid')`, `await charge.called()`, `await until(() => \
                     ...)` or `expect(...).toBe(...)`";
const EXPECT: &str = "write `expect(order.status).toBe('PAID')`, or `.toBeOneOf(['PAID', 'REVIEW'])`, \
                      without `await`. To wait for it, `await until(() => order.status === 'PAID')`";

const ONLY_FIRST: &str = "a request only starts a flow, in its first line";

const CIRCLE: &str = "this uses what it takes the place of, so it would never end. Write the \
                      whole of what it does";

#[derive(Debug, Clone)]
enum Named {
    Word(&'static str),
    Entity(EntityId),
    Const(ConstId),
    Function(FunctionId),
    /// A provider, and the function with what it does on its side.
    Provider(FunctionId, String),
    Topic(TopicId),
    Flow(usize),
    Defect(MutantId),
    Type(TypeExpr),
    /// `as('admin')`, read where it is written: a flow may have the same names for other things.
    Caller(Who, usize),
    Local(LocalId),
}

struct Local {
    name: String,
    ty: Type,
    changes: bool,
    is_param: bool,
}

struct Signature {
    source: Source,
    params: Vec<Type>,
    gives: Option<Type>,
    is_async: bool,
}

/// What is being read: it decides what may be written there.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Place {
    /// A flow that a request starts: it may be refused.
    Request,
    Flow,
    Function,
}

/// Where a call that changes something may be: alone in its line, or as the
/// whole value of one.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Position {
    Whole,
    /// A condition, which may have a `maybe` with `&&`, `||` and `!`.
    Condition,
    Part,
}

#[derive(Default)]
struct Resolver {
    names: HashMap<String, Named>,
    scopes: Vec<HashMap<String, LocalId>>,
    locals: Vec<Local>,
    entities: Vec<Entity>,
    constants: Vec<Swappable<Value>>,
    constant_types: Vec<Type>,
    constant_places: Vec<At>,
    /// Constants that gave a name, a number of rows or another thing of which
    /// the model has only one.
    fixed_uses: RefCell<HashSet<ConstId>>,
    /// Functions as written, and once read, what they mean.
    sources: Vec<Source>,
    signatures: HashMap<FunctionId, Signature>,
    functions: HashMap<FunctionId, Function>,
    reading: Vec<FunctionId>,
    mutants: Vec<Mutant>,
    /// The sentences each mutant breaks, until the rules are known.
    breaks: Vec<Vec<(At, String)>>,
    flows: Vec<PendingFlow>,
    topics: Vec<(At, Topic)>,
    nevers: Vec<Never>,
    crashes: Option<Crashes>,
    limits: Option<Limits>,
    running: Vec<(FunctionId, At)>,
    /// Providers, whose functions have to answer without waiting.
    providers: Vec<FunctionId>,
    scenarios: Vec<Scenario>,
    stand_ins: Vec<StandIn>,
    services: Vec<String>,
    readings: Vec<Reading>,
    files: Vec<(At, String)>,
    /// Where `readFrom` says `fake(name)`.
    fakes: Vec<(At, String)>,
    /// Where each `const` with an `as(...)` is, and whether it asks for something.
    callers: Vec<(At, bool)>,
    returns: Vec<(At, Option<Type>)>,
    aliases: Vec<TypeExpr>,
    /// Each alias is read once: one made of two others doubles them.
    alias_types: HashMap<String, Type>,
    /// How the fields start.
    field_starts: Vec<Value>,
    /// What the mutants swap, where they say it, with its name.
    swapped: Vec<(At, String, Named)>,
    /// Swaps of functions, read once every constant has its values.
    function_swaps: Vec<(MutantId, Expr)>,
    /// What is read once, before anything happens.
    starts: Vec<(At, Value)>,
}

#[derive(Default)]
struct Reach {
    functions: HashSet<FunctionId>,
    constants: HashSet<ConstId>,
    sends: HashSet<TopicId>,
    state: bool,
    throws: bool,
    of_consumer: bool,
}

#[derive(Default)]
struct Sizes {
    functions: HashMap<FunctionId, usize>,
    constants: HashMap<ConstId, usize>,
}

struct PendingFlow {
    label: String,
    name: Option<String>,
    each: Option<EntityId>,
    times: Option<i64>,
    at_once: Option<(i64, At)>,
    source: Source,
    /// For a consumer: its topic, its retries, and what goes before the DLQ.
    consumer: Option<(TopicId, i64, Option<Source>)>,
    at: At,
}

pub fn resolve(items: Vec<Item>) -> Read<Program> {
    let mut r = Resolver::default();
    let mut later = Vec::new();
    // Functions may be used above the line that declares them.
    for item in &items {
        if let Item::Function { name, function } = item {
            let id = r.add_function(function.clone());
            r.name(function.at, name, Named::Function(id))?;
        }
    }
    for item in items {
        match item {
            Item::Import { at, name } => r.import(at, &name)?,
            Item::Function { .. } => {}
            Item::Type { at, name, ty } => {
                r.aliases.push(ty.clone());
                r.name(at, &name, Named::Type(ty))?;
            }
            Item::Const { at, name, value } => r.constant(at, name, value)?,
            Item::Call(call) => match r.word_called(&call) {
                Some("flow") => {
                    r.flow(&call)?;
                }
                Some("consumer") => r.consumer(&call)?,
                _ => later.push(call),
            },
        }
    }
    // What a mutant puts in place of a constant is a value that it may have.
    let (mutants, later): (Vec<_>, Vec<_>) = later
        .into_iter()
        .partition(|c| r.word_called(c) == Some("mutant"));
    for call in &mutants {
        r.mutant(call, false)?;
    }
    for (mutant, call) in std::mem::take(&mut r.function_swaps) {
        r.swap(mutant, &call)?;
    }
    r.finish(later)
}

fn called(call: &Expr) -> Option<(&Expr, &[Expr])> {
    match &call.kind {
        ExprKind::Call(callee, args) => Some((callee, args)),
        _ => None,
    }
}

/// Refuses the first argument after the `most` that a word takes.
fn no_more(args: &[Expr], most: usize) -> Read<()> {
    match args.get(most) {
        Some(extra) => refuse(extra.at, "there is an argument too many"),
        None => Ok(()),
    }
}

const OUT_OF_QUOTES: &str = "take `{id}` out of the quotes: it is a parameter, `id = {id}` or `id = \
                             'ord-' || {id}`";

/// Whether `{id}` is inside a text of SQL, where it cannot be a parameter. A `''` inside a text
/// ends it and begins it again, which is the same here.
fn id_in_quotes(sql: &str) -> bool {
    let mut texts = sql.split('\'').skip(1).step_by(2);
    texts.any(|text| text.contains("{id}"))
}

fn quoted(words: &[String]) -> String {
    words
        .iter()
        .map(|w| format!("'{w}'"))
        .collect::<Vec<_>>()
        .join(", ")
}

fn describe(ty: &Type, entities: &[Entity]) -> String {
    match ty {
        Type::Number => "a number".into(),
        Type::Bool => "true or false".into(),
        Type::Text(Words::Any) => "any text".into(),
        Type::Text(Words::These(w)) => quoted(w),
        Type::Row(e) => format!("a row of `{}`", entities[*e].name),
    }
}

/// Whether a value of type `from` may go where `to` is expected.
fn fits(from: &Type, to: &Type) -> bool {
    match (from, to) {
        (Type::Text(_), Type::Text(Words::Any)) => true,
        (Type::Text(Words::These(a)), Type::Text(Words::These(b))) => {
            a.iter().all(|w| b.contains(w))
        }
        (a, b) => a == b,
    }
}

/// Whether two values could ever be equal.
fn comparable(a: &Type, b: &Type) -> bool {
    match (a, b) {
        (Type::Text(Words::These(a)), Type::Text(Words::These(b))) => {
            a.iter().any(|w| b.contains(w))
        }
        (Type::Text(_), Type::Text(_)) => true,
        (a, b) => a == b,
    }
}

/// The type of a value that is one or the other.
fn either(a: &Type, b: &Type) -> Option<Type> {
    match (a, b) {
        (Type::Text(Words::These(a)), Type::Text(Words::These(b))) => {
            let mut all = a.clone();
            all.extend(b.iter().filter(|w| !a.contains(w)).cloned());
            Some(Type::Text(Words::These(all)))
        }
        (Type::Text(_), Type::Text(_)) => Some(Type::Text(Words::Any)),
        (a, b) => (a == b).then(|| a.clone()),
    }
}

/// A text written in the file: a `let` that starts with it may take any other.
fn is_text_written(e: &Expr) -> bool {
    match &e.kind {
        ExprKind::Text(_) | ExprKind::Template(..) => true,
        ExprKind::Choose(_, a, b) => is_text_written(a) || is_text_written(b),
        _ => false,
    }
}

fn always_ends(steps: &[Step]) -> bool {
    match steps.last() {
        Some(Step::Return(_) | Step::Refused(_) | Step::Throw { .. }) => true,
        Some(Step::If(_, yes, no)) => always_ends(yes) && always_ends(no),
        _ => false,
    }
}

impl Resolver {
    // ---- names ----

    fn name(&mut self, at: At, name: &str, is: Named) -> Read<()> {
        if self.names.contains_key(name) {
            return refuse(
                at,
                format!("the name `{name}` is already used in this file"),
            );
        }
        self.names.insert(name.to_string(), is);
        Ok(())
    }

    fn import(&mut self, at: At, name: &str) -> Read<()> {
        // `covers` is read before: it says what a file covers, and is no part of the model.
        if name == "covers" {
            return Ok(());
        }
        if let Some(word) = WORDS.iter().find(|w| **w == name) {
            // Each file of a flow imports what it uses.
            if matches!(self.names.get(name), Some(Named::Word(w)) if w == word) {
                return Ok(());
            }
            return self.name(at, name, Named::Word(word));
        }
        if OF_PROVIDERS.contains(&name) {
            return refuse(
                at,
                format!("`{name}` goes in `providers/<name>.ts`, with what stands for a provider"),
            );
        }
        refuse(at, format!("anabasis has no word `{name}`"))
    }

    fn lookup(&self, name: &str) -> Option<Named> {
        for scope in self.scopes.iter().rev() {
            if let Some(id) = scope.get(name) {
                return Some(Named::Local(*id));
            }
        }
        self.names.get(name).cloned()
    }

    /// The word that a call uses, when it is one of anabasis. `admin.POST(...)` uses `POST`.
    fn word_called(&self, call: &Expr) -> Option<&'static str> {
        let (callee, _) = called(call)?;
        match &callee.kind {
            ExprKind::Field(who, word) if self.is_caller(who) => {
                let mut words = REQUESTS.iter().chain(&["GET"]);
                words.find(|w| *w == word).copied()
            }
            ExprKind::Name(n) => match self.lookup(n) {
                Some(Named::Word(w)) => Some(w),
                _ => None,
            },
            _ => None,
        }
    }

    /// Whether this is an `as(...)`, or the name of one.
    fn is_caller(&self, e: &Expr) -> bool {
        match &e.kind {
            ExprKind::Name(n) => matches!(self.lookup(n), Some(Named::Caller(..))),
            _ => self.word_called(e) == Some("as"),
        }
    }

    fn unknown<T>(&self, at: At, name: &str) -> Read<T> {
        if WORDS.contains(&name) {
            return refuse(
                at,
                format!("import `{name}`: `import {{ {name} }} from 'anabasis'`"),
            );
        }
        refuse(
            at,
            format!(
                "this file does not declare `{name}`. A flow file is read, never run, so nothing \
                 of JavaScript or Node is here"
            ),
        )
    }

    fn local(&mut self, at: At, name: &str, ty: Type, changes: bool) -> Read<LocalId> {
        let id = self.locals.len();
        self.locals.push(Local {
            name: name.to_string(),
            ty,
            changes,
            is_param: false,
        });
        let scope = self.scopes.last_mut().expect("a scope is open");
        if scope.insert(name.to_string(), id).is_some() {
            return refuse(at, format!("the name `{name}` is already used here"));
        }
        Ok(id)
    }

    fn add_function(&mut self, source: Source) -> FunctionId {
        self.sources.push(source);
        self.sources.len() - 1
    }

    // ---- what is fixed when the file is read ----

    /// A text known before anything happens: a name, a path, a word.
    fn text(&mut self, e: Option<&Expr>, call: &Expr, what: &str) -> Read<String> {
        let Some(e) = e else {
            return refuse(call.at, format!("{what} is missing"));
        };
        let (value, _) = self.pure(e)?;
        match self.fixed(&value) {
            Some(Lit::Text(t)) if !t.trim().is_empty() => Ok(t),
            _ => refuse(e.at, format!("{what} is a text written in this file")),
        }
    }

    fn number(&mut self, e: &Expr, what: &str) -> Read<i64> {
        let (value, _) = self.pure(e)?;
        match self.fixed(&value) {
            Some(Lit::Number(n)) if n >= 1 => Ok(n),
            _ => refuse(
                e.at,
                format!("{what} is a number from 1 up, written in this file"),
            ),
        }
    }

    fn fixed(&self, value: &Value) -> Option<Lit> {
        match value {
            Value::Lit(l) => Some(l.clone()),
            Value::Const(c) if self.constants[*c].swaps.is_empty() => {
                self.fixed_uses.borrow_mut().insert(*c);
                self.fixed(&self.constants[*c].real)
            }
            _ => None,
        }
    }

    /// Whether the value depends on what the flows change.
    fn reads_state(&self, value: &Value) -> bool {
        let mut uses = Uses::default();
        uses.value(value);
        self.reach(uses).state
    }

    fn uses_of_function(&self, f: FunctionId) -> Uses {
        let mut uses = Uses::default();
        if let Some(f) = self.functions.get(&f) {
            uses.code(&f.real.code);
            f.swaps.iter().for_each(|(_, v)| uses.code(&v.code));
        }
        uses
    }

    fn uses_of_constant(&self, c: ConstId) -> Uses {
        let mut uses = Uses::default();
        uses.value(&self.constants[c].real);
        (self.constants[c].swaps.iter()).for_each(|(_, v)| uses.value(v));
        uses
    }

    /// Everything that these uses lead to, with any mutant.
    fn reach(&self, from: Uses) -> Reach {
        let mut all = Reach::default();
        let mut todo = vec![from];
        while let Some(uses) = todo.pop() {
            all.state |= uses.state;
            all.throws |= uses.throws;
            all.of_consumer |= uses.of_consumer;
            all.sends.extend(uses.sends);
            for (f, _) in uses.functions {
                if all.functions.insert(f) {
                    todo.push(self.uses_of_function(f));
                }
            }
            for (c, _) in uses.constants {
                if all.constants.insert(c) {
                    todo.push(self.uses_of_constant(c));
                }
            }
        }
        all
    }

    /// How large each piece is once what it calls is in its place. There are no
    /// circles by now.
    fn check_sizes(&self, flows: &[Flow]) -> Read<()> {
        let mut known = Sizes::default();
        let mut check = |at: At, uses: Uses| {
            if self.size(uses, &mut known) <= MAX_SIZE {
                return Ok(());
            }
            refuse(
                at,
                "this is too large with everything that it calls in its place. What uses another \
                 function or constant twice doubles it: keep the value in a `const` of the flow",
            )
        };
        for (c, at) in self.constant_places.iter().enumerate() {
            check(*at, self.uses_of_constant(c))?;
        }
        for (f, source) in self.sources.iter().enumerate() {
            check(source.at, self.uses_of_function(f))?;
        }
        for (at, value) in &self.starts {
            let mut uses = Uses::default();
            uses.value(value);
            check(*at, uses)?;
        }
        for f in flows {
            let mut uses = Uses::default();
            uses.flow(f);
            check(f.at, uses)?;
        }
        for n in &self.nevers {
            let mut uses = Uses::default();
            uses.value(&n.is);
            check(n.at, uses)?;
        }
        Ok(())
    }

    /// Functions and constants that nothing uses. A mutant that swaps one of
    /// them would seem to be there and change nothing.
    fn unused(&self, flows: &[Flow]) -> Read<Vec<(At, String)>> {
        let mut uses = Uses::default();
        flows.iter().for_each(|f| uses.flow(f));
        self.nevers.iter().for_each(|n| uses.value(&n.is));
        for scene in self.scenarios.iter().flat_map(|s| &s.steps) {
            if let SceneKind::Until(is, _) | SceneKind::Expect { is, .. } = &scene.kind {
                uses.value(is);
            }
        }
        self.field_starts.iter().for_each(|v| uses.value(v));
        (self.crashes.iter()).for_each(|c| uses.value(&c.during_provider));
        uses.constants
            .extend(self.fixed_uses.borrow().iter().map(|c| (*c, 1)));
        let used = self.reach(uses);
        for (at, name, swapped) in &self.swapped {
            let found = match swapped {
                Named::Function(f) | Named::Provider(f, _) => used.functions.contains(f),
                Named::Const(c) => used.constants.contains(c),
                _ => true,
            };
            if !found {
                return refuse(
                    *at,
                    format!("nothing uses `{name}`, so this mutant changes nothing there"),
                );
            }
        }
        let functions = (0..self.sources.len()).filter(|f| !used.functions.contains(f));
        let constants = (0..self.constants.len()).filter(|c| !used.constants.contains(c));
        let mut places: Vec<_> = functions.map(|f| self.sources[f].at).collect();
        places.extend(constants.map(|c| self.constant_places[c]));
        places.extend(self.callers.iter().filter(|c| !c.1).map(|c| c.0));
        places.sort();
        let say = |at| (at, "nothing uses this".to_string());
        let mut all: Vec<_> = places.into_iter().map(say).collect();
        for (t, (at, _)) in self.topics.iter().enumerate() {
            if !used.sends.contains(&t) {
                all.push((*at, "nobody sends a message to this topic".into()));
            }
        }
        for s in &self.scenarios {
            let last = s.steps.last().map(|s| &s.kind);
            if !s.regression
                && !matches!(last, Some(SceneKind::Until(..) | SceneKind::Expect { .. }))
            {
                all.push((
                    s.at,
                    "this scenario does not say how it ends, so it passes whatever happens: end \
                     it with `await until(() => ...)` or `expect(...).toBe(...)`"
                        .into(),
                ));
            }
        }
        Ok(all)
    }

    fn size(&self, uses: Uses, known: &mut Sizes) -> usize {
        let mut size = uses.parts;
        for (f, turns) in uses.functions {
            let of = match known.functions.get(&f) {
                Some(of) => *of,
                None => self.size(self.uses_of_function(f), known),
            };
            known.functions.insert(f, of);
            size = size.saturating_add(of.saturating_mul(turns));
        }
        for (c, turns) in uses.constants {
            let of = match known.constants.get(&c) {
                Some(of) => *of,
                None => self.size(self.uses_of_constant(c), known),
            };
            known.constants.insert(c, of);
            size = size.saturating_add(of.saturating_mul(turns));
        }
        size
    }

    fn start(&mut self, e: &Expr) -> Read<(Value, Type)> {
        let (value, ty) = self.pure(e)?;
        self.must_be_fixed(e.at, &value)?;
        // A mutant read later may swap a function that this value calls.
        self.starts.push((e.at, value.clone()));
        Ok((value, ty))
    }

    fn must_be_fixed(&self, at: At, value: &Value) -> Read<()> {
        if self.reads_state(value) {
            return refuse(
                at,
                "this is read once, before anything happens. To read what changes, write a \
                 function: `() => ...`",
            );
        }
        Ok(())
    }

    // ---- the top of the file ----

    fn constant(&mut self, at: At, name: String, value: Expr) -> Read<()> {
        if let ExprKind::Function(f) = value.kind {
            let id = self.add_function(*f);
            return self.name(at, &name, Named::Function(id));
        }
        let is = match self.word_called(&value) {
            Some("one") => Named::Entity(self.entity(&name, &value, false)?),
            Some("many") => Named::Entity(self.entity(&name, &value, true)?),
            Some("mutant") => Named::Defect(self.mutant(&value, true)?),
            Some("flow") => {
                let f = self.flow(&value)?;
                self.flows[f].name = Some(name.clone());
                Named::Flow(f)
            }
            Some("provider") => self.provider(&value)?,
            Some("topic") => Named::Topic(self.topic(&name, &value)?),
            Some("finding") => Named::Defect(self.mutant(&value, true)?),
            Some("as") => {
                self.callers.push((at, false));
                Named::Caller(self.who_is(&value)?, self.callers.len() - 1)
            }
            Some(word) => return refuse(value.at, format!("`{word}` gives no value to keep")),
            None => {
                let (v, ty) = self.start(&value)?;
                self.constants.push(Swappable {
                    real: v,
                    swaps: Vec::new(),
                });
                self.constant_types.push(ty);
                self.constant_places.push(at);
                Named::Const(self.constants.len() - 1)
            }
        };
        self.name(at, &name, is)
    }

    fn entity(&mut self, name: &str, call: &Expr, many: bool) -> Read<EntityId> {
        let (_, args) = called(call).expect("a call");
        let label = self.text(args.first(), call, "the name")?;
        let mut rows = None;
        if many {
            let Some(count) = args.get(1) else {
                return refuse(call.at, "say how many, or the list of ids");
            };
            rows = Some(self.ids(&label, count)?);
        }
        let expected = if many { 3 } else { 2 };
        let Some(Expr {
            kind: ExprKind::Object(props),
            ..
        }) = args.get(expected - 1)
        else {
            return refuse(
                call.at,
                "write its fields: `{ status: ['NEW', 'DONE'], count: 0 }`",
            );
        };
        no_more(args, expected)?;
        if props.is_empty() {
            return refuse(call.at, "it has no fields, so nothing in it can change");
        }
        let fields = props.iter().map(|p| self.field(p)).collect::<Read<_>>()?;
        self.entities.push(Entity {
            name: name.to_string(),
            rows,
            fields,
        });
        Ok(self.entities.len() - 1)
    }

    fn ids(&mut self, label: &str, count: &Expr) -> Read<Vec<String>> {
        if let ExprKind::List(items) = &count.kind {
            let mut ids: Vec<String> = Vec::new();
            for i in items {
                let id = self.text(Some(i), count, "an id")?;
                if ids.contains(&id) {
                    return refuse(i.at, format!("the id '{id}' is here twice"));
                }
                ids.push(id);
            }
            if ids.is_empty() {
                return refuse(count.at, "the list has no ids");
            }
            if ids.len() as i64 > MAX_ROWS {
                return refuse(count.at, format!("at most {MAX_ROWS} ids"));
            }
            return Ok(ids);
        }
        let n = self.number(count, "how many")?;
        if n > MAX_ROWS {
            return refuse(
                count.at,
                format!("at most {MAX_ROWS}. Two of each are enough to find a race"),
            );
        }
        let stem = super::names::slug(label).to_lowercase();
        Ok((1..=n).map(|i| format!("{stem}{i}")).collect())
    }

    fn field(&mut self, p: &Prop) -> Read<Field> {
        let (ty, start) = if let ExprKind::List(items) = &p.value.kind {
            let mut words: Vec<String> = Vec::new();
            for i in items {
                let word = self.text(Some(i), &p.value, "a word")?;
                if words.contains(&word) {
                    return refuse(i.at, format!("the word '{word}' is here twice"));
                }
                words.push(word);
            }
            let Some(first) = words.first().cloned() else {
                return refuse(p.at, "a status needs its words, and starts with the first");
            };
            (
                Type::Text(Words::These(words)),
                Value::Lit(Lit::Text(first)),
            )
        } else {
            let (value, ty) = self.start(&p.value)?;
            self.field_starts.push(value.clone());
            let ty = match ty {
                Type::Text(_) => Type::Text(Words::Any),
                Type::Row(_) => return refuse(p.at, "a field does not keep a row"),
                other => other,
            };
            (ty, value)
        };
        Ok(Field {
            name: p.name.clone(),
            ty,
            start,
        })
    }

    fn mutant(&mut self, call: &Expr, named: bool) -> Read<MutantId> {
        let (_, args) = called(call).expect("a call");
        let label = self.text(args.first(), call, "the defect")?;
        if self.mutants.iter().any(|m| m.label == label) {
            return refuse(call.at, format!("there is already a mutant '{label}'"));
        }
        let id = self.mutants.len();
        self.mutants.push(Mutant {
            label,
            finding: self.word_called(call) == Some("finding"),
            of: Vec::new(),
            breaks: Vec::new(),
            swaps_steps: false,
            at: call.at,
        });
        let is_swap = |r: &Self, e: &Expr| r.word_called(e) == Some("swap");
        let split = args[1..]
            .iter()
            .position(|a| is_swap(self, a))
            .map_or(args.len(), |i| i + 1);
        let mut breaks = Vec::new();
        for a in &args[1..split] {
            breaks.push((a.at, self.text(Some(a), call, "what it breaks")?));
        }
        if breaks.is_empty() {
            return refuse(call.at, "say which `never` it breaks");
        }
        self.breaks.push(breaks);
        for a in &args[split..] {
            if !is_swap(self, a) {
                return refuse(a.at, "after the first `swap(...)` there are only others");
            }
            if named {
                return refuse(
                    call.at,
                    "a mutant with `swap` is not a value: write it alone, without `const`",
                );
            }
            let of_constant = called(a).is_some_and(|(_, args)| {
                matches!(args.first().map(|e| &e.kind), Some(ExprKind::Name(n))
                    if matches!(self.lookup(n), Some(Named::Const(_))))
            });
            match of_constant {
                true => self.swap(id, a)?,
                false => self.function_swaps.push((id, a.clone())),
            }
        }
        if !named && split == args.len() {
            return refuse(
                call.at,
                "this mutant changes nothing: say what is different with it, \
                 `swap(enough, () => true)`",
            );
        }
        Ok(id)
    }

    /// `combined('what', [one, other], ...sentences)`: mutants that are on together.
    fn combined(&mut self, call: &Expr) -> Read<()> {
        let (_, args) = called(call).expect("a call");
        let label = self.text(args.first(), call, "the defect")?;
        if self.mutants.iter().any(|m| m.label == label) {
            return refuse(call.at, format!("there is already a mutant '{label}'"));
        }
        let Some(ExprKind::List(items)) = args.get(1).map(|a| &a.kind) else {
            return refuse(
                call.at,
                "write `combined('what', [one, other], 'what it breaks')`",
            );
        };
        let mut of = Vec::new();
        for i in items {
            let ExprKind::Name(n) = &i.kind else {
                return refuse(i.at, "write the names of mutants of this file");
            };
            match self.lookup(n) {
                Some(Named::Defect(m)) if !of.contains(&m) => of.push(m),
                Some(Named::Defect(_)) => return refuse(i.at, "this mutant is here twice"),
                None => return self.unknown(i.at, n),
                _ => return refuse(i.at, format!("`{n}` is not a mutant kept in a `const`")),
            }
        }
        if of.len() < 2 {
            return refuse(call.at, "combine two mutants or more");
        }
        let mut breaks = Vec::new();
        for a in &args[2..] {
            breaks.push((a.at, self.text(Some(a), call, "what it breaks")?));
        }
        if breaks.is_empty() {
            return refuse(call.at, "say which `never` they break together");
        }
        self.breaks.push(breaks);
        self.mutants.push(Mutant {
            label,
            finding: false,
            of,
            breaks: Vec::new(),
            swaps_steps: false,
            at: call.at,
        });
        Ok(())
    }

    /// `topic('payment.asked')`, or `topic('alert.decided', alerts)`.
    fn topic(&mut self, name: &str, call: &Expr) -> Read<TopicId> {
        let (_, args) = called(call).expect("a call");
        let label = self.text(args.first(), call, "the name")?;
        if self.topics.iter().any(|(_, t)| t.label == label) {
            return refuse(call.at, format!("there is already a topic '{label}'"));
        }
        let each = args.get(1).map(|a| self.many(a)).transpose()?;
        no_more(args, 2)?;
        self.topics.push((
            call.at,
            Topic {
                name: name.to_string(),
                label,
                each,
                retries: 0,
            },
        ));
        Ok(self.topics.len() - 1)
    }

    /// `consumer(topic, { retries, atOnce, onDeadLetter }, async (row) => { ... })`.
    fn consumer(&mut self, call: &Expr) -> Read<()> {
        let how = "write `consumer(topic, { retries: 2 }, async () => { ... })`";
        let (_, args) = called(call).expect("a call");
        let [
            on,
            Expr {
                kind: ExprKind::Object(props),
                ..
            },
            Expr {
                kind: ExprKind::Function(source),
                ..
            },
        ] = args
        else {
            return refuse(call.at, how);
        };
        let topic = match &on.kind {
            ExprKind::Name(n) => match self.lookup(n) {
                Some(Named::Topic(t)) => t,
                None => return self.unknown(on.at, n),
                _ => return refuse(on.at, format!("`{n}` is not a topic")),
            },
            _ => return refuse(on.at, how),
        };
        let label = self.topics[topic].1.label.clone();
        if (self.flows.iter()).any(|f| f.consumer.as_ref().is_some_and(|c| c.0 == topic)) {
            return refuse(call.at, format!("'{label}' already has a consumer"));
        }
        if !source.is_async {
            return refuse(source.at, "a consumer is an `async` function");
        }
        let (mut retries, mut at_once, mut dead) = (None, None, None);
        for p in props {
            match (p.name.as_str(), &p.value.kind) {
                ("retries", _) => {
                    let (value, _) = self.pure(&p.value)?;
                    match self.fixed(&value) {
                        Some(Lit::Number(n)) if (0..=MAX_ROWS).contains(&n) => retries = Some(n),
                        _ => {
                            let says = format!("`retries` is a number from 0 to {MAX_ROWS}");
                            return refuse(p.at, says);
                        }
                    }
                }
                ("atOnce", _) => at_once = Some((self.at_once(p)?, p.at)),
                ("onDeadLetter", ExprKind::Function(f)) => dead = Some((**f).clone()),
                ("onDeadLetter", _) => return refuse(p.at, "write the function here: `() => ...`"),
                (other, _) => {
                    return refuse(p.at, format!("a consumer has no option `{other}`"));
                }
            }
        }
        let Some(retries) = retries else {
            return refuse(
                call.at,
                "say how many `retries` a message has before the DLQ",
            );
        };
        self.topics[topic].1.retries = retries;
        self.flows.push(PendingFlow {
            label,
            name: None,
            each: None,
            times: None,
            at_once,
            source: (**source).clone(),
            consumer: Some((topic, retries, dead)),
            at: call.at,
        });
        Ok(())
    }

    fn at_once(&mut self, p: &Prop) -> Read<i64> {
        let n = self.number(&p.value, "`atOnce`")?;
        match n > MAX_ROWS {
            true => refuse(p.at, format!("at most {MAX_ROWS}")),
            false => Ok(n),
        }
    }

    /// `swap(name, other)`: with this mutant, `name` is `other`.
    fn swap(&mut self, mutant: MutantId, call: &Expr) -> Read<()> {
        let (_, args) = called(call).expect("a call");
        let [what, other] = args else {
            return refuse(call.at, "write `swap(name, other)`");
        };
        let named = match &what.kind {
            ExprKind::Name(n) => match self.lookup(n) {
                None => return self.unknown(what.at, n),
                Some(found) => {
                    self.swapped.push((what.at, n.clone(), found.clone()));
                    Some(found)
                }
            },
            _ => None,
        };
        let twice = "this mutant already swaps it";
        match named {
            Some(Named::Function(f) | Named::Provider(f, _)) => {
                let ExprKind::Function(source) = &other.kind else {
                    return refuse(
                        other.at,
                        "write the function that takes its place here, whole, and not its name: \
                         `() => ...`, or `async () => { ... }` when the real one is `async`",
                    );
                };
                self.function(f)?;
                let signature = &self.signatures[&f];
                let (params, gives) = (signature.params.clone(), signature.gives.clone());
                if source.is_async != signature.is_async {
                    return refuse(other.at, "both are `async`, or none is");
                }
                let (version, _, found) = self.version(source, Some(&params))?;
                let ok = match (&found, &gives) {
                    (Some(a), Some(b)) => fits(a, b),
                    (None, None) => true,
                    _ => false,
                };
                if !ok {
                    let say = |t: &Option<Type>| {
                        t.as_ref()
                            .map_or("nothing".into(), |t| describe(t, &self.entities))
                    };
                    return refuse(
                        other.at,
                        format!(
                            "this gives {}, and the real one gives {}",
                            say(&found),
                            say(&gives)
                        ),
                    );
                }
                let mut uses = Uses::default();
                uses.code(&version.code);
                if self.reach(uses).functions.contains(&f) {
                    return refuse(other.at, CIRCLE);
                }
                let function = self.functions.get_mut(&f).expect("it was read");
                // Whoever calls it was read as a caller of something that changes nothing.
                if matches!(function.real.code, Code::Value(_))
                    && matches!(version.code, Code::Steps(_))
                {
                    return refuse(
                        other.at,
                        "the real one is one expression, so this one has to be too: `() => ...`",
                    );
                }
                if function.swaps.iter().any(|(m, _)| *m == mutant) {
                    return refuse(what.at, twice);
                }
                function.swaps.push((mutant, version));
                Ok(())
            }
            Some(Named::Const(c)) => {
                let (value, ty) = self.start(other)?;
                let Some(both) = either(&self.constant_types[c], &ty) else {
                    let real = describe(&self.constant_types[c], &self.entities);
                    return refuse(other.at, format!("the real one is {real}"));
                };
                let mut uses = Uses::default();
                uses.value(&value);
                if self.reach(uses).constants.contains(&c) {
                    return refuse(other.at, CIRCLE);
                }
                if self.fixed_uses.borrow().contains(&c) {
                    return refuse(
                        what.at,
                        "this constant also gives a name, a text, `times` or how many rows there \
                         are, which are the same with any mutant. Use another constant there",
                    );
                }
                if both != self.constant_types[c] {
                    // Who was read before knows only the words it had.
                    let used = (0..self.constants.len())
                        .map(|other| self.uses_of_constant(other))
                        .chain(self.functions.keys().map(|f| self.uses_of_function(*f)))
                        .chain(self.starts.iter().map(|(_, start)| {
                            let mut uses = Uses::default();
                            uses.value(start);
                            uses
                        }))
                        .any(|uses| uses.constants.iter().any(|(used, _)| *used == c));
                    if used {
                        return refuse(
                            what.at,
                            "what uses this constant was read with the words it has: swap that, \
                             or give it one of the same words",
                        );
                    }
                }
                self.constant_types[c] = both;
                let constant = &mut self.constants[c];
                if constant.swaps.iter().any(|(m, _)| *m == mutant) {
                    return refuse(what.at, twice);
                }
                constant.swaps.push((mutant, value));
                Ok(())
            }
            Some(Named::Flow(_)) => refuse(
                what.at,
                "a mutant swaps a piece of a flow, and never the whole of it. Put the lines that \
                 change in a function, `const debit = async () => { ... }`, call it in the flow, and \
                 swap that one",
            ),
            _ => refuse(
                what.at,
                "`swap` takes the name of a function or of a constant of this file. To change some \
                 lines of a flow, put them in a function and swap it. For a status or a field, use \
                 `const bug = mutant('...', '...')` and `if (bug)` in the flow",
            ),
        }
    }

    fn flow(&mut self, call: &Expr) -> Read<usize> {
        let (_, args) = called(call).expect("a call");
        let label = self.text(args.first(), call, "the name")?;
        if self.flows.iter().any(|f| f.label == label) {
            return refuse(call.at, format!("there is already a flow '{label}'"));
        }
        let Some((
            Expr {
                kind: ExprKind::Function(source),
                ..
            },
            middle,
        )) = args[1..].split_last()
        else {
            return refuse(
                call.at,
                "a flow ends with its function: `flow('pay', async () => { ... })`",
            );
        };
        if !source.is_async {
            return refuse(source.at, "a flow is an `async` function");
        }
        let (mut each, mut times, mut at_once) = (None, None, None);
        for (i, a) in middle.iter().enumerate() {
            match &a.kind {
                ExprKind::Object(props) if i + 1 == middle.len() => {
                    for p in props {
                        match p.name.as_str() {
                            "times" => times = Some(self.number(&p.value, "`times`")?),
                            "atOnce" => {
                                let n = self.at_once(p)?;
                                at_once = Some((n, p.at));
                            }
                            other => {
                                return refuse(p.at, format!("a flow has no option `{other}`"));
                            }
                        }
                    }
                }
                _ if i == 0 => each = Some(self.many(a)?),
                _ => {
                    return refuse(
                        a.at,
                        "write `flow(name, rows, { times }, async (row) => ...)`",
                    );
                }
            }
        }
        self.flows.push(PendingFlow {
            label,
            name: None,
            each,
            times,
            at_once,
            source: (**source).clone(),
            consumer: None,
            at: call.at,
        });
        Ok(self.flows.len() - 1)
    }

    /// `provider('bank', () => { ... })`: what it does, and what it answers.
    fn provider(&mut self, call: &Expr) -> Read<Named> {
        let (_, args) = called(call).expect("a call");
        let label = self.text(args.first(), call, "the name")?;
        let [
            _,
            Expr {
                kind: ExprKind::Function(source),
                ..
            },
        ] = args
        else {
            return refuse(
                call.at,
                "write `provider('bank', () => { ... })` here, or `await provider('paid', \
                 'refused')` in the flow",
            );
        };
        if source.is_async || !source.params.is_empty() {
            return refuse(
                source.at,
                "a provider is a function that takes and waits for nothing",
            );
        }
        let id = self.add_function((**source).clone());
        self.providers.push(id);
        Ok(Named::Provider(id, label))
    }

    /// `{ within: '90s' }`, in seconds.
    fn within(&mut self, options: &Expr) -> Read<u64> {
        const WRITE: &str = "write how long to wait: `{ within: '90s' }`, or `'5m'`";
        let ExprKind::Object(props) = &options.kind else {
            return refuse(options.at, WRITE);
        };
        let [only] = props.as_slice() else {
            return refuse(options.at, WRITE);
        };
        if only.name != "within" {
            return refuse(only.at, format!("`until` has no option `{}`", only.name));
        }
        let text = self.text(Some(&only.value), options, "how long to wait")?;
        let unit = text.trim_start_matches(|c: char| c.is_ascii_digit());
        let one = match unit {
            "s" => Some(1),
            "m" => Some(60),
            _ => None,
        };
        let number = text[..text.len() - unit.len()].parse::<u64>().ok();
        match number.zip(one).and_then(|(n, one)| n.checked_mul(one)) {
            // What a clock can add to now.
            Some(seconds @ 1..=86_400) => Ok(seconds),
            _ => refuse(only.value.at, WRITE),
        }
    }

    /// `limits({ states: 40_000_000, memoryMb: 16_000 })`
    fn limits(&mut self, call: &Expr) -> Read<()> {
        const WRITE: &str = "write `limits({ states: 40_000_000, memoryMb: 16_000 })`";
        let (_, args) = called(call).expect("a call");
        if self.limits.is_some() {
            return refuse(call.at, "`limits` is here twice");
        }
        let [
            Expr {
                kind: ExprKind::Object(props),
                ..
            },
        ] = args
        else {
            return refuse(call.at, WRITE);
        };
        let mut limits = Limits::default();
        for p in props {
            let limit = match p.name.as_str() {
                "states" => &mut limits.states,
                "memoryMb" => &mut limits.memory_mb,
                other => return refuse(p.at, format!("`limits` has no option `{other}`")),
            };
            match p.value.kind {
                ExprKind::Number(n @ 1..) => *limit = Some(n.unsigned_abs()),
                _ => return refuse(p.value.at, "this is a whole number, 1 or more"),
            }
        }
        if props.is_empty() {
            return refuse(call.at, WRITE);
        }
        self.limits = Some(limits);
        Ok(())
    }

    fn crashes(&mut self, call: &Expr) -> Read<()> {
        let (_, args) = called(call).expect("a call");
        if self.crashes.is_some() {
            return refuse(call.at, "`crashes` is here twice");
        }
        let Some(times) = args.first() else {
            return refuse(call.at, "say how many times: `crashes(1)`");
        };
        let times = self.number(times, "how many times")?;
        let mut during_provider = Value::Lit(Lit::Bool(false));
        match args.get(1) {
            Some(Expr {
                kind: ExprKind::Object(props),
                ..
            }) => {
                for p in props {
                    if p.name != "duringProvider" {
                        return refuse(p.at, format!("`crashes` has no option `{}`", p.name));
                    }
                    let (value, ty) = self.start(&p.value)?;
                    if ty != Type::Bool {
                        return refuse(p.value.at, "this is `true` or `false`");
                    }
                    during_provider = value;
                }
            }
            Some(e) => return refuse(e.at, "write `{ duringProvider: true }`"),
            None => {}
        }
        no_more(args, 2)?;
        self.crashes = Some(Crashes {
            at: call.at,
            times,
            during_provider,
        });
        Ok(())
    }

    fn many(&mut self, e: &Expr) -> Read<EntityId> {
        if let ExprKind::Name(n) = &e.kind {
            match self.lookup(n) {
                Some(Named::Entity(id)) if self.entities[id].rows.is_some() => return Ok(id),
                None => return self.unknown(e.at, n),
                _ => {}
            }
        }
        refuse(e.at, "this has to be a `many`")
    }

    fn finish(mut self, later: Vec<Expr>) -> Read<Program> {
        for f in 0..self.sources.len() {
            self.function(f)?;
        }
        for (at, value) in &self.starts {
            self.must_be_fixed(*at, value)?;
        }
        for f in &self.providers {
            if self.signatures[f].gives.is_none() {
                return refuse(
                    self.sources[*f].at,
                    "a provider answers something: `return oneOf('paid', 'refused')`",
                );
            }
        }
        let mut flows: Vec<Flow> = Vec::new();
        for f in std::mem::take(&mut self.flows) {
            flows.push(self.flow_body(f)?);
        }
        for (t, (at, topic)) in self.topics.iter().enumerate() {
            let of = |f: &Flow| f.consumer.as_ref().is_some_and(|c| c.topic == t);
            if !flows.iter().any(of) {
                return refuse(
                    *at,
                    format!(
                        "nobody reads the topic '{}': write a `consumer`",
                        topic.label
                    ),
                );
            }
        }
        for ty in std::mem::take(&mut self.aliases) {
            self.type_of(&ty)?;
        }
        for call in &later {
            match self.word_called(call) {
                Some("never") => self.never(call)?,
                Some("crashes") => self.crashes(call)?,
                Some("limits") => self.limits(call)?,
                Some("combined") => self.combined(call)?,
                Some("answers") => self.stand_in(call)?,
                Some("setup") => {
                    let (_, args) = called(call).expect("a call");
                    let file = self.text(args.first(), call, "the file")?;
                    no_more(args, 1)?;
                    self.files.push((call.at, file));
                }
                Some("scenario" | "regression") => self.scenario(call, &flows)?,
                Some("service") => {
                    let (_, args) = called(call).expect("a call");
                    if args.is_empty() {
                        return refuse(call.at, "name the service");
                    }
                    for a in args {
                        let name = self.text(Some(a), call, "a service")?;
                        if self.services.contains(&name) {
                            return refuse(a.at, "this service is here twice");
                        }
                        self.services.push(name);
                    }
                }
                Some(READ_FROM) => self.read_from(call)?,
                Some("trigger") => self.trigger(call, &mut flows)?,
                Some(word) => {
                    return refuse(
                        call.at,
                        format!("`{word}` does not belong at the top of a flow file"),
                    );
                }
                None => {
                    let (callee, _) = called(call).expect("a call");
                    if let ExprKind::Name(n) = &callee.kind
                        && self.lookup(n).is_none()
                    {
                        return self.unknown(callee.at, n);
                    }
                    return refuse(call.at, "nothing runs here: this call does nothing");
                }
            }
        }
        for (m, breaks) in std::mem::take(&mut self.breaks).into_iter().enumerate() {
            for (at, sentence) in breaks {
                let Some(rule) = self.nevers.iter().position(|n| n.label == sentence) else {
                    return refuse(at, format!("there is no `never('{sentence}', ...)`"));
                };
                if self.mutants[m].breaks.contains(&rule) {
                    return refuse(at, "this rule is here twice");
                }
                self.mutants[m].breaks.push(rule);
            }
        }
        if self.nevers.is_empty() {
            return Err(super::ast::Refusal {
                at: None,
                message: "there is no `never`, so nothing would be checked".into(),
            });
        }
        if flows.is_empty() {
            return Err(super::ast::Refusal {
                at: None,
                message: "there is no `flow`, so nothing ever happens".into(),
            });
        }
        for (at, name) in &self.fakes {
            if !self.stand_ins.iter().any(|s| s.name == *name) {
                return refuse(
                    *at,
                    format!("say which provider it stands for: `answers(charge, '{name}')`"),
                );
            }
        }
        self.check_throws(&flows)?;
        self.check_sizes(&flows)?;
        let mut steps = Uses::default();
        flows.iter().for_each(|f| steps.flow(f));
        for f in self.reach(steps).functions {
            for (mutant, _) in &self.functions[&f].swaps {
                self.mutants[*mutant].swaps_steps = true;
            }
        }
        let warnings = self.unused(&flows)?;
        let functions = (0..self.sources.len())
            .map(|f| self.functions.remove(&f).expect("every function was read"))
            .collect();
        Ok(Program {
            limits: self.limits,
            entities: self.entities,
            constants: self.constants,
            functions,
            mutants: self.mutants,
            flows,
            topics: self.topics.into_iter().map(|(_, t)| t).collect(),
            nevers: self.nevers,
            crashes: self.crashes,
            scenarios: self.scenarios,
            stand_ins: self.stand_ins,
            services: self.services,
            readings: self.readings,
            files: self.files,
            is_param: self.locals.iter().map(|l| l.is_param).collect(),
            locals: self.locals.into_iter().map(|l| l.name).collect(),
            running: self.running,
            warnings,
        })
    }

    /// What only a consumer may do, and who may not throw.
    fn check_throws(&self, flows: &[Flow]) -> Read<()> {
        for f in flows.iter().filter(|f| f.consumer.is_none()) {
            let mut uses = Uses::default();
            uses.flow(f);
            if self.reach(uses).of_consumer {
                return refuse(
                    f.at,
                    "this flow gets to a `defer` or a `lastTry()`, and only a `consumer` has a \
                     message to put off or to try again",
                );
            }
        }
        let mut outside: Vec<(At, &Value)> = self.nevers.iter().map(|n| (n.at, &n.is)).collect();
        outside.extend(self.starts.iter().map(|(at, v)| (*at, v)));
        for scene in self.scenarios.iter().flat_map(|s| &s.steps) {
            if let SceneKind::Until(is, _) | SceneKind::Expect { is, .. } = &scene.kind {
                outside.push((scene.at, is));
            }
        }
        for (at, value) in outside {
            let mut uses = Uses::default();
            uses.value(value);
            if self.reach(uses).of_consumer {
                return refuse(at, "only a `consumer` has a last try");
            }
        }
        for f in &self.providers {
            let all = self.reach(self.uses_of_function(*f));
            if all.throws || all.of_consumer {
                return refuse(self.sources[*f].at, "a provider answers: it does not throw");
            }
        }
        for dead in flows.iter().filter_map(|f| f.consumer.as_ref()) {
            let Some(version) = &dead.dead_letter else {
                continue;
            };
            let mut uses = Uses::default();
            uses.code(&version.code);
            let all = self.reach(uses);
            if all.throws || all.of_consumer {
                let at = self.topics[dead.topic].0;
                return refuse(
                    at,
                    "`onDeadLetter` of this topic does not throw nor try again",
                );
            }
        }
        Ok(())
    }

    fn never(&mut self, call: &Expr) -> Read<()> {
        let (_, args) = called(call).expect("a call");
        let label = self.text(args.first(), call, "the sentence")?;
        if self.nevers.iter().any(|n| n.label == label) {
            return refuse(call.at, format!("there is already a `never('{label}')`"));
        }
        let [_, rule] = args else {
            return refuse(call.at, "write `never('what', () => ...)`");
        };
        let is = match &rule.kind {
            ExprKind::Function(f) if f.returns.is_some() => return Self::no_return_type(f),
            ExprKind::Function(f) => match &f.body {
                Body::Value(v) if !f.is_async && f.params.is_empty() => {
                    self.scopes.push(HashMap::new());
                    let is = self.condition(v)?;
                    self.scopes.pop();
                    is
                }
                _ => return refuse(rule.at, "a `never` is one expression: `() => ...`"),
            },
            _ => return refuse(rule.at, "a `never` is one expression: `() => ...`"),
        };
        if !self.reads_state(&is) {
            return refuse(
                rule.at,
                "this rule reads nothing that changes, so it would say the same always",
            );
        }
        self.nevers.push(Never {
            label,
            is,
            at: call.at,
        });
        Ok(())
    }

    /// A fixed path. The model has to be able to follow it to its end.
    fn scenario(&mut self, call: &Expr, flows: &[Flow]) -> Read<()> {
        let (_, args) = called(call).expect("a call");
        let label = self.text(args.first(), call, "the name")?;
        if self.scenarios.iter().any(|s| s.label == label) {
            return refuse(call.at, format!("there is already one named '{label}'"));
        }
        let list = match args {
            [
                _,
                Expr {
                    kind: ExprKind::Function(f),
                    ..
                },
            ] => match &f.body {
                _ if f.returns.is_some() => return Self::no_return_type(f),
                Body::Block(list) if f.params.is_empty() && f.is_async && !list.is_empty() => list,
                _ => return refuse(f.at, "write the steps: `async () => { await pay('t1') }`"),
            },
            _ => return refuse(call.at, "write `scenario('name', async () => { ... })`"),
        };
        let mut steps = Vec::new();
        for s in list {
            let StmtKind::Expr(e) = &s.kind else {
                return refuse(s.at, SCENE);
            };
            let kind = self.scene(e, flows)?;
            steps.push(Scene { at: s.at, kind });
        }
        if !steps.iter().any(|s| matches!(s.kind, SceneKind::Calls(_))) {
            return refuse(call.at, "no flow begins here: `await pay('t1')`");
        }
        self.scenarios.push(Scenario {
            label,
            regression: self.word_called(call) == Some("regression"),
            at: call.at,
            steps,
        });
        Ok(())
    }

    fn scene(&mut self, e: &Expr, flows: &[Flow]) -> Read<SceneKind> {
        // `expect(value).toBe(other)` waits for nothing.
        let (step, waits) = match &e.kind {
            ExprKind::Await(step) => (&**step, true),
            _ => (e, false),
        };
        if let Some((callee, [other])) = called(step)
            && let ExprKind::Field(on, method) = &callee.kind
            && self.word_called(on) == Some("expect")
        {
            let (Some((_, [value])), false) = (called(on), waits) else {
                return refuse(e.at, EXPECT);
            };
            let (found, ty) = self.pure(value)?;
            let is = match (method.as_str(), &other.kind) {
                ("toBe", _) => {
                    let (wanted, to) = self.pure(other)?;
                    self.may_be_equal(e.at, &ty, &to)?;
                    Value::Binary(Op::Equal, Box::new(found.clone()), Box::new(wanted))
                }
                ("toBeOneOf", ExprKind::List(items)) if !items.is_empty() => {
                    let mut among = Vec::new();
                    for i in items {
                        let (wanted, to) = self.pure(i)?;
                        self.may_be_equal(i.at, &ty, &to)?;
                        among.push(wanted);
                    }
                    Value::Among(Box::new(found.clone()), among)
                }
                _ => return refuse(e.at, EXPECT),
            };
            self.changes_sometime(value.at, &is)?;
            return Ok(SceneKind::Expect { value: found, is });
        }
        if self.word_called(step) == Some("expect") {
            return refuse(e.at, EXPECT);
        }
        if !waits {
            return refuse(e.at, SCENE);
        }
        if let Some((callee, args)) = called(step)
            && let ExprKind::Field(on, method) = &callee.kind
            && let ExprKind::Name(n) = &on.kind
            && let Some(Named::Provider(f, _)) = self.lookup(n)
        {
            return match (method.as_str(), args) {
                ("called", []) => Ok(SceneKind::Called(f)),
                ("answers", [word]) => {
                    let text = self.text(Some(word), step, "the answer")?;
                    let words = self.words_of(f);
                    if words.is_empty() {
                        return refuse(on.at, NO_WORDS);
                    }
                    if !words.contains(&text) {
                        let all = quoted(&words);
                        return refuse(word.at, format!("`{n}` answers {all}, never '{text}'"));
                    }
                    Ok(SceneKind::Answers(f, text))
                }
                _ => refuse(
                    step.at,
                    format!("write `await {n}.answers('...')` or `await {n}.called()`"),
                ),
            };
        }
        match self.word_called(step) {
            Some("until") => {
                let (_, args) = called(step).expect("a call");
                let (args, within) = match args {
                    [is, options] => (std::slice::from_ref(is), Some(self.within(options)?)),
                    _ => (args, None),
                };
                match self.wait_for("until", step, step, args)? {
                    (Value::Wait(w), _) => match w.kind {
                        WaitKind::Until(is) => {
                            self.changes_sometime(step.at, &is)?;
                            Ok(SceneKind::Until(is, within))
                        }
                        _ => unreachable!("it is an `until`"),
                    },
                    _ => unreachable!("it is a wait"),
                }
            }
            Some("together") => {
                let (_, calls) = called(step).expect("a call");
                if calls.len() < 2 {
                    return refuse(step.at, "`together` takes two calls or more");
                }
                let all: Read<Vec<_>> = (calls.iter())
                    .map(|c| self.start_of_flow(c, flows))
                    .collect();
                Ok(SceneKind::Calls(all?))
            }
            _ => Ok(SceneKind::Calls(vec![self.start_of_flow(step, flows)?])),
        }
    }

    fn changes_sometime(&self, at: At, is: &Value) -> Read<()> {
        if self.reads_state(is) {
            return Ok(());
        }
        refuse(at, "this reads nothing that changes, so it says nothing")
    }

    /// The words that a provider may answer, when it answers words.
    fn words_of(&self, f: FunctionId) -> Vec<String> {
        match self.signatures.get(&f).and_then(|s| s.gives.as_ref()) {
            Some(Type::Text(Words::These(words))) => words.clone(),
            _ => Vec::new(),
        }
    }

    /// `answers(charge, 'bank')`: `providers/bank.ts` stands for the provider in
    /// a test. With modes, a program that is not of anabasis does.
    fn stand_in(&mut self, call: &Expr) -> Read<()> {
        let (_, args) = called(call).expect("a call");
        let Some(ExprKind::Name(n)) = args.first().map(|a| &a.kind) else {
            return refuse(call.at, "write `answers(charge, 'bank')`");
        };
        let f = match self.lookup(n) {
            Some(Named::Provider(f, _)) => f,
            None => return self.unknown(args[0].at, n),
            _ => return refuse(args[0].at, format!("`{n}` is not a provider of this file")),
        };
        let name = self.text(args.get(1), call, "the name of what stands for it")?;
        if name.contains(['/', '\\', '.']) {
            return refuse(
                args[1].at,
                "write only the name: `providers/bank.ts` is 'bank'",
            );
        }
        if self.stand_ins.iter().any(|s| s.name == name) {
            return refuse(call.at, format!("'{name}' already stands for a provider"));
        }
        if self.stand_ins.iter().any(|s| s.provider == f) {
            return refuse(call.at, format!("something already stands for `{n}`"));
        }
        let mut words = self.words_of(f);
        if words.is_empty() {
            return refuse(args[0].at, NO_WORDS);
        }
        let has_modes = match args.get(2) {
            None => false,
            Some(Expr {
                kind: ExprKind::Object(props),
                ..
            }) => {
                for p in props {
                    if !words.contains(&p.name) {
                        let all = quoted(&words);
                        return refuse(p.at, format!("`{n}` answers {all}, never '{}'", p.name));
                    }
                    self.text(Some(&p.value), call, "the mode")?;
                }
                words.retain(|w| !props.iter().any(|p| p.name == *w));
                if let Some(missing) = words.first() {
                    return refuse(args[2].at, format!("the mode of '{missing}' is missing"));
                }
                true
            }
            Some(e) => return refuse(e.at, "write the mode of each answer: `{ paid: 'default' }`"),
        };
        no_more(args, 3)?;
        self.stand_ins.push(StandIn {
            at: call.at,
            provider: f,
            name,
            words,
            has_modes,
        });
        Ok(())
    }

    fn start_of_flow(&mut self, step: &Expr, flows: &[Flow]) -> Read<(usize, Option<String>)> {
        let flow = called(step).and_then(|(callee, args)| match &callee.kind {
            ExprKind::Name(n) => match self.lookup(n) {
                Some(Named::Flow(f)) => Some((f, args)),
                _ => None,
            },
            _ => None,
        });
        let Some((f, args)) = flow else {
            return refuse(step.at, SCENE);
        };
        let flow = &flows[f];
        match (flow.each, args) {
            (None, []) => Ok((f, None)),
            (None, _) => refuse(step.at, format!("'{}' is not about a row", flow.label)),
            (Some(e), [id]) => {
                let text = self.text(Some(id), step, "the id")?;
                let rows = self.entities[e].rows.as_ref().expect("a many");
                if rows.contains(&text) {
                    return Ok((f, Some(text)));
                }
                refuse(
                    id.at,
                    format!("there is no '{text}'. The ids are {}", quoted(rows)),
                )
            }
            (Some(_), _) => refuse(step.at, "say which row: `await open('t1')`"),
        }
    }

    /// Where something is in the service. `check` does not read it, so it only
    /// has to name what exists.
    fn read_from(&mut self, call: &Expr) -> Read<()> {
        let (_, args) = called(call).expect("a call");
        let (thing, source, how) = match args {
            [t, s] => (t, s, None),
            [t, s, h] => (t, s, Some(h)),
            _ => {
                return refuse(
                    call.at,
                    format!("write `{READ_FROM}(wallet, GET('/state'))`"),
                );
            }
        };
        let entity = match &thing.kind {
            ExprKind::Name(n) => match self.lookup(n) {
                Some(Named::Entity(e)) => Some(e),
                Some(Named::Topic(_)) => None,
                None => return self.unknown(thing.at, n),
                _ => {
                    return refuse(
                        thing.at,
                        "only a `one`, a `many` or a topic is read somewhere",
                    );
                }
            },
            _ => {
                return refuse(
                    thing.at,
                    "only a `one`, a `many` or a topic is read somewhere",
                );
            }
        };
        let (word, parts) = (self.word_called(source), called(source).map(|c| c.1));
        let from = match (word, parts) {
            (Some("GET"), Some([path, rest @ ..])) if rest.len() < 2 => Origin::Route {
                path: self.text(Some(path), source, "the path")?,
                who: self.who_asks(source, rest.first())?,
            },
            (Some("table"), Some([name, condition])) => Origin::Table {
                name: self.text(Some(name), source, "the table")?,
                condition: self.text(Some(condition), source, "the condition")?,
            },
            (Some("fake"), Some([name])) => {
                let name = self.text(Some(name), source, "the name")?;
                self.fakes.push((source.at, name.clone()));
                Origin::Fake(name)
            }
            _ => {
                return refuse(
                    source.at,
                    "write `GET('/path')`, `table('name', 'condition')` or `fake('bank')`",
                );
            }
        };
        let fields = match how {
            Some(Expr {
                kind: ExprKind::Object(props),
                ..
            }) => {
                let mut named = Vec::new();
                for p in props {
                    let place = self.text(Some(&p.value), call, "where the field is")?;
                    match entity {
                        Some(e) => {
                            let fields = &self.entities[e].fields;
                            let Some(f) = fields.iter().position(|f| f.name == p.name) else {
                                return self.no_field(p.at, e, &p.name);
                            };
                            named.push((f, place));
                        }
                        None if p.name != "level" => {
                            return refuse(p.at, "of a message only its `level` is read: its try");
                        }
                        None => {}
                    }
                }
                Places::Named(named)
            }
            Some(e) => Places::Pattern(self.text(Some(e), call, "where the fields are")?),
            None => Places::Same,
        };
        if let Some(e) = entity {
            self.check_reading(source.at, e, &from, &fields)?;
        }
        self.readings.push(Reading {
            at: call.at,
            of: entity,
            from,
            fields,
        });
        Ok(())
    }

    /// Each row of a `many` has a place of its own, and each field only one.
    fn check_reading(&self, at: At, e: EntityId, from: &Origin, fields: &Places) -> Read<()> {
        let has_id = |t: &str| t.contains("{id}");
        let says_row = match (from, fields) {
            (Origin::Route { path, .. }, _) if has_id(path) => true,
            (Origin::Route { .. }, Places::Pattern(p)) => has_id(p),
            (Origin::Route { .. }, Places::Named(all)) => all.iter().all(|(_, p)| has_id(p)),
            (Origin::Route { .. }, Places::Same) => false,
            (Origin::Table { condition, .. }, _) => has_id(condition),
            // It is refused below.
            (Origin::Fake(_), _) => true,
        };
        if self.entities[e].rows.is_some() && !says_row {
            return refuse(
                at,
                match from {
                    Origin::Table { .. } => "say which row it is: `table('orders', 'id = {id}')`",
                    _ => {
                        "say where each row is: `GET('/orders/{id}')`, or \
                         `readFrom(orders, GET('/state'), '{field}.{id}')`"
                    }
                },
            );
        }
        if let Origin::Table { condition, .. } = from
            && (id_in_quotes(condition)
                || matches!(fields, Places::Named(all) if all.iter().any(|(_, p)| id_in_quotes(p))))
        {
            return refuse(at, OUT_OF_QUOTES);
        }
        if let Origin::Fake(_) = from
            && self.entities[e].rows.is_some()
        {
            return refuse(
                at,
                "a stand-in counts its calls in all, so it is only read for a `one`",
            );
        }
        if let Places::Pattern(p) = fields
            && !p.contains("{field}")
        {
            return refuse(at, "say where the field goes in it: `'data.{field}'`");
        }
        for other in self.readings.iter().filter(|r| r.of == Some(e)) {
            let twice = match (&other.fields, fields) {
                (Places::Named(a), Places::Named(b)) => (b.iter())
                    .find(|(f, _)| a.iter().any(|(g, _)| f == g))
                    .map(|(f, _)| self.entities[e].fields[*f].name.clone()),
                // What says where some fields are goes before what has the others.
                (Places::Named(_), _) | (_, Places::Named(_)) => None,
                _ => Some("every field".into()),
            };
            if let Some(what) = twice {
                return refuse(at, format!("{what} is already read from another place"));
            }
        }
        Ok(())
    }

    // ---- functions ----

    /// Reads a function the first time that something needs it.
    fn function(&mut self, id: FunctionId) -> Read<()> {
        if self.functions.contains_key(&id) {
            return Ok(());
        }
        let source = self.sources[id].clone();
        if self.reading.contains(&id) {
            return refuse(source.at, "a function that calls itself is not supported");
        }
        self.reading.push(id);
        let (version, params, gives) = self.version(&source, None)?;
        self.reading.pop();
        self.signatures.insert(
            id,
            Signature {
                is_async: source.is_async,
                source,
                params,
                gives,
            },
        );
        self.functions.insert(
            id,
            Function {
                real: version,
                swaps: Vec::new(),
            },
        );
        Ok(())
    }

    /// One body with its parameters. `given` are the types that the parameters
    /// have when the body does not say them.
    fn version(
        &mut self,
        source: &Source,
        given: Option<&[Type]>,
    ) -> Read<(Version, Vec<Type>, Option<Type>)> {
        // The body sees the names of the file, not those of who calls it.
        let scopes = std::mem::replace(&mut self.scopes, vec![HashMap::new()]);
        let returns = std::mem::take(&mut self.returns);
        if let Some(given) = given
            && source.params.len() > given.len()
        {
            return refuse(source.at, "it has more parameters than the real one");
        }
        let (mut params, mut types) = (Vec::new(), Vec::new());
        for (i, p) in source.params.iter().enumerate() {
            let expected = given.map(|g| &g[i]);
            let ty = match (&p.ty, expected) {
                (Some(t), expected) => {
                    let ty = self.type_of(t)?;
                    if expected.is_some_and(|e| !fits(e, &ty)) {
                        return refuse(p.at, "the real one has another type here");
                    }
                    ty
                }
                (None, Some(e)) => e.clone(),
                (None, None) => {
                    return refuse(
                        p.at,
                        format!(
                            "say the type of `{0}`: `{0}: number`, or `{0}: Each<typeof rows>`",
                            p.name
                        ),
                    );
                }
            };
            let id = self.local(p.at, &p.name, ty.clone(), true)?;
            self.locals[id].is_param = true;
            params.push(id);
            types.push(ty);
        }
        let (code, gives) = match &source.body {
            Body::Value(e) => self.short_body(e)?,
            Body::Block(list) => {
                let steps = self.steps(list, Place::Function)?;
                let gives = self.given_back(source.at, &steps)?;
                (Code::Steps(steps), gives)
            }
        };
        let gives = match &source.returns {
            Some(t) => self.declared_return(t, source.is_async, gives)?,
            None => gives,
        };
        self.scopes = scopes;
        self.returns = returns;
        Ok((Version { params, code }, types, gives))
    }

    /// `() => expression`. A call to a function that changes something is a step.
    fn short_body(&mut self, e: &Expr) -> Read<(Code, Option<Type>)> {
        if let Some((value, gives)) = self.effect(e)? {
            let step = match gives {
                Some(_) => Step::Return(Some(value)),
                None => Step::Do(value),
            };
            return Ok((Code::Steps(vec![step]), gives));
        }
        let (value, ty) = self.value(e, Position::Whole)?;
        if value.is_choice() {
            return Ok((Code::Steps(vec![Step::Return(Some(value))]), Some(ty)));
        }
        Ok((Code::Value(value), Some(ty)))
    }

    /// The type that the `return`s of a body give, which has to be the same in every path.
    fn given_back(&mut self, at: At, steps: &[Step]) -> Read<Option<Type>> {
        let returns = std::mem::take(&mut self.returns);
        let mut all: Option<Type> = None;
        for (at, ty) in &returns {
            all = match (all, ty) {
                (None, ty) => ty.clone(),
                (Some(a), Some(b)) => match either(&a, b) {
                    Some(t) => Some(t),
                    None => {
                        return refuse(
                            *at,
                            format!(
                                "this gives {}, and another `return` gives {}",
                                describe(b, &self.entities),
                                describe(&a, &self.entities)
                            ),
                        );
                    }
                },
                (a, None) => a,
            };
        }
        let silent = returns.iter().find(|(_, t)| t.is_none()).map(|(at, _)| *at);
        if all.is_some() && (silent.is_some() || !always_ends(steps)) {
            return refuse(
                silent.unwrap_or(at),
                "this function gives a value in one path and nothing in another",
            );
        }
        Ok(all)
    }

    /// What a function says that it gives, which the body has to fit.
    fn declared_return(
        &mut self,
        t: &TypeExpr,
        is_async: bool,
        gives: Option<Type>,
    ) -> Read<Option<Type>> {
        let inner = match (&t.kind, is_async) {
            (TypeKind::Promise(inner), true) => inner,
            (_, true) => return refuse(t.at, "an `async` function gives a `Promise<...>`"),
            _ => t,
        };
        let says = match &inner.kind {
            TypeKind::Nothing => None,
            _ => Some(self.type_of(inner)?),
        };
        let ok = match (&gives, &says) {
            (None, None) => true,
            (Some(g), Some(s)) => fits(g, s),
            _ => false,
        };
        if ok {
            return Ok(says);
        }
        let found = gives.map_or("nothing".into(), |g| describe(&g, &self.entities));
        refuse(t.at, format!("the function gives {found}"))
    }

    /// Functions that anabasis calls: what they give is known.
    fn no_return_type(f: &Source) -> Read<()> {
        match &f.returns {
            Some(t) => refuse(
                t.at,
                "leave the type out: what this function gives is known",
            ),
            None => Ok(()),
        }
    }

    fn type_of(&mut self, t: &TypeExpr) -> Read<Type> {
        match &t.kind {
            TypeKind::Number => Ok(Type::Number),
            TypeKind::Boolean => Ok(Type::Bool),
            TypeKind::Text => Ok(Type::Text(Words::Any)),
            TypeKind::Word(w) => Ok(Type::Text(Words::These(vec![w.clone()]))),
            TypeKind::Union(all) => {
                let mut out: Option<Type> = None;
                for one in all {
                    let ty = self.type_of(one)?;
                    out = match out {
                        None => Some(ty),
                        Some(before) => match either(&before, &ty) {
                            Some(both) => Some(both),
                            None => return refuse(one.at, "a value has one type only"),
                        },
                    };
                }
                Ok(out.expect("a union has members"))
            }
            TypeKind::Each(rows) => {
                if !matches!(self.names.get("Each"), Some(Named::Word(_))) {
                    return self.unknown(t.at, "Each");
                }
                let e = Expr {
                    at: t.at,
                    kind: ExprKind::Name(rows.clone()),
                };
                Ok(Type::Row(self.many(&e)?))
            }
            TypeKind::Alias(name) if self.alias_types.contains_key(name) => {
                Ok(self.alias_types[name].clone())
            }
            TypeKind::Alias(name) => match self.names.get(name).cloned() {
                Some(Named::Type(ty)) => {
                    // An alias of itself would never end.
                    let this = self.names.remove(name).expect("it is there");
                    let found = self.type_of(&ty);
                    self.names.insert(name.clone(), this);
                    let found = found?;
                    self.alias_types.insert(name.clone(), found.clone());
                    Ok(found)
                }
                _ => refuse(
                    t.at,
                    format!("this file does not declare the type `{name}`"),
                ),
            },
            TypeKind::Nothing | TypeKind::Promise(_) => {
                refuse(t.at, "this is not the type of a value")
            }
        }
    }

    fn flow_body(&mut self, f: PendingFlow) -> Read<Flow> {
        Self::no_return_type(&f.source)?;
        self.scopes = vec![HashMap::new()];
        self.returns.clear();
        let about = match &f.consumer {
            Some((topic, ..)) => self.topics[*topic].1.each,
            None => f.each,
        };
        let row = match (f.source.params.as_slice(), about) {
            ([], Some(_)) if f.consumer.is_some() => {
                return refuse(
                    f.source.at,
                    "the messages of this topic are about a row: take it, `async (row) => ...`",
                );
            }
            ([], _) => None,
            ([p], Some(e)) => {
                if let Some(t) = &p.ty
                    && self.type_of(t)? != Type::Row(e)
                {
                    return refuse(t.at, "it is about a row of its `many`");
                }
                let id = self.local(p.at, &p.name, Type::Row(e), false)?;
                self.locals[id].is_param = true;
                Some(id)
            }
            ([p], None) if f.consumer.is_some() => {
                return refuse(
                    p.at,
                    "the messages of this topic are about nothing: say of what, `topic('name', rows)`",
                );
            }
            ([p], None) => {
                return refuse(
                    p.at,
                    "this flow is not about a row: say which, `flow('name', rows, async (row) => ...)`",
                );
            }
            ([_, p, ..], _) => return refuse(p.at, "a flow has one parameter, its row"),
        };
        let Body::Block(list) = &f.source.body else {
            return refuse(
                f.source.at,
                "write the flow in a block: `async () => { ... }`",
            );
        };
        if f.consumer.is_some() {
            return self.consumer_body(&f, row, list);
        }
        let begins = "a flow begins with what starts it: `await POST('/path')`, `webhook(...)`, \
                      `clock(...)` or `someone(...)`";
        let Some((first, rest)) = list.split_first() else {
            return refuse(f.source.at, begins);
        };
        let starts = |r: &Self, call: &Expr| {
            r.word_called(call)
                .filter(|w| REQUESTS.contains(w) || EVENTS.contains(w))
        };
        let (start, word) = match &first.kind {
            StmtKind::Expr(Expr {
                kind: ExprKind::Await(call),
                ..
            }) => match starts(self, call) {
                Some(word) => (call, word),
                None => return refuse(first.at, begins),
            },
            StmtKind::Expr(call) if starts(self, call).is_some() => {
                return refuse(call.at, "wait for it: `await POST(...)`");
            }
            _ => return refuse(first.at, begins),
        };
        let begins = match word {
            "clock" => Start::Clock,
            w if REQUESTS.contains(&w) => Start::Request,
            _ => Start::Event,
        };
        let (mut trigger, mut passes) = (None, None);
        let place = if REQUESTS.contains(&word) {
            trigger = Some(Trigger::Request(self.request(word, start)?));
            Place::Request
        } else {
            let what = self.event(start)?;
            passes = (begins == Start::Clock).then_some(what);
            Place::Flow
        };
        let steps = self.steps(rest, place)?;
        if let Some((at, _)) = self.returns.iter().find(|(_, t)| t.is_some()) {
            return refuse(*at, "nobody gets what a flow returns: use `return` alone");
        }
        self.scopes.clear();
        Ok(Flow {
            label: f.label,
            each: f.each,
            times: f.times,
            row,
            at_once: f.at_once,
            consumer: None,
            steps,
            start: begins,
            name: f.name,
            trigger,
            passes,
            at: start.at,
        })
    }

    fn consumer_body(
        &mut self,
        f: &PendingFlow,
        row: Option<LocalId>,
        list: &[Stmt],
    ) -> Read<Flow> {
        let (topic, retries, dead) = f.consumer.as_ref().expect("a consumer");
        let each = self.topics[*topic].1.each;
        // Not reading the message yet is the same as waiting with it in hand.
        let first = list.first().and_then(|s| match &s.kind {
            StmtKind::Expr(e) => Some(e),
            _ => None,
        });
        let until = first.filter(|e| match &e.kind {
            ExprKind::Await(call) => self.word_called(call) == Some("until"),
            _ => false,
        });
        let (when, rest) = match until {
            Some(e) => match self.effect(e)? {
                Some((Value::Wait(w), _)) => match w.kind {
                    WaitKind::Until(is) => (Some(is), &list[1..]),
                    _ => unreachable!("it is an `until`"),
                },
                _ => unreachable!("it is a wait"),
            },
            None => (None, list),
        };
        let steps = self.steps(rest, Place::Flow)?;
        if let Some((at, _)) = self.returns.iter().find(|(_, t)| t.is_some()) {
            return refuse(
                *at,
                "nobody gets what a consumer returns: use `return` alone",
            );
        }
        self.scopes.clear();
        let dead_letter = match dead {
            Some(source) if source.is_async => {
                return refuse(source.at, "`onDeadLetter` does not wait: leave `async` out");
            }
            Some(source) => {
                Self::no_return_type(source)?;
                let given: Vec<_> = each.map(Type::Row).into_iter().collect();
                let (version, _, gives) = self.version(source, Some(&given))?;
                if gives.is_some() {
                    return refuse(
                        source.at,
                        "nobody gets what `onDeadLetter` gives: it only changes things",
                    );
                }
                Some(version)
            }
            None => None,
        };
        Ok(Flow {
            label: f.label.clone(),
            each: None,
            times: None,
            row,
            at_once: f.at_once,
            steps,
            consumer: Some(Consumer {
                topic: *topic,
                retries: *retries,
                when,
                dead_letter,
            }),
            start: Start::Message,
            name: None,
            trigger: None,
            passes: None,
            at: f.at,
        })
    }

    /// `clock('10 minutes')`, `webhook('paid')` or `someone('an operator')`.
    fn event(&mut self, call: &Expr) -> Read<String> {
        let (_, args) = called(call).expect("a call");
        let what = self.text(args.first(), call, "what happens")?;
        no_more(args, 1)?;
        Ok(what)
    }

    /// `POST(path, body, options)`. The model does not use what it sends, so it
    /// only has to be something a test can send.
    fn request(&mut self, method: &'static str, call: &Expr) -> Read<Request> {
        let (_, args) = called(call).expect("a call");
        let Some(path) = args.first() else {
            return refuse(call.at, "the path is missing");
        };
        // The row may be in it: `/orders/${order}`.
        if !matches!(path.kind, ExprKind::Template(..)) {
            self.text(Some(path), call, "the path")?;
        }
        let path = self.sent(path)?;
        let body = match args.get(1) {
            Some(body) if !matches!(body.kind, ExprKind::Object(_)) => {
                return refuse(body.at, "the body is an object: `{ amount: 1 }`");
            }
            Some(body) => Some(self.sent(body)?),
            None => None,
        };
        let who = self.who_asks(call, args.get(2))?;
        no_more(args, 3)?;
        Ok(Request {
            method,
            path,
            body,
            who,
        })
    }

    /// `trigger(dispute, sql("INSERT ..."))`: how a test makes a flow begin that no request of
    /// its own does. `{id}` is the row.
    fn trigger(&mut self, call: &Expr, flows: &mut [Flow]) -> Read<()> {
        let how = "write `trigger(paid, POST('/webhooks/bank', { charge: '{id}' }))`, `trigger(paid, \
                   sql('UPDATE ...'))` or `trigger(paid, command('node', 'job.mjs', '{id}'))`";
        let (_, args) = called(call).expect("a call");
        let [on, what] = args else {
            return refuse(call.at, how);
        };
        let f = match &on.kind {
            ExprKind::Name(n) => match self.lookup(n) {
                Some(Named::Flow(f)) => f,
                None => return self.unknown(on.at, n),
                _ => return refuse(on.at, format!("`{n}` is not a flow kept in a `const`")),
            },
            _ => return refuse(on.at, how),
        };
        match flows[f].trigger {
            Some(_) if flows[f].start == Start::Request => {
                return refuse(call.at, "this flow begins with its own request");
            }
            Some(_) => return refuse(call.at, "this flow already has a trigger"),
            None => {}
        }
        let has_rows = flows[f].each.is_some();
        let (word, given) = (self.word_called(what), called(what).map(|c| c.1));
        let trigger = match (word, given) {
            (Some(method), Some(_)) if REQUESTS.contains(&method) => {
                Trigger::Request(self.request(method, what)?.with_row())
            }
            (Some("sql"), Some([text])) => {
                let sql = self.text(Some(text), what, "the statement")?;
                if id_in_quotes(&sql) {
                    return refuse(text.at, OUT_OF_QUOTES);
                }
                // Which of the two databases it is for is in the configuration.
                if anabasis_core::spec::count_sql_statements(&sql) != 1
                    && anabasis_core::spec::count_mysql_statements(&sql) != 1
                {
                    return refuse(text.at, "write one statement");
                }
                Trigger::Sql(sql)
            }
            (Some("command"), Some(all)) if !all.is_empty() => {
                let texts = all.iter().map(|a| self.text(Some(a), what, "an argument"));
                let texts: Vec<String> = texts.collect::<Read<_>>()?;
                if texts[0].contains(char::is_whitespace) || texts[0].contains("{id}") {
                    return refuse(
                        all[0].at,
                        "write each argument apart, there is no shell: `command('node', 'job.mjs')`",
                    );
                }
                Trigger::Command(texts)
            }
            _ => return refuse(what.at, how),
        };
        if !has_rows && trigger.says_id() {
            return refuse(
                what.at,
                "this flow is not about a row, so there is no `{id}`",
            );
        }
        flows[f].trigger = Some(trigger);
        Ok(())
    }

    /// Who is in front of the request, `admin.POST(...)`, or in its options.
    fn who_asks(&mut self, call: &Expr, options: Option<&Expr>) -> Read<Who> {
        let front = match called(call).map(|c| &c.0.kind) {
            Some(ExprKind::Field(who, _)) => who,
            _ => return self.who(call, options),
        };
        if let Some(extra) = options {
            return refuse(
                extra.at,
                "who asks is already in front: `as('admin', { headers: { ... } }).POST(...)`",
            );
        }
        match &front.kind {
            ExprKind::Name(n) => match self.lookup(n) {
                Some(Named::Caller(who, c)) => {
                    self.callers[c].1 = true;
                    Ok(who)
                }
                _ => self.unknown(front.at, n),
            },
            _ => self.who_is(front),
        }
    }

    /// `as('admin')`, `as('admin', { headers: { ... } })` or `as({ headers: { ... } })`
    fn who_is(&mut self, call: &Expr) -> Read<Who> {
        let how = "write `as('admin')`, or `as('admin', { headers: { ... } })`";
        let (_, args) = called(call).expect("a call");
        let (persona, options) = match args {
            [
                options @ Expr {
                    kind: ExprKind::Object(props),
                    ..
                },
            ] if !props.is_empty() => (None, Some(options)),
            [
                Expr {
                    kind: ExprKind::Object(_),
                    ..
                },
            ] => return refuse(call.at, how),
            [persona] => (Some(persona), None),
            [persona, options] => (Some(persona), Some(options)),
            _ => return refuse(call.at, how),
        };
        if let Some(ExprKind::Object(props)) = options.map(|o| &o.kind)
            && let Some(p) = props.iter().find(|p| p.name == "as")
        {
            return refuse(p.at, how);
        }
        let mut who = self.who(call, options)?;
        if let Some(persona) = persona {
            who.persona = Some(self.text(Some(persona), call, "who asks")?);
        }
        Ok(who)
    }

    /// `{ as: 'admin', headers: { ... } }`
    fn who(&mut self, call: &Expr, options: Option<&Expr>) -> Read<Who> {
        let mut who = Who::default();
        let props = match options {
            Some(Expr {
                kind: ExprKind::Object(props),
                ..
            }) => props,
            Some(e) => return refuse(e.at, "the options are an object: `{ as: 'admin' }`"),
            None => return Ok(who),
        };
        for p in props {
            match (p.name.as_str(), &p.value.kind) {
                ("as", _) => who.persona = Some(self.text(Some(&p.value), call, "who asks")?),
                ("headers", ExprKind::Object(all)) => {
                    for h in all {
                        who.headers.push((h.name.clone(), self.sent(&h.value)?));
                    }
                }
                ("headers", _) => return refuse(p.at, "write the headers as an object"),
                (other, _) => {
                    return refuse(p.at, format!("a request has no option `{other}`"));
                }
            }
        }
        Ok(who)
    }

    fn sent(&mut self, e: &Expr) -> Read<Sent> {
        match &e.kind {
            ExprKind::Object(props) => {
                let all = props
                    .iter()
                    .map(|p| Ok((p.name.clone(), self.sent(&p.value)?)));
                Ok(Sent::Object(all.collect::<Read<_>>()?))
            }
            ExprKind::List(items) => {
                let all = items.iter().map(|i| self.sent(i));
                Ok(Sent::List(all.collect::<Read<_>>()?))
            }
            ExprKind::Template(texts, values) => {
                let text = |t: &String| Sent::Fixed(Lit::Text(t.clone()));
                let mut all = vec![text(&texts[0])];
                for (value, after) in values.iter().zip(&texts[1..]) {
                    all.push(self.sent(value)?);
                    all.push(text(after));
                }
                Ok(Sent::Text(all))
            }
            _ => {
                let (value, ty) = self.pure(e)?;
                match self.fixed(&value) {
                    _ if matches!(ty, Type::Row(_)) => Ok(Sent::Row),
                    Some(fixed) => Ok(Sent::Fixed(fixed)),
                    None => refuse(e.at, "a request sends fixed values or the row of the flow"),
                }
            }
        }
    }

    // ---- steps ----

    fn block(&mut self, list: &[Stmt], place: Place) -> Read<Vec<Step>> {
        self.scopes.push(HashMap::new());
        let steps = self.steps(list, place);
        self.scopes.pop();
        steps
    }

    fn steps(&mut self, list: &[Stmt], place: Place) -> Read<Vec<Step>> {
        let mut out = Vec::new();
        for s in list {
            if always_ends(&out) {
                return refuse(s.at, "this never happens: every path above has returned");
            }
            self.step(s, place, &mut out)?;
        }
        Ok(out)
    }

    fn step(&mut self, s: &Stmt, place: Place, out: &mut Vec<Step>) -> Read<()> {
        match &s.kind {
            StmtKind::Throw { defer: None, why } => {
                if let Some(why) = why {
                    let (ExprKind::Text(_) | ExprKind::Template(..)) = &why.kind else {
                        return refuse(why.at, "say why with a text written here");
                    };
                    self.pure(why)?;
                }
                out.push(Step::Throw {
                    defer: false,
                    at: s.at,
                });
            }
            StmtKind::Throw { defer: Some(e), .. } => {
                if self.word_called(e) != Some("defer") {
                    return refuse(
                        e.at,
                        "write `throw new Error('why')` or `throw defer('why')`",
                    );
                }
                let (_, args) = called(e).expect("a call");
                self.text(args.first(), e, "why")?;
                no_more(args, 1)?;
                out.push(Step::Throw {
                    defer: true,
                    at: s.at,
                });
            }
            StmtKind::Each { name, rows, body } => {
                let entity = self.many(rows)?;
                self.scopes.push(HashMap::new());
                let row = self.local(s.at, name, Type::Row(entity), false)?;
                self.locals[row].is_param = true;
                let body = self.block(body, place);
                self.scopes.pop();
                let turns = self.entities[entity].rows.as_ref().map_or(0, Vec::len);
                out.push(Step::Each(row, entity, turns, body?));
            }
            StmtKind::Block(list) => {
                // Names were resolved, so the steps need no block of their own.
                out.extend(self.block(list, place)?);
            }
            StmtKind::If(cond, yes, no) => {
                let cond = self.true_or_false(cond, Position::Condition)?;
                let yes = self.block(yes, place)?;
                let no = self.block(no, place)?;
                out.push(Step::If(cond, yes, no));
            }
            StmtKind::Return(None) => {
                self.returns.push((s.at, None));
                out.push(Step::Return(None));
            }
            StmtKind::Return(Some(e)) if self.word_called(e) == Some("refused") => {
                let (_, args) = called(e).expect("a call");
                if let Some(a) = args.first() {
                    return refuse(a.at, "`refused()` takes nothing");
                }
                if place != Place::Request {
                    return refuse(
                        e.at,
                        "`refused()` answers a request, so it goes in a flow that one starts",
                    );
                }
                out.push(Step::Refused(e.at));
            }
            StmtKind::Return(Some(e)) => {
                let (value, ty) = self.value(e, Position::Whole)?;
                self.returns.push((s.at, Some(ty)));
                out.push(Step::Return(Some(value)));
            }
            StmtKind::Let {
                name,
                changes,
                ty,
                value,
            } => {
                if let ExprKind::Function(f) = &value.kind {
                    return refuse(f.at, "write the function at the top of the file");
                }
                // In JavaScript the outer one is hidden from the start of the block,
                // so a line above this one that reads it would fail.
                if self.lookup(name).is_some() {
                    return refuse(
                        s.at,
                        format!("the name `{name}` is already used: pick another"),
                    );
                }
                let (v, found) = self.value(value, Position::Whole)?;
                let ty = match ty {
                    Some(t) => {
                        let ty = self.type_of(t)?;
                        self.must_fit(value.at, &found, &ty)?;
                        ty
                    }
                    None if *changes && is_text_written(value) => Type::Text(Words::Any),
                    None => found,
                };
                let id = self.local(s.at, name, ty, *changes)?;
                out.push(Step::Local(id, SetOp::To, v));
            }
            StmtKind::Set(target, op, e) => {
                let (value, found) = self.value(e, Position::Whole)?;
                let (step, ty) = self.change(target, *op, value)?;
                if *op != SetOp::To && (ty != Type::Number || found != Type::Number) {
                    return refuse(s.at, "only a number goes up or down");
                }
                self.must_fit(e.at, &found, &ty)?;
                if *op != SetOp::To && matches!(e.kind, ExprKind::Await(_)) {
                    return refuse(
                        s.at,
                        "this reads the value before it waits, and writes it after: a change made \
                         meanwhile would be lost. Wait first: `const n = await ...`",
                    );
                }
                out.push(step);
            }
            StmtKind::Expr(e) => {
                if self.word_called(e) == Some("refused") {
                    return refuse(
                        e.at,
                        "write `return refused()`, so that nothing else happens",
                    );
                }
                if let Some(step) = self.send(e)? {
                    out.push(step);
                    return Ok(());
                }
                match self.effect(e)? {
                    Some((value, _)) if value.only_answers() => {
                        return refuse(
                            e.at,
                            "nobody uses the answer, and nothing else happens here: \
                             `const answer = ...`",
                        );
                    }
                    Some((value, _)) => out.push(Step::Do(value)),
                    None => {
                        self.pure(e)?;
                        return refuse(
                            e.at,
                            "this form is not part of a flow: a value that nobody uses",
                        );
                    }
                }
            }
        }
        Ok(())
    }

    /// `topic.send()` or `topic.send(row)`.
    fn send(&mut self, e: &Expr) -> Read<Option<Step>> {
        let (call, waits) = match &e.kind {
            ExprKind::Await(call) => (&**call, true),
            _ => (e, false),
        };
        let Some((callee, args)) = called(call) else {
            return Ok(None);
        };
        let ExprKind::Field(on, method) = &callee.kind else {
            return Ok(None);
        };
        let ExprKind::Name(n) = &on.kind else {
            return Ok(None);
        };
        let Some(Named::Topic(topic)) = self.lookup(n) else {
            return Ok(None);
        };
        if method != "send" {
            return refuse(e.at, format!("a topic only has `send`: `{n}.send()`"));
        }
        if waits {
            return refuse(
                e.at,
                "`send` does not wait: leave the `await` out. The message goes with what is \
                 written beside it",
            );
        }
        let row = match (self.topics[topic].1.each, args) {
            (None, []) => None,
            (None, [a, ..]) => {
                return refuse(a.at, "the messages of this topic are about nothing");
            }
            (Some(each), [a]) => {
                let (value, ty) = self.pure(a)?;
                self.must_fit(a.at, &ty, &Type::Row(each))?;
                Some(value)
            }
            (Some(_), _) => return refuse(e.at, format!("say of which row: `{n}.send(row)`")),
        };
        Ok(Some(Step::Send {
            topic,
            row,
            at: e.at,
        }))
    }

    fn change(&mut self, target: &Expr, op: SetOp, value: Value) -> Read<(Step, Type)> {
        if let ExprKind::Name(n) = &target.kind {
            return match self.lookup(n) {
                Some(Named::Local(id)) if self.locals[id].changes => {
                    Ok((Step::Local(id, op, value), self.locals[id].ty.clone()))
                }
                Some(Named::Local(_)) => refuse(
                    target.at,
                    format!("`{n}` does not change: declare it with `let`"),
                ),
                None => self.unknown(target.at, n),
                _ => refuse(target.at, format!("`{n}` cannot change")),
            };
        }
        match self.pure(target)? {
            (Value::Field(entity, field, row), ty) => Ok((
                Step::Field {
                    entity,
                    field,
                    row: row.map(|r| *r),
                    op,
                    value,
                    at: target.at,
                },
                ty,
            )),
            _ => refuse(target.at, "this cannot change"),
        }
    }

    fn must_fit(&self, at: At, from: &Type, to: &Type) -> Read<()> {
        if fits(from, to) {
            return Ok(());
        }
        refuse(
            at,
            format!(
                "this is {}, and the place takes {}",
                describe(from, &self.entities),
                describe(to, &self.entities)
            ),
        )
    }

    // ---- values ----

    fn condition(&mut self, e: &Expr) -> Read<Value> {
        self.true_or_false(e, Position::Part)
    }

    fn true_or_false(&mut self, e: &Expr, position: Position) -> Read<Value> {
        let (value, ty) = self.value(e, position)?;
        if ty != Type::Bool {
            return refuse(
                e.at,
                "a condition is true or false: compare it with something, such as `> 0`",
            );
        }
        Ok(value)
    }

    /// A call that does more than give a value: to a function with steps, to
    /// something that waits, or to `oneOf`. With what it gives.
    fn effect(&mut self, e: &Expr) -> Read<Option<(Value, Option<Type>)>> {
        let (call, waits) = match &e.kind {
            ExprKind::Await(inner) => (&**inner, true),
            _ => (e, false),
        };
        let named = called(call).and_then(|(callee, args)| match &callee.kind {
            ExprKind::Name(n) => self.lookup(n).map(|named| (named, n.clone(), args)),
            _ => None,
        });
        match named {
            Some((Named::Function(f), name, args)) => self.call(f, &name, e, call, args, waits),
            Some((Named::Provider(f, label), name, args)) => {
                if !waits {
                    return refuse(call.at, format!("wait for the answer: `await {name}()`"));
                }
                if let Some(a) = args.first() {
                    return refuse(a.at, "a provider takes nothing");
                }
                self.function(f)?;
                let gives = self.signatures[&f].gives.clone();
                Ok(Some((wait(WaitKind::Provider(f), label, call.at), gives)))
            }
            Some((Named::Word("oneOf"), _, args)) if !waits => {
                let words = self.choices(call, args)?;
                let ty = Type::Text(Words::These(words.clone()));
                Ok(Some((Value::OneOf(words), Some(ty))))
            }
            Some((Named::Word(w), _, args)) if waits => self.wait_for(w, e, call, args).map(Some),
            None if waits => {
                if self.word_called(call).is_some() {
                    return refuse(call.at, ONLY_FIRST);
                }
                if let Some((callee, _)) = called(call)
                    && let ExprKind::Name(n) = &callee.kind
                {
                    return self.unknown(callee.at, n);
                }
                refuse(e.at, "a flow does not know how to wait for this")
            }
            Some(_) if waits => refuse(e.at, "a flow does not know how to wait for this"),
            _ => Ok(None),
        }
    }

    fn call(
        &mut self,
        f: FunctionId,
        name: &str,
        e: &Expr,
        call: &Expr,
        args: &[Expr],
        waits: bool,
    ) -> Read<Option<(Value, Option<Type>)>> {
        self.function(f)?;
        let is_async = self.signatures[&f].is_async;
        if is_async && !waits {
            return refuse(
                call.at,
                format!("`{name}` is `async`: call it with `await {name}(...)`"),
            );
        }
        if waits && !is_async {
            return refuse(
                e.at,
                format!("`{name}` does not wait: leave the `await` out"),
            );
        }
        if !is_async && self.functions[&f].is_value() {
            return Ok(None);
        }
        let args = self.arguments(f, call, args)?;
        Ok(Some((
            Value::Call(f, args),
            self.signatures[&f].gives.clone(),
        )))
    }

    fn choices(&mut self, call: &Expr, args: &[Expr]) -> Read<Vec<String>> {
        let mut words = Vec::new();
        for a in args {
            let word = self.text(Some(a), call, "a choice")?;
            if words.contains(&word) {
                return refuse(a.at, format!("'{word}' is here twice"));
            }
            words.push(word);
        }
        if words.is_empty() {
            return refuse(call.at, "say what it may be: `'paid', 'refused'`");
        }
        Ok(words)
    }

    /// `await commit()` and the other words that wait.
    fn wait_for(
        &mut self,
        word: &str,
        e: &Expr,
        call: &Expr,
        args: &[Expr],
    ) -> Read<(Value, Option<Type>)> {
        match word {
            "commit" => match args.first() {
                Some(a) => refuse(a.at, "`commit()` takes nothing"),
                None => Ok((wait(WaitKind::Turn, "commit".into(), call.at), None)),
            },
            "until" => {
                if let [_, options] = args {
                    return refuse(
                        options.at,
                        "`within` is how long a test waits, so it is only for an `until` of a \
                         `scenario`: the design has no seconds",
                    );
                }
                let [
                    Expr {
                        kind: ExprKind::Function(f),
                        ..
                    },
                ] = args
                else {
                    return refuse(call.at, "write `await until(() => ...)`");
                };
                let (Body::Value(is), true, false) = (&f.body, f.params.is_empty(), f.is_async)
                else {
                    return refuse(f.at, "write one expression: `await until(() => ...)`");
                };
                Self::no_return_type(f)?;
                let is = self.condition(is)?;
                Ok((wait(WaitKind::Until(is), "until".into(), call.at), None))
            }
            "provider" => {
                if matches!(args.last().map(|a| &a.kind), Some(ExprKind::Function(_))) {
                    return refuse(
                        call.at,
                        "a provider that does something goes at the top of the file: `const bank = \
                         provider('bank', () => { ... })`",
                    );
                }
                let answers = self.choices(call, args)?;
                let ty = Type::Text(Words::These(answers.clone()));
                let kind = WaitKind::Answers(answers);
                Ok((wait(kind, "provider".into(), call.at), Some(ty)))
            }
            w if EVENTS.contains(&w) => {
                let what = self.event(call)?;
                Ok((wait(WaitKind::Turn, what, call.at), None))
            }
            w if REQUESTS.contains(&w) => refuse(call.at, ONLY_FIRST),
            w => refuse(e.at, format!("`{w}` does not wait: leave the `await` out")),
        }
    }

    fn arguments(&mut self, f: FunctionId, call: &Expr, args: &[Expr]) -> Read<Vec<Value>> {
        let (count, names) = {
            let s = &self.signatures[&f];
            let names: Vec<_> = s.source.params.iter().map(|p| p.name.clone()).collect();
            (s.params.len(), names)
        };
        no_more(args, count)?;
        if args.len() < count {
            return refuse(call.at, format!("`{}` is missing", names[args.len()]));
        }
        let mut out = Vec::new();
        for (i, a) in args.iter().enumerate() {
            let (value, ty) = self.pure(a)?;
            let to = self.signatures[&f].params[i].clone();
            self.must_fit(a.at, &ty, &to)?;
            out.push(value);
        }
        Ok(out)
    }

    fn pure(&mut self, e: &Expr) -> Read<(Value, Type)> {
        self.value(e, Position::Part)
    }

    fn value(&mut self, e: &Expr, position: Position) -> Read<(Value, Type)> {
        if matches!(e.kind, ExprKind::Call(..) | ExprKind::Await(_))
            && let Some((value, gives)) = self.effect(e)?
        {
            if position != Position::Whole {
                return refuse(
                    e.at,
                    "this call does more than give a value: give it a line of its own, \
                     `const answer = ...`",
                );
            }
            return match gives {
                Some(ty) => Ok((value, ty)),
                None => refuse(e.at, "this gives no value"),
            };
        }
        // `maybe` is asked only when it is reached, so it goes where that is clear.
        let inside = match position {
            Position::Part => Position::Part,
            _ => Position::Condition,
        };
        if self.word_called(e) == Some("maybe") {
            let (_, args) = called(e).expect("a call");
            self.text(args.first(), e, "what may happen")?;
            no_more(args, 1)?;
            if position == Position::Part {
                return refuse(
                    e.at,
                    "`maybe` goes alone, or with `&&`, `||` and `!`: `const fails = maybe('...')`",
                );
            }
            return Ok((Value::Maybe, Type::Bool));
        }
        let boxed = Box::new;
        match &e.kind {
            ExprKind::Number(n) => Ok((Value::Lit(Lit::Number(*n)), Type::Number)),
            ExprKind::Bool(b) => Ok((Value::Lit(Lit::Bool(*b)), Type::Bool)),
            ExprKind::Text(t) => Ok(written(t.clone())),
            ExprKind::Template(texts, values) => {
                let mut all = texts[0].clone();
                for (v, after) in values.iter().zip(&texts[1..]) {
                    let (value, _) = self.pure(v)?;
                    match self.fixed(&value) {
                        Some(Lit::Text(t)) => all.push_str(&t),
                        Some(Lit::Number(n)) => all.push_str(&n.to_string()),
                        _ => return refuse(v.at, "a text is fixed: only constants go in it"),
                    }
                    all.push_str(after);
                }
                Ok(written(all))
            }
            ExprKind::Name(n) => self.named_value(e.at, n),
            ExprKind::Field(on, name) => self.field_value(e.at, on, name),
            ExprKind::Not(a) => Ok((
                Value::Not(boxed(self.true_or_false(a, inside)?)),
                Type::Bool,
            )),
            ExprKind::Minus(a) => Ok((Value::Minus(boxed(self.whole(a)?)), Type::Number)),
            ExprKind::Choose(c, a, b) => {
                let c = self.condition(c)?;
                let (a, ta) = self.pure(a)?;
                let at = b.at;
                let (b, tb) = self.pure(b)?;
                match either(&ta, &tb) {
                    Some(ty) => Ok((Value::Choose(boxed(c), boxed(a), boxed(b)), ty)),
                    None => refuse(at, "the two sides give different types"),
                }
            }
            ExprKind::Binary(op, a, b) => {
                let ty = match op {
                    Op::Plus | Op::Minus | Op::Times => Type::Number,
                    _ => Type::Bool,
                };
                let (a, b) = match op {
                    Op::And | Op::Or => (
                        self.true_or_false(a, inside)?,
                        self.true_or_false(b, inside)?,
                    ),
                    Op::Equal | Op::Different => {
                        let (va, ta) = self.pure(a)?;
                        let (vb, tb) = self.pure(b)?;
                        self.may_be_equal(e.at, &ta, &tb)?;
                        (va, vb)
                    }
                    _ => (self.whole(a)?, self.whole(b)?),
                };
                Ok((Value::Binary(*op, boxed(a), boxed(b)), ty))
            }
            ExprKind::Call(callee, args) => self.call_value(e, callee, args),
            ExprKind::List(_) => refuse(e.at, "a list only goes in `['A', 'B'].includes(value)`"),
            ExprKind::Object(_) => refuse(e.at, "an object is not a value of a flow"),
            ExprKind::Function(_) => refuse(e.at, "a function is not a value of a flow"),
            ExprKind::Await(_) => refuse(e.at, "a flow does not know how to wait for this"),
        }
    }

    fn may_be_equal(&self, at: At, a: &Type, b: &Type) -> Read<()> {
        if comparable(a, b) {
            return Ok(());
        }
        refuse(
            at,
            format!(
                "these are never equal: one side is {}, the other is {}",
                describe(a, &self.entities),
                describe(b, &self.entities)
            ),
        )
    }

    /// A value that has to be a number.
    fn whole(&mut self, e: &Expr) -> Read<Value> {
        let (value, ty) = self.pure(e)?;
        if ty != Type::Number {
            let found = describe(&ty, &self.entities);
            return refuse(e.at, format!("this has to be a number, and it is {found}"));
        }
        Ok(value)
    }

    fn named_value(&mut self, at: At, name: &str) -> Read<(Value, Type)> {
        match self.lookup(name) {
            Some(Named::Local(id)) => Ok((Value::Local(id), self.locals[id].ty.clone())),
            Some(Named::Const(id)) => Ok((Value::Const(id), self.constant_types[id].clone())),
            Some(Named::Defect(id)) => Ok((Value::Defect(id), Type::Bool)),
            Some(Named::Entity(id)) => match self.entities[id].rows {
                Some(_) => refuse(
                    at,
                    format!(
                        "`{name}` is many rows: use `some`, `every`, `filter(...).length` or `length`"
                    ),
                ),
                None => refuse(
                    at,
                    format!("`{name}` is the whole thing: name one of its fields"),
                ),
            },
            Some(Named::Function(_)) => {
                refuse(at, format!("`{name}` is a function: call it, `{name}()`"))
            }
            Some(_) => refuse(at, format!("`{name}` is not a value")),
            None => self.unknown(at, name),
        }
    }

    fn field_value(&mut self, at: At, on: &Expr, name: &str) -> Read<(Value, Type)> {
        if name == "length" {
            // `rows.length` and `rows.filter(...).length`
            if let ExprKind::Name(n) = &on.kind
                && let Some(Named::Entity(id)) = self.lookup(n)
                && let Some(rows) = &self.entities[id].rows
            {
                return Ok((Value::Lit(Lit::Number(rows.len() as i64)), Type::Number));
            }
            if let Some((callee, args)) = called(on)
                && let ExprKind::Field(rows, method) = &callee.kind
                && method == "filter"
            {
                let value = self.over(Over::Count, on, rows, args)?;
                return Ok((value, Type::Number));
            }
        }
        let (entity, row) = match &on.kind {
            ExprKind::Name(n) => match self.lookup(n) {
                Some(Named::Entity(id)) if self.entities[id].rows.is_none() => (id, None),
                Some(Named::Entity(_)) => {
                    return refuse(
                        at,
                        format!("`{n}` is many rows: use `{n}.some((row) => row.{name} ...)`"),
                    );
                }
                _ => self.row(on)?,
            },
            _ => self.row(on)?,
        };
        let found = self.entities[entity]
            .fields
            .iter()
            .position(|f| f.name == name);
        match found {
            Some(f) => {
                let ty = self.entities[entity].fields[f].ty.clone();
                Ok((Value::Field(entity, f, row), ty))
            }
            None => self.no_field(at, entity, name),
        }
    }

    fn row(&mut self, on: &Expr) -> Read<(EntityId, Option<Box<Value>>)> {
        match self.pure(on)? {
            (row, Type::Row(e)) => Ok((e, Some(Box::new(row)))),
            _ => refuse(on.at, "only a `one` or a row has fields"),
        }
    }

    fn no_field<T>(&self, at: At, entity: EntityId, name: &str) -> Read<T> {
        let e = &self.entities[entity];
        let all: Vec<_> = e.fields.iter().map(|f| f.name.as_str()).collect();
        refuse(
            at,
            format!(
                "`{}` has no field `{name}`. It has {}",
                e.name,
                all.join(", ")
            ),
        )
    }

    fn call_value(&mut self, e: &Expr, callee: &Expr, args: &[Expr]) -> Read<(Value, Type)> {
        match &callee.kind {
            ExprKind::Name(n) => match self.lookup(n) {
                Some(Named::Function(f)) => {
                    // `changing_call` has read it, and it only gives a value.
                    let args = self.arguments(f, e, args)?;
                    let gives = self.signatures[&f].gives.clone().expect("it is a value");
                    Ok((Value::Call(f, args), gives))
                }
                Some(Named::Flow(_)) => refuse(e.at, "a flow does not start another flow"),
                Some(Named::Word("refused")) => {
                    refuse(e.at, "`refused()` goes alone: `return refused()`")
                }
                Some(Named::Word(w)) if REQUESTS.contains(&w) => refuse(e.at, ONLY_FIRST),
                Some(Named::Word("expect")) => {
                    refuse(e.at, "`expect` goes in a `scenario` or a `regression`")
                }
                Some(Named::Word("quiet")) => match args.first() {
                    Some(a) => refuse(a.at, "`quiet()` takes nothing"),
                    None => Ok((Value::Quiet, Type::Bool)),
                },
                Some(Named::Word("lastTry")) => match args.first() {
                    Some(a) => refuse(a.at, "`lastTry()` takes nothing"),
                    None => Ok((Value::LastTry, Type::Bool)),
                },
                Some(Named::Word("defer")) => refuse(e.at, "write `throw defer('why')`"),
                Some(Named::Word("running")) => {
                    let f = match args {
                        [
                            Expr {
                                kind: ExprKind::Name(n),
                                ..
                            },
                        ] => match self.lookup(n) {
                            Some(Named::Function(f)) => f,
                            None => return self.unknown(args[0].at, n),
                            _ => return refuse(args[0].at, "`running` takes a function"),
                        },
                        _ => return refuse(e.at, "write `running(charge)`, with a function"),
                    };
                    self.running.push((f, e.at));
                    Ok((Value::Running(f), Type::Bool))
                }
                Some(Named::Word(w @ ("commit" | "until" | "provider"))) => {
                    refuse(e.at, format!("wait for it: `await {w}(...)`"))
                }
                Some(Named::Word(w)) if EVENTS.contains(&w) => {
                    refuse(e.at, format!("wait for it: `await {w}(...)`"))
                }
                Some(Named::Word(w)) => refuse(e.at, format!("`{w}` does not belong here")),
                Some(_) => refuse(e.at, format!("`{n}` is not a function")),
                None => self.unknown(callee.at, n),
            },
            ExprKind::Field(on, _) if self.word_called(on) == Some("expect") => {
                refuse(e.at, "`expect` goes in a `scenario` or a `regression`")
            }
            ExprKind::Field(who, _) if self.is_caller(who) => refuse(e.at, ONLY_FIRST),
            ExprKind::Field(on, method) => match method.as_str() {
                "some" => Ok((self.over(Over::Some, e, on, args)?, Type::Bool)),
                "every" => Ok((self.over(Over::Every, e, on, args)?, Type::Bool)),
                "filter" => refuse(e.at, "count the rows: `rows.filter(...).length`"),
                "includes" => {
                    let (ExprKind::List(items), [value]) = (&on.kind, args) else {
                        return refuse(e.at, "write `['A', 'B'].includes(value)`");
                    };
                    let (value, ty) = self.pure(value)?;
                    let mut among = Vec::new();
                    for i in items {
                        let (v, t) = self.pure(i)?;
                        self.may_be_equal(i.at, &t, &ty)?;
                        among.push(v);
                    }
                    Ok((Value::Among(Box::new(value), among), Type::Bool))
                }
                _ => {
                    if let ExprKind::Name(n) = &on.kind
                        && self.lookup(n).is_none()
                    {
                        return self.unknown(on.at, n);
                    }
                    refuse(
                        e.at,
                        format!(
                            "this expression is not supported: there is no `{method}`, only \
                             `some`, `every`, `filter(...).length` and `includes`"
                        ),
                    )
                }
            },
            _ => refuse(
                e.at,
                "this expression is not supported: call a function by its name",
            ),
        }
    }

    fn over(&mut self, over: Over, call: &Expr, rows: &Expr, args: &[Expr]) -> Read<Value> {
        let entity = self.many(rows)?;
        let how = "write one expression: `(row) => ...`";
        let [
            Expr {
                kind: ExprKind::Function(f),
                ..
            },
        ] = args
        else {
            return refuse(call.at, how);
        };
        Self::no_return_type(f)?;
        let (Body::Value(body), [p], false) = (&f.body, f.params.as_slice(), f.is_async) else {
            return refuse(f.at, how);
        };
        if let Some(t) = &p.ty
            && self.type_of(t)? != Type::Row(entity)
        {
            return refuse(t.at, "this is a row of another `many`");
        }
        self.scopes.push(HashMap::new());
        let row = self.local(p.at, &p.name, Type::Row(entity), false)?;
        let body = self.condition(body)?;
        self.scopes.pop();
        Ok(Value::Rows(over, entity, row, Box::new(body)))
    }
}

fn written(text: String) -> (Value, Type) {
    (
        Value::Lit(Lit::Text(text.clone())),
        Type::Text(Words::These(vec![text])),
    )
}

fn wait(kind: WaitKind, what: String, at: At) -> Value {
    Value::Wait(Box::new(Wait { kind, what, at }))
}
