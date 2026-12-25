//! Writes the model as TLA+, with one configuration for each check. Nobody has
//! to read it: what a check says comes from the flow file.

use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use super::ast::{At, Op};
use super::names::{Names, capital, slug};
use super::program::{
    FunctionId, Lit, LocalId, MutantId, Over, Program, Scene, SceneKind, Start, refusals,
};
use super::steps::{Id, Path, Pause, Term, Terms, Tree, Var, Walked, real_value, value};
use super::{Changes, Text};

/// A variable of the model and what it is in the file.
#[derive(Debug)]
pub struct Variable {
    pub name: String,
    pub is: Is,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Is {
    Field(Var),
    /// How many times a flow may still start.
    Left(usize),
    /// Where each run of a flow waits.
    At(usize),
    /// Which try of its message each run of a consumer is at.
    Try(usize),
    /// A local that a flow keeps while it waits.
    Kept(usize, LocalId),
    /// How many times the process died.
    Crashes,
}

/// A step of a flow, as the model names it.
#[derive(Debug)]
pub struct Action {
    pub name: String,
    pub flow: usize,
    /// What starts it, or what it waited for.
    pub at: At,
    /// What the provider answered.
    pub answer: Option<String>,
    /// The process died while it waited.
    pub crash: bool,
    params: Vec<(&'static str, String)>,
    /// The place where it waited.
    pause: Option<usize>,
    /// Which branch of the choice there, when each is a step of its own.
    branch: Option<usize>,
}

#[derive(Debug)]
pub struct ModelCheck {
    /// The scenario that it follows, and not a rule.
    pub scenario: Option<usize>,
    /// The `expect`s of the scenario, which hold in every order.
    pub expects: Option<String>,
    /// `None` for the design, or the mutant that is on and the rule it breaks.
    pub mutant: Option<(MutantId, usize)>,
    /// The name of the mutant in names of checks and files; empty for the design.
    pub name: String,
    pub cfg: String,
    /// The same data without the defect, where the rule has to hold. Only for a
    /// mutant that has data of its own.
    pub control: Option<String>,
}

/// A `return refused()` of a flow, and the rule that says that it never happens.
#[derive(Debug)]
pub struct Guard {
    pub at: At,
    /// `None` when no path leads there, whatever the state.
    pub never: Option<String>,
}

#[derive(Debug)]
pub struct Model {
    pub module: String,
    pub tla: String,
    pub variables: Vec<Variable>,
    pub actions: Vec<Action>,
    /// The invariant of each `never`.
    pub rules: Vec<String>,
    pub checks: Vec<ModelCheck>,
    pub guards: Vec<Guard>,
    /// The module with the scenarios, when there are some.
    pub scenarios: Option<Scenarios>,
}

/// The scenarios as TLA+: each one is the model walked under its steps.
#[derive(Debug)]
pub struct Scenarios {
    pub module: String,
    pub tla: String,
    /// For each scenario, the rule that says that it never gets to each step,
    /// and last to its end.
    pub never: Vec<Vec<String>>,
    /// For each scenario, the rules of its `expect`s, each with its step.
    pub expects: Vec<Vec<(String, usize)>>,
    /// For each scenario, its configuration without the rules.
    pub cfg: Vec<String>,
    /// What each step of the module is in the words of the file.
    pub told: HashMap<String, Told>,
    /// For each scenario, the question of what the design answers to its calls.
    pub answers: Vec<Answers>,
}

/// Asks what the design says to each call of a scenario: accepted or refused.
/// The rule holds when `known` has every answer, and is broken by one more.
#[derive(Debug)]
pub struct Answers {
    pub module: String,
    /// The variable with what the design said to each call of the step.
    said: String,
    /// The name of the rule.
    known: String,
    /// The module up to the rule.
    tla: String,
    pub cfg: String,
    /// The steps with calls, from 0: how many there are, and when they are over.
    scenes: Vec<(usize, usize, String)>,
    most: usize,
}

impl Answers {
    /// The module, when these are the answers known so far to each step.
    pub fn with(&self, known: &BTreeMap<usize, BTreeSet<Vec<bool>>>) -> String {
        let mut rule = String::new();
        for (step, _, over) in &self.scenes {
            let said = known.get(step).into_iter().flatten().map(|all| {
                let words = (0..self.most).map(|c| match all.get(c) {
                    Some(true) => "\"accepted\"",
                    Some(false) => "\"refused\"",
                    None => NOBODY,
                });
                format!("<<{}>>", words.collect::<Vec<_>>().join(", "))
            });
            let said = said.collect::<Vec<_>>().join(", ");
            let of = &self.said;
            rule.push_str(&format!("\n    /\\ ({over}) => {of} \\in {{{said}}}"));
        }
        format!("{}\n{} =={rule}\n====\n", self.tla, self.known)
    }

    /// The answers that broke the rule: the step, and whether each call was accepted.
    pub fn read(&self, state: &[(String, String)]) -> Option<(usize, Vec<bool>)> {
        let of = |name: &str| Some(&state.iter().find(|(n, _)| n == name)?.1);
        let now: usize = of("now")?.trim().parse().ok()?;
        let (step, calls, _) = self.scenes.iter().find(|(step, ..)| step + 2 == now)?;
        let words = of(&self.said)?.split('"').skip(1).step_by(2);
        let said: Vec<bool> = words.take(*calls).map(|w| w == "accepted").collect();
        (said.len() == *calls).then_some((*step, said))
    }
}

/// A step of a scenario.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Told {
    /// This action of the model, and the answer that the scenario asks for.
    Action(usize, Option<String>),
    /// A call of this flow that is refused, or changes nothing.
    Nothing(usize, Option<String>),
    /// The scenario goes on, and nothing happens in the system.
    Silent,
}

/// What a step of a scenario asks about the state.
#[derive(Default)]
struct Asked {
    is: Option<Id>,
    /// The value that an `expect` looks at.
    found: Option<Id>,
}

/// The variable with what the `expect` of the step finds.
pub const FOUND: &str = "got";

/// What has a name in this part of the model.
#[derive(Clone, Default)]
struct Named {
    terms: HashMap<Id, String>,
    /// The variable of the `some`, `every` or `filter` around, by depth.
    rows: HashMap<usize, String>,
    /// The variables of the locals that the flow keeps.
    kept: HashMap<LocalId, String>,
    /// Which try of its message the consumer is at.
    level: String,
}

/// No run is there, or the local has no value now.
const NOBODY: &str = "\"-\"";
/// The constant that says whether what may go wrong does.
const FAULTS: &str = "Faults";
const IDLE: &str = "\"idle\"";
/// Runs of a flow in the middle at once, when the file does not say: a double click.
const AT_ONCE: i64 = 2;

/// How the model names what a flow has while it waits.
struct Waiting {
    /// Its name, and that of the variable with the place of each run.
    name: String,
    at: String,
    /// The place of each pause, as a text of the model.
    places: Vec<String>,
    labels: Vec<String>,
    kept: HashMap<LocalId, String>,
    runs: i64,
    rows: Option<String>,
    /// For a consumer, the variable with the try of each run, the tries that
    /// there are, and the rows that its messages are about.
    message: Option<(String, String, Option<String>)>,
}

impl Waiting {
    fn waits(&self) -> bool {
        !self.places.is_empty()
    }

    /// The run that a step is about.
    fn slot(&self) -> &'static str {
        match self.rows {
            Some(_) => "[key][self]",
            None => "[self]",
        }
    }

    /// `value` for each run.
    fn each_run(&self, value: &str) -> String {
        let runs = format!("[run \\in 1..{} |-> {value}]", self.runs);
        match &self.rows {
            Some(rows) => format!("[row \\in {rows} |-> {runs}]"),
            None => runs,
        }
    }

