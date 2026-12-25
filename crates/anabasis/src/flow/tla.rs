//! Writes the model as TLA+, with one configuration for each check. Nobody has
//! to read it: what a check says comes from the flow file.

use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use super::ast::{At, Op};
use super::names::{Names, capital, slug};
use super::program::{FunctionId, Lit, LocalId, MutantId, Over, Program, refusals};
use super::steps::{Id, Pause, Term, Terms, Tree, Var, Walked, value};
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
}

#[derive(Debug)]
pub struct ModelCheck {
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
}

/// What has a name in this part of the model.
#[derive(Clone, Default)]
struct Named {
    terms: HashMap<Id, String>,
    /// The variable of the `some`, `every` or `filter` around, by depth.
    rows: HashMap<usize, String>,
    /// The variables of the locals that the flow keeps.
    kept: HashMap<LocalId, String>,
}

/// No run is there, or the local has no value now.
const NOBODY: &str = "\"-\"";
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

    fn params(&self, waits: bool) -> Vec<(&'static str, String)> {
        let row = self.rows.iter().map(|rows| ("key", rows.clone()));
        let run = waits.then(|| ("self", format!("1..{}", self.runs)));
        row.chain(run).collect()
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
    rows: Vec<String>,
    mutants: Vec<String>,
    quiet: String,
    running: HashMap<FunctionId, String>,
    /// The data of the mutants that have them.
    data: BTreeMap<MutantId, String>,
}

/// Which mutant is on in a configuration.
#[derive(Clone, Copy, PartialEq, Eq)]
enum On {
    Nothing,
    Mutant(MutantId),
    /// Its data, without its defect.
    DataOf(MutantId),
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
    let terms = &*terms.borrow();
    let mut names = Names::default();
    names.take(module.clone());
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
    let mutants: Vec<_> = program
        .mutants
        .iter()
        .map(|m| names.take(capital(&slug(&m.label))))
        .collect();
    let flows: Vec<Waiting> = (program.flows.iter().zip(walked))
        .map(|(f, walked)| {
            let name = names.take(capital(&slug(&f.label)));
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
        .map(|m| (m, names.take(format!("{}_data", mutants[m]))))
        .collect();
    let w = Writer {
        data,
        quiet: names.take("Quiet".into()),
        running,
        terms,
        sizes: RefCell::default(),
        lets: Cell::new(0),
        fields,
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
                is: Is::Field((e, f)),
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

    for (f, waiting) in flows.iter().enumerate().filter(|(_, w)| w.waits()) {
        let mut add = |name: &String, value: &str, is: Is| {
            init.push(format!("{name} = {}", waiting.each_run(value)));
            let name = name.clone();
            variables.push(Variable { name, is });
        };
        add(&waiting.at, IDLE, Is::At(f));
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
    if !w.mutants.is_empty() {
        let all: Vec<_> = w.mutants.iter().chain(w.data.values()).cloned().collect();
        out.push_str(&format!("CONSTANTS {}\n\n", all.join(", ")));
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
    let busy: Vec<_> = (flows.iter().filter(|w| w.waits()))
        .map(|w| w.someone(&format!("# {IDLE}")))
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
                all.pop_first().filter(|_| all.is_empty())
            };
            // The same answer again is the one above the choice.
            let whole = answer(&p.tree);
            match p.tree.words().filter(|_| p.asks_provider) {
                Some(all) => {
                    for (word, tree) in all {
                        let name = names.take(format!("{name}_{}", slug(word)));
                        let answer = whole.clone().or_else(|| answer(tree));
                        steps.push((action(name, p.at, answer, false), Some(i), tree));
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
        for (action, from, tree) in steps {
            let params = waiting.params(waiting.waits());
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
                    if waiting.waits() {
                        let other = slot.replace("self", "other");
                        guards.push(format!("{at}{slot} = {IDLE}"));
                        // Runs are all the same, so the first free place is the one taken.
                        guards.push(format!(
                            "\\A other \\in 1..(self - 1) : {at}{other} # {IDLE}"
                        ));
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
            for g in guards {
                out.push_str(&format!("    /\\ {g}\n"));
            }
            let now = Now {
                flow: f,
                waiting,
                pauses,
                from,
                crash: action.crash,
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
    }];
    let mut check_names = Names::default();
    for (m, mutant) in program.mutants.iter().enumerate() {
        let name = check_names.take(w.mutants[m].to_lowercase());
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
                cfg: w.cfg(On::Mutant(m), std::slice::from_ref(&rules[*rule])),
                control: (w.data.contains_key(&m))
                    .then(|| w.cfg(On::DataOf(m), std::slice::from_ref(&rules[*rule]))),
            });
        }
    }
    let model = Model {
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

impl Writer<'_> {
    fn cfg(&self, on: On, rules: &[String]) -> String {
        let mut out = String::from("SPECIFICATION Spec\n");
        if !self.mutants.is_empty() {
            out.push_str("CONSTANTS\n");
        }
        let mut set = |name: &str, is: bool| {
            let value = if is { "TRUE" } else { "FALSE" };
            out.push_str(&format!("  {name} = {value}\n"));
        };
        for (m, name) in self.mutants.iter().enumerate() {
            set(name, on == On::Mutant(m));
        }
        for (m, name) in &self.data {
            set(name, on == On::Mutant(*m) || on == On::DataOf(*m));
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
                            let w: Vec<_> = w.iter().map(|w| (w.row, w.value)).collect();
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
            Tree::Answered(_, t) => self.tree(t, variables, now, named),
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
            walked[f].start.refusals(&mut Vec::new(), &mut paths);
            let mut places = Vec::new();
            refusals(&flow.steps, &mut places);
            for at in places {
                let ways = paths.iter().filter(|(a, _)| *a == at).map(|(_, conds)| {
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

    fn written(&self, var: &str, writes: &[(Option<Id>, Id)], named: &Named) -> String {
        writes.iter().fold(var.to_string(), |now, (row, value)| {
            let value = self.term(*value, named);
            match row {
                Some(row) => format!("[{now} EXCEPT ![{}] = {value}]", self.term(*row, named)),
                None => value,
            }
        })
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
            Term::Running(f) => self.running[f].clone(),
            Term::Each(depth) => named.rows[depth].clone(),
            Term::On(m) => self.mutants[*m].clone(),
            Term::Data(m) => self.data[m].clone(),
            Term::Read((e, f), writes, row) => {
                let now = self.written(&self.fields[*e][*f], writes, named);
                match row {
                    Some(row) => format!("{now}[{}]", of(row)),
                    None => now,
                }
            }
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
                out.extend(w.row);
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
        Tree::Answered(_, t) => roots_of(t, pauses, out),
    }
}