    /// Whether some run is at one of these places, or at any.
    fn someone(&self, is: &str) -> String {
        let row = match &self.rows {
            Some(rows) => format!("key \\in {rows}, "),
            None => String::new(),
        };
        let (at, slot, runs) = (&self.at, self.slot(), self.runs);
        format!("(\\E {row}self \\in 1..{runs} : {at}{slot} {is})")
    }

    /// What tells one step from another of the same action.
    fn params(&self, begins: bool) -> Vec<(&'static str, String)> {
        let waits = self.waits();
        let mut row: Vec<_> = self.rows.iter().map(|rows| ("key", rows.clone())).collect();
        if let (Some((_, tries, rows)), true) = (&self.message, begins) {
            row.extend(rows.iter().map(|rows| ("key", rows.clone())));
            row.push(("level", tries.clone()));
        }
        let run = waits.then(|| ("self", format!("1..{}", self.runs)));
        row.into_iter().chain(run).collect()
    }
}

/// The step that is being written.
struct Now<'a> {
    flow: usize,
    waiting: &'a Waiting,
    pauses: &'a [Pause],
    /// Where the run was waiting; `None` when it begins.
    from: Option<usize>,
    crash: bool,
    /// The only answer that the provider may give.
    only: Option<&'a str>,
}

/// A term used twice gets a name (`LET`) from this size up. Under it, the text
/// is easier to read as it is.
const WORTH_A_NAME: u64 = 8;

struct Writer<'t> {
    terms: &'t Terms,
    sizes: RefCell<HashMap<Id, Size>>,
    /// Names given so far: a `LET` inside another may name the same term again.
    lets: Cell<usize>,
    fields: Vec<Vec<String>>,
    queues: Vec<String>,
    rows: Vec<String>,
    mutants: Vec<Option<String>>,
    quiet: String,
    running: HashMap<FunctionId, String>,
    /// The data of the mutants that have them.
    data: BTreeMap<MutantId, String>,
}

/// Which mutant is on in a configuration.
#[derive(Clone, Copy, PartialEq, Eq)]
enum On<'a> {
    Nothing,
    Mutants(&'a [MutantId]),
    /// Their data, without their defects.
    DataOf(&'a [MutantId]),
    /// The design, when nothing goes wrong.
    Scenario,
}

pub fn write(
    program: &Program,
    walked: &[Walked],
    terms: &RefCell<Terms>,
    source: &Text,
    module: String,
) -> (Model, Vec<Changes>) {
    let starts: Vec<Vec<Id>> = (program.entities.iter())
        .map(|e| {
            (e.fields.iter())
                .map(|f| value(program, &f.start, terms))
                .collect()
        })
        .collect();
    let never: Vec<Id> = (program.nevers.iter())
        .map(|n| value(program, &n.is, terms))
        .collect();
    let scenes: Vec<Vec<Asked>> = (program.scenarios.iter())
        .map(|s| {
            let asked = |kind: &SceneKind| match kind {
                SceneKind::Until(is, _) => Asked {
                    is: Some(real_value(program, is, terms)),
                    found: None,
                },
                SceneKind::Expect { value: found, is } => Asked {
                    is: Some(real_value(program, is, terms)),
                    found: Some(real_value(program, found, terms)),
                },
                _ => Asked::default(),
            };
            s.steps.iter().map(|s| asked(&s.kind)).collect()
        })
        .collect();
    let terms = &*terms.borrow();
    let mut names = Names::default();
    names.take(module.clone());
    names.take(FAULTS.into());
    let entity_names: Vec<_> = program.entities.iter().map(|e| slug(&e.name)).collect();
    let rows: Vec<String> = entity_names
        .iter()
        .map(|n| names.take(format!("{n}_ids")))
        .collect();
    let fields: Vec<Vec<String>> = program
        .entities
        .iter()
        .zip(&entity_names)
        .map(|(e, n)| {
            let name = |f: &str| format!("{n}_{}", slug(f));
            e.fields.iter().map(|f| names.take(name(&f.name))).collect()
        })
        .collect();
    let queues: Vec<String> = (program.topics.iter())
        .map(|t| names.take(format!("queue_{}", slug(&t.name))))
        .collect();
    // One that is several others has no switch of its own.
    let mutants: Vec<_> = program
        .mutants
        .iter()
        .map(|m| (m.of.is_empty()).then(|| names.take(capital(&slug(&m.label)))))
        .collect();
    let flows: Vec<Waiting> = (program.flows.iter().zip(walked))
        .map(|(f, walked)| {
            let topic = f.consumer.as_ref().map(|c| &program.topics[c.topic]);
            let name = names.take(match topic {
                Some(topic) => format!("{}Consumer", capital(&slug(&topic.name))),
                None => capital(&slug(&f.label)),
            });
            let mut labels: Vec<String> = Vec::new();
            for p in &walked.pauses {
                let label = format!("{}_{}", slug(&p.what), source.place(p.at).line);
                let twin = (1..)
                    .map(|i| {
                        if i == 1 {
                            label.clone()
                        } else {
                            format!("{label}_{i}")
                        }
                    })
                    .find(|l| !labels.contains(l));
                labels.extend(twin);
            }
            let kept: BTreeSet<LocalId> = (walked.pauses.iter())
                .flat_map(|p| p.keeps.iter().copied())
                .collect();
            Waiting {
                at: names.take(format!("{name}_at")),
                places: labels.iter().map(|l| text(l)).collect(),
                labels,
                kept: kept
                    .into_iter()
                    .map(|l| {
                        let local = slug(&program.locals[l]);
                        (l, names.take(format!("{name}_{local}")))
                    })
                    .collect(),
                runs: f.at_once.map_or(AT_ONCE, |(n, _)| n),
                rows: f.each.map(|e| rows[e].clone()),
                message: topic.map(|t| {
                    let tries = format!("0..{}", t.retries);
                    (
                        names.take(format!("{name}_try")),
                        tries,
                        t.each.map(|e| rows[e].clone()),
                    )
                }),
                name,
            }
        })
        .collect();
    let left: Vec<_> = program
        .flows
        .iter()
        .zip(&flows)
        .map(|(f, w)| f.times.map(|_| names.take(format!("{}_left", w.name))))
        .collect();
    let rules: Vec<_> = program
        .nevers
        .iter()
        .map(|n| names.take(format!("Never_{}", slug(&n.label))))
        .collect();
    let crashes = names.take("crashes".into());
    let running: HashMap<FunctionId, String> = (program.running.iter())
        .map(|(f, _)| *f)
        .collect::<BTreeSet<_>>()
        .into_iter()
        .map(|f| (f, names.take(format!("Running_{f}"))))
        .collect();
    let data: BTreeMap<_, _> = (0..program.mutants.len())
        .filter(|m| terms.has(&Term::Data(*m)))
        .filter_map(|m| Some((m, names.take(format!("{}_data", mutants[m].as_ref()?)))))
        .collect();
    let w = Writer {
        data,
        quiet: names.take("Quiet".into()),
        running,
        terms,
        sizes: RefCell::default(),
        lets: Cell::new(0),
        fields,
        queues,
        rows,
        mutants,
    };

    let mut variables = Vec::new();
    let mut init = Vec::new();
    for (e, entity) in program.entities.iter().enumerate() {
        for (f, (name, start)) in w.fields[e].iter().zip(&starts[e]).enumerate() {
            let name = name.clone();
            let start = w.scope(None, *start, &Named::default());
            init.push(match entity.rows {
                Some(_) => format!("{name} = [row \\in {} |-> {start}]", w.rows[e]),
                None => format!("{name} = {start}"),
            });
            variables.push(Variable {
                name,
                is: Is::Field(Var::Field(e, f)),
            });
        }
    }
    for (f, flow) in program.flows.iter().enumerate() {
        if let (Some(times), Some(name)) = (flow.times, &left[f]) {
            init.push(format!("{name} = {times}"));
            variables.push(Variable {
                name: name.clone(),
                is: Is::Left(f),
            });
        }
    }

    for (t, topic) in program.topics.iter().enumerate() {
        let name = w.queues[t].clone();
        let tries = format!("[level \\in 0..{} |-> 0]", topic.retries);
        init.push(match topic.each {
            Some(e) => format!("{name} = [row \\in {} |-> {tries}]", w.rows[e]),
            None => format!("{name} = {tries}"),
        });
        variables.push(Variable {
            name,
            is: Is::Field(Var::Queue(t)),
        });
    }
    for (f, waiting) in flows.iter().enumerate().filter(|(_, w)| w.waits()) {
        let mut add = |name: &String, value: &str, is: Is| {
            init.push(format!("{name} = {}", waiting.each_run(value)));
            let name = name.clone();
            variables.push(Variable { name, is });
        };
        add(&waiting.at, IDLE, Is::At(f));
        if let Some((name, ..)) = &waiting.message {
            add(name, "0", Is::Try(f));
        }
        let kept: BTreeMap<_, _> = waiting.kept.iter().collect();
        for (local, name) in kept {
            add(name, NOBODY, Is::Kept(f, *local));
        }
    }
    if program.crashes.is_some() && flows.iter().any(Waiting::waits) {
        init.push(format!("{crashes} = 0"));
        variables.push(Variable {
            name: crashes.clone(),
            is: Is::Crashes,
        });
    }

    let all: Vec<&str> = variables.iter().map(|v| v.name.as_str()).collect();
    let all = all.join(", ");
    let mut out = format!(
        "---- MODULE {module} ----\n\\* Generated from {}. Do not edit it: change that file.\n\
         EXTENDS Integers, FiniteSets\n\n",
        source.label.replace(['\n', '\r'], " ")
    );
    let mut constants: Vec<_> = w
        .mutants
        .iter()
        .flatten()
        .chain(w.data.values())
        .cloned()
        .collect();
    constants.extend(terms.has(&Term::Faults).then(|| FAULTS.to_string()));
    if !constants.is_empty() {
        out.push_str(&format!("CONSTANTS {}\n\n", constants.join(", ")));
    }
    for (e, entity) in program.entities.iter().enumerate() {
        if let Some(ids) = &entity.rows {
            let ids: Vec<_> = ids.iter().map(|i| text(i)).collect();
            out.push_str(&format!("{} == {{{}}}\n", w.rows[e], ids.join(", ")));
        }
    }
    out.push_str(&format!(
        "\nVARIABLES {all}\nvars == <<{all}>>\n\nInit ==\n"
    ));
    for line in &init {
        out.push_str(&format!("    /\\ {line}\n"));
    }
    let queued = program.topics.iter().enumerate().map(|(t, topic)| {
        let (queue, tries) = (&w.queues[t], format!("level \\in 0..{}", topic.retries));
        match topic.each {
            Some(e) => format!(
                "(\\E row \\in {}, {tries} : {queue}[row][level] > 0)",
                w.rows[e]
            ),
            None => format!("(\\E {tries} : {queue}[level] > 0)"),
        }
    });
    let busy: Vec<_> = (flows.iter().filter(|w| w.waits()))
        .map(|w| w.someone(&format!("# {IDLE}")))
        .chain(queued)
        .collect();
    if !busy.is_empty() || w.uses_quiet() {
        let quiet = match busy.is_empty() {
            true => "TRUE".into(),
            false => format!("~({})", busy.join(" \\/ ")),
        };
        out.push_str(&format!("\n{} == {quiet}\n", w.quiet));
    }
    for (function, name) in w.running.iter().collect::<BTreeMap<_, _>>() {
        let inside = flows.iter().zip(walked).filter_map(|(w, walked)| {
            let places = walked.pauses.iter().zip(&w.places);
            let places: Vec<_> = places
                .filter(|(p, _)| p.inside.contains(function))
                .map(|(_, place)| place.as_str())
                .collect();
            (!places.is_empty()).then(|| w.someone(&format!("\\in {{{}}}", places.join(", "))))
        });
        let inside: Vec<_> = inside.collect();
        out.push_str(&format!("\n{name} == {}\n", inside.join(" \\/ ")));
    }

    let mut actions: Vec<Action> = Vec::new();
    let mut changes = Vec::new();
    let mut next = Vec::new();
    for (f, flow) in program.flows.iter().enumerate() {
        let (waiting, pauses) = (&flows[f], &walked[f].pauses[..]);
        let mut steps: Vec<(Action, Option<usize>, &Tree)> = Vec::new();
        let action = |name: String, at, answer, crash| Action {
            name,
            flow: f,
            at,
            answer,
            crash,
            params: Vec::new(),
            pause: None,
            branch: None,
        };
        steps.push((
            action(waiting.name.clone(), flow.at, None, false),
            None,
            &walked[f].start,
        ));
        for (i, p) in pauses.iter().enumerate() {
            let name = format!("{}_{}", waiting.name, waiting.labels[i]);
            let answer = |tree: &Tree| {
                let mut all = BTreeSet::new();
                tree.answers(&mut all);
                let one = all.pop_first().filter(|_| all.is_empty())?;
                match terms.get(one) {
                    Term::Lit(Lit::Text(word)) => Some(word.clone()),
                    _ => None,
                }
            };
            // The same answer again is the one above the choice.
            let whole = answer(&p.tree);
            match p.tree.words().filter(|_| p.asks_provider) {
                Some(all) => {
                    for (b, (word, tree)) in all.into_iter().enumerate() {
                        let name = names.take(format!("{name}_{}", slug(word)));
                        let answer = whole.clone().or_else(|| answer(tree));
                        let mut action = action(name, p.at, answer, false);
                        action.branch = Some(b);
                        steps.push((action, Some(i), tree));
                    }
                }
                None => {
                    let name = names.take(name);
                    steps.push((action(name, p.at, whole, false), Some(i), &p.tree));
                }
            }
            if let Some(tree) = &p.crash {
                let name = format!("{}_crash_at_{}", waiting.name, waiting.labels[i]);
                steps.push((action(names.take(name), p.at, None, true), Some(i), tree));
            }
        }
        for (mut action, from, tree) in steps {
            action.pause = from;
            let params = waiting.params(from.is_none());
            action.params = params.clone();
            let (mut head, name) = (action.name.clone(), &action.name);
            if !params.is_empty() {
                let given: Vec<_> = params.iter().map(|(p, _)| *p).collect();
                head = format!("{name}({})", given.join(", "));
                let any: Vec<_> = params
                    .iter()
                    .map(|(p, s)| format!("{p} \\in {s}"))
                    .collect();
                next.push(format!("\\E {} : {head}", any.join(", ")));
            } else {
                next.push(head.clone());
            }
            let place = source.place(action.at);
            out.push_str(&format!(
                "\n\\* {}:{}  {}\n{head} ==\n",
                source.label, place.line, place.text
            ));
            let (at, slot) = (&waiting.at, waiting.slot());
            let mut guards = Vec::new();
            match from {
                None => {
                    guards.extend(left[f].iter().map(|left| format!("{left} > 0")));
                    if let Some(c) = &flow.consumer {
                        let row = program.topics[c.topic].each.map_or("", |_| "[key]");
                        guards.push(format!("{}{row}[level] > 0", w.queues[c.topic]));
                    }
                    if waiting.waits() {
                        let other = slot.replace("self", "other");
                        guards.push(format!("{at}{slot} = {IDLE}"));
                        // Runs are all the same, so the first free place is the one taken.
                        guards.push(format!(
                            "\\A other \\in 1..(self - 1) : {at}{other} # {IDLE}"
                        ));
                        if let Some((tries, ..)) = &waiting.message {
                            // Messages of one try go one at a time, but for those that
                            // wait for a provider.
                            let asked = pauses.iter().zip(&waiting.places);
                            let asked = asked.filter(|(p, _)| p.asks_provider);
                            let mut free = vec![IDLE];
                            free.extend(asked.map(|(_, place)| place.as_str()));
                            guards.push(format!(
                                "\\A other \\in 1..{} : {at}{other} \\in {{{}}} \\/ {tries}{other} # level",
                                waiting.runs,
                                free.join(", ")
                            ));
                        }
                    }
                }
                Some(i) => {
                    guards.push(format!("{at}{slot} = {}", waiting.places[i]));
                    if action.crash {
                        let times = program.crashes.as_ref().map_or(0, |c| c.times);
                        guards.push(format!("{crashes} < {times}"));
                    }
                }
            }
            if let (None, Some(when)) = (from, walked[f].when) {
                let taken = Named {
                    level: "level".into(),
                    ..Named::default()
                };
                guards.push(w.scope(None, when, &taken));
            }
            for g in guards {
                out.push_str(&format!("    /\\ {g}\n"));
            }
            let now = Now {
                flow: f,
                waiting,
                pauses,
                from,
                crash: action.crash,
                only: None,
            };
            for line in w.step(tree, &variables, &now) {
                out.push_str(&format!("    {line}\n"));
            }
            let mut changed = Changes::new();
            super::changes(tree, &mut changed);
            changes.push(changed);
            actions.push(action);
        }
    }
    let scenarios = (!program.scenarios.is_empty()).then(|| {
        w.scenarios(
            program, walked, &flows, &actions, &variables, &scenes, &module, &mut names,
        )
    });
    out.push_str("\nNext ==\n");
    for line in &next {
        out.push_str(&format!("    \\/ {line}\n"));
    }
    out.push_str("\nSpec == Init /\\ [][Next]_vars\n");
    for (n, rule) in program.nevers.iter().enumerate() {
        let place = source.place(rule.at);
        out.push_str(&format!(
            "\n\\* {}:{}  {}\n{} == ~{}\n",
            source.label,
            place.line,
            place.text,
            rules[n],
            w.scope(None, never[n], &Named::default())
        ));
    }
    let guards = w.guards(program, walked, &flows, &left, &mut names, &mut out);
    out.push_str("====\n");

    let mut checks = vec![ModelCheck {
        mutant: None,
        name: String::new(),
        cfg: w.cfg(On::Nothing, &rules),
        control: None,
        scenario: None,
        expects: None,
    }];
    let mut check_names = Names::default();
    for (m, mutant) in program.mutants.iter().enumerate() {
        let name = check_names.take(short(&slug(&mutant.label)));
        let on = match mutant.of.is_empty() {
            true => vec![m],
            false => mutant.of.clone(),
        };
        for (i, rule) in mutant.breaks.iter().enumerate() {
            let name = name.clone();
            checks.push(ModelCheck {
                mutant: Some((m, *rule)),
                // `-` is in no name, so this never meets another mutant.
                name: if i == 0 {
                    name
                } else {
                    format!("{name}-{}", i + 1)
                },
                cfg: w.cfg(On::Mutants(&on), std::slice::from_ref(&rules[*rule])),
                scenario: None,
                expects: None,
                control: (on.iter().any(|m| w.data.contains_key(m)))
                    .then(|| w.cfg(On::DataOf(&on), std::slice::from_ref(&rules[*rule]))),
            });
        }
    }
    for (i, scenario) in program.scenarios.iter().enumerate() {
        let all = scenarios.as_ref().expect("there are scenarios");
        checks.push(ModelCheck {
            mutant: None,
            name: check_names.take(short(&slug(&scenario.label))),
            cfg: all.stops(i, scenario.steps.len()),
            control: None,
            scenario: Some(i),
            expects: all.expected(i),
        });
    }
    let model = Model {
        scenarios,
        module,
        tla: out,
        variables,
        actions,
        rules,
        checks,
        guards,
    };
    (model, changes)
}

/// The name of a check. A manifest takes 128 characters, with what goes around
/// it, so a long one keeps its first words, each of them whole.
fn short(name: &str) -> String {
    const MOST: usize = 80;
    let mut out = String::new();
    for word in name.to_lowercase().split('_') {
        if out.len() + word.len() >= MOST {
            break;
        }
        if !out.is_empty() {
            out.push('_');
        }
        out.push_str(word);
    }
    match out.is_empty() {
        true => "check".into(),
        false => out,
    }
}

fn text(t: &str) -> String {
    format!("\"{}\"", t.replace('\\', "\\\\").replace('"', "\\\""))
}

/// `prefix` before the first line, and the others under it.
fn hang(prefix: &str, lines: Vec<String>) -> Vec<String> {
    let pad = " ".repeat(prefix.len());
    lines
        .into_iter()
        .enumerate()
        .map(|(i, l)| format!("{}{l}", if i == 0 { prefix } else { &pad }))
        .collect()
}

impl Scenarios {
    /// The configuration that holds every `expect` of scenario `i`.
    pub fn expected(&self, i: usize) -> Option<String> {
        let rules: Vec<_> = self.expects[i]
            .iter()
            .map(|(rule, _)| rule.as_str())
            .collect();
        let all = rules.join("\n  ");
        (!rules.is_empty()).then(|| format!("{}INVARIANTS\n  {all}\n", self.cfg[i]))
    }

    /// The configuration that asks whether scenario `i` never gets past its
    /// first `steps` steps.
    pub fn stops(&self, i: usize, steps: usize) -> String {
        format!(
            "{}INVARIANTS\n  {}\n",
            self.cfg[i],
            self.never[i][steps - 1]
        )
    }
}

impl Writer<'_> {
    /// A module where the model only does what a scenario lets it. The flows it
    /// calls begin when it calls them, and a call ends when its run does, or when
    /// it waits for a provider that the scenario speaks for. Time passes only
    /// while the scenario waits for something. Nothing goes wrong and nobody dies.
    #[allow(clippy::too_many_arguments)]
    fn scenarios(
        &self,
        program: &Program,
        walked: &[Walked],
        flows: &[Waiting],
        actions: &[Action],
        variables: &[Variable],
        scenes: &[Vec<Asked>],
        model: &str,
        names: &mut Names,
    ) -> Scenarios {
        let module = format!("{model}_scenarios");
        let most = (program.scenarios.iter().flat_map(|s| &s.steps))
            .map(|s| match &s.kind {
                SceneKind::Calls(all) => all.len(),
                _ => 1,
            })
            .max()
            .unwrap_or(1);
        let mut tla = format!(
            "---- MODULE {module} ----\n\\* Generated, as {model}. The scenarios of the file.\n\
             EXTENDS {model}\n\n\\* The step to do now, its calls that have not begun, the run that each \
             one began,\n\\* and what an `expect` finds.\nVARIABLES now, left, who, {FOUND}\n\n\
             Nobody == [call \\in 1..{most} |-> 0]\n"
        );
        // A request that is refused, or that changes nothing, is a call too.
        let nothing: Vec<String> = (0..flows.len())
            .map(|f| {
                let mut paths = Vec::new();
                walked[f].start.no_steps(&mut Vec::new(), &mut paths);
                let ways = paths.iter().map(|(_, conds)| {
                    let conds = conds.iter().map(|(cond, holds)| {
                        let cond = self.scope(None, *cond, &Named::default());
                        if *holds { cond } else { format!("~{cond}") }
                    });
                    let all: Vec<_> = conds.chain(["TRUE".to_string()]).collect();
                    format!("({})", all.join(" /\\ "))
                });
                let ways: Vec<_> = ways.chain(["FALSE".to_string()]).collect();
                let name = names.take(format!("Nothing_{}", flows[f].name));
                let param = if flows[f].rows.is_some() { "(key)" } else { "" };
                tla.push_str(&format!("\n{name}{param} == {}\n", ways.join(" \\/ ")));
                name
            })
            .collect();
        let mut out = Scenarios {
            module,
            tla,
            never: Vec::new(),
            expects: Vec::new(),
            cfg: Vec::new(),
            told: HashMap::new(),
            answers: Vec::new(),
        };
        for (i, scenario) in program.scenarios.iter().enumerate() {
            self.scenario(
                (i, &scenario.steps, &scenes[i]),
                (program, walked, flows, actions, variables),
                &nothing,
                names,
                &mut out,
                most,
            );
        }
        out.tla.push_str("====\n");
        out
    }

    #[allow(clippy::type_complexity, clippy::too_many_arguments)]
    fn scenario(
        &self,
        (i, steps, asked): (usize, &[Scene], &[Asked]),
        (program, walked, flows, actions, variables): (
            &Program,
            &[Walked],
            &[Waiting],
            &[Action],
            &[Variable],
        ),
        nothing: &[String],
        names: &mut Names,
        out: &mut Scenarios,
        most: usize,
    ) {
        let name = names.take(format!("Scenario_{}", i + 1));
        let next_name = names.take(format!("{name}_next"));
        let speaks = |f: FunctionId| {
            (steps.iter()).any(|s| match s.kind {
                SceneKind::Answers(p, _) | SceneKind::Called(p) => p == f,
                _ => false,
            })
        };
        let provider = |a: &Action| {
            let pause = a.pause.map(|p| &walked[a.flow].pauses[p])?;
            pause.provider.filter(|_| !a.crash)
        };
        let numbered = || steps.iter().enumerate().map(|(n, s)| (n + 1, &s.kind));
        let calls = |n: usize| match steps.get(n - 1).map(|s| &s.kind) {
            Some(SceneKind::Calls(all)) => format!("1..{}", all.len()),
            _ => "{}".into(),
        };
        let plain = |id: Id| self.scope(None, id, &Named::default());
        let on = |n: usize| {
            format!(
                "now' = {} /\\ left' = {} /\\ who' = Nobody",
                n + 1,
                calls(n + 1)
            )
        };

        // What an `expect` finds, whenever the scenario is at it.
        let found = asked
            .iter()
            .enumerate()
            .filter_map(|(n, a)| Some((n + 1, a.found?)));
        let found: Vec<_> = found
            .map(|(n, id)| format!("now = {n} -> {}", plain(id)))
            .collect();
        // A `CASE` with nothing but `OTHER` is not TLA+.
        let found = match found.is_empty() {
            true => NOBODY.to_string(),
            false => format!("CASE {} [] OTHER -> {NOBODY}", found.join(" [] ")),
        };
        let finds = names.take(format!("Finds_{}", i + 1));
        out.tla.push_str(&format!("\n{finds} == {found}\n"));

        let mut next: Vec<String> = Vec::new();
        let (tla, told) = (&mut out.tla, &mut out.told);
        let mut step = |wanted: String, params: &[(&str, String)], body: String, is: Told| {
            let step = names.take(format!("S{}_{wanted}", i + 1));
            let given: Vec<_> = params.iter().map(|(p, _)| *p).collect();
            let any: Vec<_> = params
                .iter()
                .map(|(p, s)| format!("{p} \\in {s}"))
                .collect();
            let (head, all) = match params.is_empty() {
                true => (step.clone(), step.clone()),
                false => {
                    let head = format!("{step}({})", given.join(", "));
                    (head.clone(), format!("\\E {} : {head}", any.join(", ")))
                }
            };
            tla.push_str(&format!("\n{head} == {body} /\\ {FOUND}' = {finds}'\n"));
            next.push(all);
            told.insert(step, is);
        };
        let invoked = |a: &Action| {
            let params = a.params.clone();
            let given: Vec<_> = params.iter().map(|(p, _)| *p).collect();
            let call = match given.is_empty() {
                true => a.name.clone(),
                false => format!("{}({})", a.name, given.join(", ")),
            };
            (params, call)
        };

        // What the system does by itself, and time while the scenario waits.
        let waits: Vec<_> = numbered()
            .filter(|(_, kind)| matches!(kind, SceneKind::Until(..)))
            .map(|(n, _)| n.to_string())
            .collect();
        for (a, action) in actions.iter().enumerate() {
            let when = match action.pause {
                None if program.flows[action.flow].start == Start::Message => String::new(),
                None if program.flows[action.flow].start != Start::Clock || waits.is_empty() => {
                    continue;
                }
                None => format!("now \\in {{{}}} /\\ ", waits.join(", ")),
                Some(_) if action.crash || provider(action).is_some_and(speaks) => continue,
                Some(_) => String::new(),
            };
            let (params, call) = invoked(action);
            let body = format!("{when}{call} /\\ UNCHANGED <<now, left, who>>");
            step(action.name.clone(), &params, body, Told::Action(a, None));
        }
        for (n, kind) in numbered() {
            match kind {
                SceneKind::Calls(all) => {
                    let mut over = Vec::new();
                    for (c, (f, id)) in all.iter().enumerate() {
                        let (waiting, c) = (&flows[*f], c + 1);
                        let id = id.as_ref().map(|id| text(id));
                        let given = |run: Option<&str>| {
                            let all: Vec<_> = id.as_deref().into_iter().chain(run).collect();
                            match all.is_empty() {
                                true => String::new(),
                                false => format!("({})", all.join(", ")),
                            }
                        };
                        let first = actions
                            .iter()
                            .position(|a| a.flow == *f && a.pause.is_none());
                        let first = first.expect("every flow has its first step");
                        let now = format!("now = {n} /\\ {c} \\in left");
                        let rest = format!("now' = now /\\ left' = left \\ {{{c}}}");
                        let (params, run, who) = match waiting.waits() {
                            true => (
                                vec![("self", format!("1..{}", waiting.runs))],
                                Some("self"),
                                format!("who' = [who EXCEPT ![{c}] = self]"),
                            ),
                            false => (Vec::new(), None, "who' = who".into()),
                        };
                        step(
                            format!("call_{n}_{c}"),
                            &params,
                            format!(
                                "{now} /\\ {}{} /\\ {rest} /\\ {who}",
                                waiting.name,
                                given(run)
                            ),
                            Told::Action(first, None),
                        );
                        step(
                            format!("nothing_{n}_{c}"),
                            &[],
                            format!(
                                "{now} /\\ ({}{}) /\\ UNCHANGED vars /\\ {rest} /\\ who' = who",
                                nothing[*f],
                                given(None)
                            ),
                            Told::Nothing(*f, all[c - 1].1.clone()),
                        );
                        if waiting.waits() {
                            let held = walked[*f].pauses.iter().zip(&waiting.places);
                            let held = held.filter(|(p, _)| p.provider.is_some_and(speaks));
                            let mut places: Vec<_> = held.map(|(_, at)| at.as_str()).collect();
                            places.push(IDLE);
                            let row = id.as_ref().map(|id| format!("[{id}]")).unwrap_or_default();
                            over.push(format!(
                                "(IF who[{c}] = 0 THEN TRUE ELSE {}{row}[who[{c}]] \\in {{{}}})",
                                waiting.at,
                                places.join(", ")
                            ));
                        }
                    }
                    over.push("UNCHANGED vars".into());
                    let body = format!(
                        "now = {n} /\\ left = {{}} /\\ {} /\\ {}",
                        over.join(" /\\ "),
                        on(n)
                    );
                    step(format!("over_{n}"), &[], body, Told::Silent);
                }
                SceneKind::Called(p) => {
                    let places = flows.iter().zip(walked).filter_map(|(w, walked)| {
                        let at: Vec<_> = (walked.pauses.iter().zip(&w.places))
                            .filter(|(pause, _)| pause.provider == Some(*p))
                            .map(|(_, place)| place.as_str())
                            .collect();
                        let some = format!("\\in {{{}}}", at.join(", "));
                        (!at.is_empty()).then(|| w.someone(&some))
                    });
                    let places: Vec<_> = places.chain(["FALSE".to_string()]).collect();
                    let body = format!(
                        "now = {n} /\\ ({}) /\\ {} /\\ UNCHANGED vars",
                        places.join(" \\/ "),
                        on(n)
                    );
                    step(format!("called_{n}"), &[], body, Told::Silent);
                }
                SceneKind::Answers(p, word) => {
                    // The action of the model may have other answers in it.
                    let asked = actions.iter().enumerate();
                    for (a, action) in asked.filter(|(_, a)| provider(a) == Some(*p)) {
                        if action.answer.as_ref().is_some_and(|a| a != word) {
                            continue;
                        }
                        let (waiting, pauses) = (&flows[action.flow], &walked[action.flow].pauses);
                        let from = action.pause.expect("it was asked in a pause");
                        let now = Now {
                            flow: action.flow,
                            waiting,
                            pauses,
                            from: Some(from),
                            crash: false,
                            only: Some(word),
                        };
                        let tree = match (&pauses[from].tree, action.branch) {
                            // The choice is of the flow, after one answer. All its
                            // branches are here, under that answer.
                            (Tree::Answered(..), Some(b)) if b > 0 => continue,
                            (tree @ Tree::Answered(..), _) | (tree, None) => tree,
                            (tree, Some(b)) => tree.words().expect("it is a choice")[b].1,
                        };
                        let (params, _) = invoked(action);
                        let lines = self.step(tree, variables, &now).join("\n        ");
                        let (at, slot) = (&waiting.at, waiting.slot());
                        let body = format!(
                            "\n    /\\ now = {n} /\\ {at}{slot} = {}\n    /\\ {}\n        {lines}\n    /\\ {}\n   ",
                            waiting.places[from],
                            "TRUE",
                            on(n)
                        );
                        step(
                            format!("answer_{n}"),
                            &params,
                            body,
                            Told::Action(a, Some(word.clone())),
                        );
                    }
                }
                SceneKind::Until(..) | SceneKind::Expect { .. } => {
                    let is = plain(asked[n - 1].is.expect("it was read"));
                    let body = format!("now = {n} /\\ {is} /\\ {} /\\ UNCHANGED vars", on(n));
                    step(format!("past_{n}"), &[], body, Told::Silent);
                }
            }
        }
        let next = next.join("\n    \\/ ");
        out.tla.push_str(&format!(
            "\n{next_name} ==\n    \\/ {next}\n\n{name} ==\n    \
             /\\ Init /\\ now = 1 /\\ left = {} /\\ who = Nobody /\\ {FOUND} = {finds}\n    \
             /\\ [][{next_name}]_<<vars, now, left, who, {FOUND}>>\n",
            calls(1)
        ));
        let mut never = Vec::new();
        let mut expects = Vec::new();
        for (n, kind) in numbered() {
            let stop = names.take(format!("Stops_{}_{n}", i + 1));
            out.tla.push_str(&format!("\n{stop} == now # {}\n", n + 1));
            never.push(stop);
            if let SceneKind::Expect { .. } = kind {
                let is = plain(asked[n - 1].is.expect("it was read"));
                let rule = names.take(format!("Expects_{}_{n}", i + 1));
                out.tla
                    .push_str(&format!("\n{rule} == now = {n} => {is}\n"));
                expects.push((rule, n - 1));
            }
        }
        out.never.push(never);
        out.expects.push(expects);
        let design = self.cfg(On::Scenario, &[]);
        let constants = design.replace("SPECIFICATION Spec", &format!("SPECIFICATION {name}"));
        out.cfg.push(constants.replace("INVARIANTS\n", ""));

        // The same path, with what each call is told written down.
        let module = format!(
            "{}_answers_{}",
            out.module.trim_end_matches("_scenarios"),
            i + 1
        );
        let mut mine = |name: &str| names.take(format!("{name}_{}", i + 1));
        let said = mine("said");
        let [one, before, no] = ["told_call", "told_before", "told_no"].map(&mut mine);
        let [spec, known, says] = ["Answers", "Known", "Says"].map(&mut mine);
        let blank = format!("[call \\in 1..{most} |-> {NOBODY}]");
        let mut tla = format!(
            "---- MODULE {module} ----\n\\* Generated. What the design says to each call of {name}.\n\
             EXTENDS {}\n\nVARIABLE {said}\n",
            out.module
        );
        let (mut scenes, mut cases) = (Vec::new(), Vec::new());
        for (n, kind) in numbered() {
            let SceneKind::Calls(all) = kind else {
                continue;
            };
            let mut refused = Vec::new();
            for (c, (f, id)) in all.iter().enumerate() {
                let mut paths = Vec::new();
                walked[*f].start.no_steps(&mut Vec::new(), &mut paths);
                let ways = paths
                    .iter()
                    .filter(|(at, _)| at.is_some())
                    .map(|(_, conds)| {
                        let conds = conds.iter().map(|(cond, holds)| {
                            let cond = self.scope(None, *cond, &Named::default());
                            if *holds { cond } else { format!("~{cond}") }
                        });
                        let all: Vec<_> = conds.chain(["TRUE".to_string()]).collect();
                        format!("({})", all.join(" /\\ "))
                    });
                let ways: Vec<_> = ways.chain(["FALSE".to_string()]).collect();
                let refuses = mine(&format!("Refuses_{n}_{}", c + 1));
                let (param, given) = match id {
                    Some(id) => ("(key)", format!("({})", text(id))),
                    None => ("", String::new()),
                };
                tla.push_str(&format!("\n{refuses}{param} == {}\n", ways.join(" \\/ ")));
                refused.push(format!("{one} = {} -> {refuses}{given}", c + 1));
            }
            let refused = refused.join(" [] ");
            let step = mine(&format!("Says_{n}"));
            tla.push_str(&format!(
                "\n{step} ==\n    LET {one} == CHOOSE c \\in left : c \\notin left'\n        \
                 {before} == IF left = {} THEN {blank} ELSE {said}\n        \
                 {no} == CASE {refused}\n    \
                 IN [{before} EXCEPT ![{one}] = IF {no} /\\ UNCHANGED vars THEN \"refused\" ELSE \"accepted\"]\n",
                calls(n)
            ));
            cases.push(format!(
                "now = {n} /\\ now' = {n} /\\ left' # left -> {step}"
            ));
            let over = format!("now = {} /\\ left = {}", n + 1, calls(n + 1));
            scenes.push((n - 1, all.len(), over));
        }
        tla.push_str(&format!(
            "\n{says} == CASE {} [] OTHER -> {said}\n\n{spec} ==\n    \
             /\\ Init /\\ now = 1 /\\ left = {} /\\ who = Nobody /\\ {FOUND} = {finds} /\\ {said} = {blank}\n    \
             /\\ [][{next_name} /\\ {said}' = {says}]_<<vars, now, left, who, {FOUND}, {said}>>\n",
            cases.join(" [] "),
            calls(1)
        ));
        let cfg = design.replace("SPECIFICATION Spec", &format!("SPECIFICATION {spec}"));
        out.answers.push(Answers {
            module,
            said,
            cfg: format!("{}INVARIANTS\n  {known}\n", cfg.replace("INVARIANTS\n", "")),
            known,
            tla,
            scenes,
            most,
        });
    }

    fn cfg(&self, on: On, rules: &[String]) -> String {
        let mut out = String::from("SPECIFICATION Spec\n");
        let faults = self.terms.has(&Term::Faults);
        if faults || !self.mutants.is_empty() {
            out.push_str("CONSTANTS\n");
        }
        let mut set = |name: &str, is: bool| {
            let value = if is { "TRUE" } else { "FALSE" };
            out.push_str(&format!("  {name} = {value}\n"));
        };
        for (m, name) in self.mutants.iter().enumerate() {
            if let Some(name) = name {
                set(name, matches!(on, On::Mutants(all) if all.contains(&m)));
            }
        }
        for (m, name) in &self.data {
            let on = matches!(on, On::Mutants(all) | On::DataOf(all) if all.contains(m));
            set(name, on);
        }
        if faults {
            set(FAULTS, on != On::Scenario);
        }
        out.push_str("INVARIANTS\n");
        for r in rules {
            out.push_str(&format!("  {r}\n"));
        }
        out
    }

    fn tree(&self, t: &Tree, variables: &[Variable], now: &Now, named: &Named) -> Vec<String> {
        match t {
            t if t.is_off() => vec!["/\\ FALSE".into()],
            Tree::Off | Tree::Refused(_) => unreachable!("they are off"),
            Tree::Leaf(writes, stop) => {
                let mut out = Vec::new();
                let mut same = Vec::new();
                for v in variables {
                    let new = match v.is {
                        Is::Field(var) => writes.iter().find(|(w, _)| *w == var).map(|(_, w)| {
                            let w: Vec<_> = w.iter().map(|w| (w.path.clone(), w.value)).collect();
                            self.written(&v.name, &w, named)
                        }),
                        Is::Left(f) => {
                            (f == now.flow && now.from.is_none()).then(|| format!("{} - 1", v.name))
                        }
                        Is::Crashes => now.crash.then(|| format!("{} + 1", v.name)),
                        Is::At(f) => (f == now.flow && (stop.is_some() || now.from.is_some()))
                            .then(|| match stop {
                                Some(stop) => now.waiting.places[stop.pause].clone(),
                                None => IDLE.into(),
                            })
                            .map(|to| self.own(v, now, &to)),
                        Is::Try(f) if f != now.flow => None,
                        // The try of the message, from when it is taken to its end.
                        Is::Try(_) => match (stop, now.from) {
                            (Some(_), None) => Some(self.own(v, now, "level")),
                            (None, Some(_)) => Some(self.own(v, now, "0")),
                            _ => None,
                        },
                        Is::Kept(f, local) => (f == now.flow)
                            .then(|| {
                                let next = stop
                                    .as_ref()
                                    .filter(|stop| now.pauses[stop.pause].keeps.contains(&local));
                                match next.and_then(|stop| stop.locals.get(&local)) {
                                    Some(value) => {
                                        let same = *self.terms.get(*value) == Term::Kept(local);
                                        (!same || now.from.is_none())
                                            .then(|| self.term(*value, named))
                                    }
                                    None => now
                                        .from
                                        .is_some_and(|i| now.pauses[i].keeps.contains(&local))
                                        .then(|| NOBODY.into()),
                                }
                            })
                            .flatten()
                            .map(|to| self.own(v, now, &to)),
                    };
                    match new {
                        Some(new) => out.push(format!("/\\ {}' = {new}", v.name)),
                        None => same.push(v.name.as_str()),
                    }
                }
                if !same.is_empty() {
                    out.push(format!("/\\ UNCHANGED <<{}>>", same.join(", ")));
                }
                out
            }
            Tree::Answered(answer, t) => {
                let mut out = Vec::new();
                match (now.only, self.terms.get(*answer)) {
                    (None, _) => {}
                    (Some(only), Term::Lit(Lit::Text(word))) if word == only => {}
                    (Some(_), Term::Lit(_)) => return vec!["/\\ FALSE".into()],
                    (Some(only), _) => {
                        out.push(format!(
                            "/\\ {} = {}",
                            self.term(*answer, named),
                            text(only)
                        ));
                    }
                }
                out.extend(self.tree(t, variables, now, named));
                out
            }
            Tree::May(faults, no, yes) => {
                let mut wrong = vec![format!("/\\ {}", self.term(*faults, named))];
                wrong.extend(self.tree(yes, variables, now, named));
                let mut all = hang("\\/ ", self.tree(no, variables, now, named));
                all.extend(hang("\\/ ", wrong));
                hang("/\\ ", all)
            }
            Tree::Or(all) => {
                let rest = |t: &Tree| self.tree(t, variables, now, named);
                let all = all.iter().flat_map(|(_, t)| hang("\\/ ", rest(t)));
                hang("/\\ ", all.collect())
            }
            Tree::If(cond, yes, no) => {
                let c = self.term(*cond, named);
                let rest = |t: &Tree| self.tree(t, variables, now, named);
                let guard = |g: String, t: &Tree| {
                    let mut out = vec![format!("/\\ {g}")];
                    out.extend(rest(t));
                    out
                };
                match (&**yes, &**no) {
                    (yes, no) if no.is_off() => guard(c, yes),
                    (yes, no) if yes.is_off() => guard(format!("~{c}"), no),
                    (yes, no) => {
                        let mut lines = vec![format!("IF {c}")];
                        lines.extend(hang("THEN ", rest(yes)));
                        lines.extend(hang("ELSE ", rest(no)));
                        hang("/\\ ", lines)
                    }
                }
            }
        }
    }

    /// The variable of a flow with another value for the run of this step.
    fn own(&self, v: &Variable, now: &Now, to: &str) -> String {
        format!("[{} EXCEPT !{} = {to}]", v.name, now.waiting.slot())
    }

    fn uses_quiet(&self) -> bool {
        self.terms.has(&Term::Quiet)
    }

    /// A rule for each `return refused()`: that it never happens.
    fn guards(
        &self,
        program: &Program,
        walked: &[Walked],
        flows: &[Waiting],
        left: &[Option<String>],
        names: &mut Names,
        out: &mut String,
    ) -> Vec<Guard> {
        let mut guards = Vec::new();
        for (f, flow) in program.flows.iter().enumerate() {
            let mut paths = Vec::new();
            walked[f].start.no_steps(&mut Vec::new(), &mut paths);
            let mut places = Vec::new();
            refusals(&flow.steps, &mut places);
            for at in places {
                let ways = paths
                    .iter()
                    .filter(|(a, _)| *a == Some(at))
                    .map(|(_, conds)| {
                        let mut all: Vec<String> = Vec::new();
                        all.extend(left[f].iter().map(|l| format!("{l} > 0")));
                        // Without a free place the request does not come in now.
                        all.extend(flows[f].waits().then(|| {
                            let (at, slot, runs) = (&flows[f].at, flows[f].slot(), flows[f].runs);
                            format!("(\\E self \\in 1..{runs} : {at}{slot} = {IDLE})")
                        }));
                        all.extend(conds.iter().map(|(cond, holds)| {
                            let cond = self.scope(None, *cond, &Named::default());
                            if *holds { cond } else { format!("~{cond}") }
                        }));
                        all.push("TRUE".into());
                        format!("({})", all.join(" /\\ "))
                    });
                let ways: Vec<_> = ways.collect();
                let never = (!ways.is_empty()).then(|| {
                    let name = names.take(format!("Unrefused_{}", guards.len() + 1));
                    let ways = ways.join(" \\/ ");
                    out.push_str(&match flow.each {
                        Some(e) => {
                            format!("\n{name} == ~(\\E key \\in {} : {ways})\n", self.rows[e])
                        }
                        None => format!("\n{name} == ~({ways})\n"),
                    });
                    name
                });
                guards.push(Guard { at, never });
            }
        }
        guards
    }

    fn written(&self, var: &str, writes: &[(Path, Id)], named: &Named) -> String {
        writes.iter().fold(var.to_string(), |now, (path, value)| {
            let value = self.term(*value, named);
            match path.is_empty() {
                false => format!("[{now} EXCEPT !{} = {value}]", self.at(path, named)),
                true => value,
            }
        })
    }

    fn at(&self, path: &Path, named: &Named) -> String {
        path.iter()
            .map(|i| format!("[{}]", self.term(*i, named)))
            .collect()
    }

    /// What a flow does, with a name for each value that it uses more than once.
    fn step(&self, t: &Tree, variables: &[Variable], now: &Now) -> Vec<String> {
        let mut roots = Vec::new();
        roots_of(t, now.pauses, &mut roots);
        let slot = now.waiting.slot();
        let outside = Named {
            kept: (now.waiting.kept.iter())
                .map(|(local, name)| (*local, format!("{name}{slot}")))
                .collect(),
            level: match (&now.waiting.message, now.from) {
                (Some((tries, ..)), Some(_)) => format!("{tries}{slot}"),
                _ => "level".into(),
            },
            ..Named::default()
        };
        let (named, lets) = self.names(None, &roots, &outside);
        let lines = self.tree(t, variables, now, &named);
        if lets.is_empty() {
            return lines;
        }
        let mut out = hang("LET ", lets);
        out.push("IN".into());
        out.extend(hang("  ", lines));
        hang("/\\ ", out)
    }

    /// A term where the variable of `depth` begins to exist, or none does.
    fn scope(&self, depth: Option<usize>, id: Id, outer: &Named) -> String {
        let (named, lets) = self.names(depth, &[id], outer);
        let body = self.term(id, &named);
        match lets.is_empty() {
            true => body,
            false => format!("(LET {} IN {body})", lets.join(" ")),
        }
    }

    /// Names the terms used more than once that can be written in this scope and
    /// not in one around it, and gives their definitions.
    fn names(&self, depth: Option<usize>, roots: &[Id], outer: &Named) -> (Named, Vec<String>) {
        let mut uses: BTreeMap<Id, usize> = BTreeMap::new();
        let mut seen = HashSet::new();
        let mut todo = roots.to_vec();
        while let Some(id) = todo.pop() {
            if outer.terms.contains_key(&id) {
                continue;
            }
            *uses.entry(id).or_default() += 1;
            let term = self.terms.get(id);
            // Inside another one of the same depth, that depth is another variable.
            let hidden = matches!(term, Term::Rows(_, _, d, _) if Some(*d) == depth);
            if seen.insert(id) && !hidden {
                term.parts(&mut todo);
            }
        }
        let mut named = outer.clone();
        let mut lets = Vec::new();
        // What a term is made of has a smaller id, so its name is ready.
        for (id, uses) in uses {
            let size = self.size(id);
            if uses > 1 && size.nodes >= WORTH_A_NAME && size.free.last().copied() == depth {
                self.lets.set(self.lets.get() + 1);
                let name = format!("v{}", self.lets.get());
                lets.push(format!("{name} == {}", self.term(id, &named)));
                named.terms.insert(id, name);
            }
        }
        (named, lets)
    }

    fn size(&self, id: Id) -> Size {
        if let Some(known) = self.sizes.borrow().get(&id) {
            return known.clone();
        }
        let term = self.terms.get(id);
        let mut inside = Vec::new();
        term.parts(&mut inside);
        let mut size = Size {
            nodes: 1,
            free: Vec::new(),
        };
        for p in inside {
            let p = self.size(p);
            size.nodes = size.nodes.saturating_add(p.nodes);
            size.free.extend(p.free);
        }
        match term {
            Term::Each(depth) => size.free.push(*depth),
            Term::Rows(_, _, depth, _) => size.free.retain(|d| d != depth),
            _ => {}
        }
        size.free.sort_unstable();
        size.free.dedup();
        self.sizes.borrow_mut().insert(id, size.clone());
        size
    }

    fn term(&self, id: Id, named: &Named) -> String {
        if let Some(name) = named.terms.get(&id) {
            return name.clone();
        }
        let of = |id: &Id| self.term(*id, named);
        match self.terms.get(id) {
            Term::Lit(Lit::Number(n)) if *n < 0 => format!("(0 - {})", -n),
            Term::Lit(Lit::Number(n)) => n.to_string(),
            Term::Lit(Lit::Bool(b)) => if *b { "TRUE" } else { "FALSE" }.into(),
            Term::Lit(Lit::Text(s)) => text(s),
            Term::Key => "key".into(),
            Term::Kept(local) => named.kept[local].clone(),
            Term::Quiet => self.quiet.clone(),
            Term::Faults => FAULTS.into(),
            Term::Running(f) => self.running[f].clone(),
            Term::Each(depth) => named.rows[depth].clone(),
            Term::On(m) => self.mutants[*m].clone().expect("it has a switch"),
            Term::Data(m) => self.data[m].clone(),
            Term::Read(var, writes, path) => {
                let var = match var {
                    Var::Field(e, f) => &self.fields[*e][*f],
                    Var::Queue(t) => &self.queues[*t],
                };
                let now = self.written(var, writes, named);
                format!("{now}{}", self.at(path, named))
            }
            Term::Try => named.level.clone(),
            Term::Not(a) => format!("(~{})", of(a)),
            Term::Minus(a) => format!("(0 - {})", of(a)),
            Term::If(c, a, b) => format!("(IF {} THEN {} ELSE {})", of(c), of(a), of(b)),
            Term::Binary(op, a, b) => {
                let op = match op {
                    Op::And => "/\\",
                    Op::Or => "\\/",
                    Op::Equal => "=",
                    Op::Different => "#",
                    Op::Less => "<",
                    Op::LessOrEqual => "<=",
                    Op::More => ">",
                    Op::MoreOrEqual => ">=",
                    Op::Plus => "+",
                    Op::Minus => "-",
                    Op::Times => "*",
                };
                format!("({} {op} {})", of(a), of(b))
            }
            Term::Among(a, items) => {
                let items: Vec<_> = items.iter().map(of).collect();
                format!("({} \\in {{{}}})", of(a), items.join(", "))
            }
            Term::Rows(over, entity, depth, body) => {
                let rows = &self.rows[*entity];
                // A value read here may have a `some` of its own, at the same depth.
                let row = format!("x{}", id.0);
                let mut inside = named.clone();
                (inside.terms).retain(|t, _| !self.size(*t).free.contains(depth));
                inside.rows.insert(*depth, row.clone());
                let body = self.scope(Some(*depth), *body, &inside);
                match over {
                    Over::Some => format!("(\\E {row} \\in {rows} : {body})"),
                    Over::Every => format!("(\\A {row} \\in {rows} : {body})"),
                    Over::Count => format!("Cardinality({{{row} \\in {rows} : {body}}})"),
                }
            }
        }
    }
}

/// How long a term is as text, and the variables of `some`, `every` and
/// `filter` that it needs from outside.
#[derive(Clone)]
struct Size {
    nodes: u64,
    free: Vec<usize>,
}

/// The mutants that some step of the model looks at.
pub fn mutants_in(walked: &[Walked], terms: &Terms) -> HashSet<MutantId> {
    let mut todo = Vec::new();
    for w in walked {
        todo.extend(w.when);
        roots_of(&w.start, &w.pauses, &mut todo);
        for p in &w.pauses {
            roots_of(&p.tree, &w.pauses, &mut todo);
            p.crash
                .iter()
                .for_each(|t| roots_of(t, &w.pauses, &mut todo));
        }
    }
    let (mut seen, mut found) = (HashSet::new(), HashSet::new());
    while let Some(id) = todo.pop() {
        if seen.insert(id) {
            let term = terms.get(id);
            if let Term::On(m) = term {
                found.insert(*m);
            }
            term.parts(&mut todo);
        }
    }
    found
}

fn roots_of(t: &Tree, pauses: &[Pause], out: &mut Vec<Id>) {
    match t {
        Tree::Off | Tree::Refused(_) => {}
        Tree::Leaf(writes, stop) => {
            for w in writes.iter().flat_map(|(_, w)| w) {
                out.extend(&w.path);
                out.push(w.value);
            }
            if let Some(stop) = stop {
                let keeps = pauses[stop.pause].keeps.iter();
                out.extend(keeps.filter_map(|l| stop.locals.get(l)));
            }
        }
        Tree::If(cond, yes, no) => {
            out.push(*cond);
            roots_of(yes, pauses, out);
            roots_of(no, pauses, out);
        }
        Tree::Or(all) => all.iter().for_each(|(_, t)| roots_of(t, pauses, out)),
        Tree::May(_, no, yes) => {
            roots_of(no, pauses, out);
            roots_of(yes, pauses, out);
        }
        Tree::Answered(answer, t) => {
            out.push(*answer);
            roots_of(t, pauses, out);
        }
    }
}
