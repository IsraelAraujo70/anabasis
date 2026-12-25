//! Writes the model as TLA+, with one configuration for each check. Nobody has
//! to read it: what a check says comes from the flow file.

use std::rc::Rc;

use super::Text;
use super::ast::Op;
use super::names::{Names, capital, slug};
use super::program::{Lit, MutantId, Over, Program};
use super::steps::{Term, Tree, Var, Write, value};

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
}

#[derive(Debug)]
pub struct ModelCheck {
    /// `None` for the design, or the mutant that is on and the rule it breaks.
    pub mutant: Option<(MutantId, usize)>,
    /// The name of the mutant in names of checks and files; empty for the design.
    pub name: String,
    pub cfg: String,
}

#[derive(Debug)]
pub struct Model {
    pub module: String,
    pub tla: String,
    pub variables: Vec<Variable>,
    /// The action of each flow.
    pub actions: Vec<String>,
    /// The invariant of each `never`.
    pub rules: Vec<String>,
    pub checks: Vec<ModelCheck>,
}

struct Writer {
    fields: Vec<Vec<String>>,
    rows: Vec<String>,
    mutants: Vec<String>,
}

pub fn write(program: &Program, trees: &[Tree], source: &Text, module: String) -> Model {
    let mut names = Names::default();
    names.take(module.clone());
    let entity_names: Vec<_> = program.entities.iter().map(|e| slug(&e.name)).collect();
    let rows = entity_names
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
    let actions: Vec<_> = program
        .flows
        .iter()
        .map(|f| names.take(capital(&slug(&f.label))))
        .collect();
    let left: Vec<_> = program
        .flows
        .iter()
        .zip(&actions)
        .map(|(f, a)| f.times.map(|_| names.take(format!("{a}_left"))))
        .collect();
    let rules: Vec<_> = program
        .nevers
        .iter()
        .map(|n| names.take(format!("Never_{}", slug(&n.label))))
        .collect();
    let w = Writer {
        fields,
        rows,
        mutants,
    };

    let mut variables = Vec::new();
    let mut init = Vec::new();
    for (e, entity) in program.entities.iter().enumerate() {
        for (f, field) in entity.fields.iter().enumerate() {
            let name = w.fields[e][f].clone();
            let start = w.term(&value(program, &field.start));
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

    let all: Vec<&str> = variables.iter().map(|v| v.name.as_str()).collect();
    let all = all.join(", ");
    let mut out = format!(
        "---- MODULE {module} ----\n\\* Generated from {}. Do not edit it: change that file.\n\
         EXTENDS Integers, FiniteSets\n\n",
        source.label.replace(['\n', '\r'], " ")
    );
    if !w.mutants.is_empty() {
        out.push_str(&format!("CONSTANTS {}\n\n", w.mutants.join(", ")));
    }
    for (e, entity) in program.entities.iter().enumerate() {
        if let Some(ids) = &entity.rows {
            let ids: Vec<_> = ids.iter().map(|i| text(i)).collect();
            out.push_str(&format!("{} == {{{}}}\n", w.rows[e], ids.join(", ")));
        }
    }
    out.push_str(&format!("\nVARIABLES {all}\nvars == <<{all}>>\n\nInit ==\n"));
    for line in &init {
        out.push_str(&format!("    /\\ {line}\n"));
    }
    let mut next = Vec::new();
    for (f, flow) in program.flows.iter().enumerate() {
        let name = &actions[f];
        let head = match flow.each {
            Some(e) => {
                next.push(format!("\\E key \\in {} : {name}(key)", w.rows[e]));
                format!("{name}(key)")
            }
            None => {
                next.push(name.clone());
                name.clone()
            }
        };
        let place = source.place(flow.at);
        out.push_str(&format!(
            "\n\\* {}:{}  {}\n{head} ==\n",
            source.label, place.line, place.text
        ));
        if let Some(left) = &left[f] {
            out.push_str(&format!("    /\\ {left} > 0\n"));
        }
        for line in w.tree(&trees[f], &variables, f) {
            out.push_str(&format!("    {line}\n"));
        }
    }
    out.push_str("\nNext ==\n");
    for line in &next {
        out.push_str(&format!("    \\/ {line}\n"));
    }
    out.push_str("\nSpec == Init /\\ [][Next]_vars\n");
    for (n, never) in program.nevers.iter().enumerate() {
        let place = source.place(never.at);
        out.push_str(&format!(
            "\n\\* {}:{}  {}\n{} == ~{}\n",
            source.label,
            place.line,
            place.text,
            rules[n],
            w.term(&value(program, &never.is))
        ));
    }
    out.push_str("====\n");

    let mut checks = vec![ModelCheck {
        mutant: None,
        name: String::new(),
        cfg: w.cfg(None, &rules),
    }];
    let mut check_names = Names::default();
    for (m, mutant) in program.mutants.iter().enumerate() {
        let name = check_names.take(w.mutants[m].to_lowercase());
        for (i, rule) in mutant.breaks.iter().enumerate() {
            let name = name.clone();
            checks.push(ModelCheck {
                mutant: Some((m, *rule)),
                // `-` is in no name, so this never meets another mutant.
                name: if i == 0 { name } else { format!("{name}-{}", i + 1) },
                cfg: w.cfg(Some(m), std::slice::from_ref(&rules[*rule])),
            });
        }
    }
    Model {
        module,
        tla: out,
        variables,
        actions,
        rules,
        checks,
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

impl Writer {
    fn cfg(&self, on: Option<MutantId>, rules: &[String]) -> String {
        let mut out = String::from("SPECIFICATION Spec\n");
        if !self.mutants.is_empty() {
            out.push_str("CONSTANTS\n");
        }
        for (m, name) in self.mutants.iter().enumerate() {
            let value = if on == Some(m) { "TRUE" } else { "FALSE" };
            out.push_str(&format!("  {name} = {value}\n"));
        }
        out.push_str("INVARIANTS\n");
        for r in rules {
            out.push_str(&format!("  {r}\n"));
        }
        out
    }

    fn tree(&self, t: &Tree, variables: &[Variable], flow: usize) -> Vec<String> {
        match t {
            Tree::Off => vec!["/\\ FALSE".into()],
            Tree::Leaf(writes) => {
                let mut out = Vec::new();
                let mut same = Vec::new();
                for v in variables {
                    let new = match v.is {
                        Is::Field(var) => writes
                            .iter()
                            .find(|(w, _)| *w == var)
                            .map(|(_, w)| self.written(&v.name, w)),
                        Is::Left(f) => (f == flow).then(|| format!("{} - 1", v.name)),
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
            Tree::If(cond, yes, no) => {
                let c = self.term(cond);
                let rest = |t: &Tree| self.tree(t, variables, flow);
                let guard = |g: String, t: &Tree| {
                    let mut out = vec![format!("/\\ {g}")];
                    out.extend(rest(t));
                    out
                };
                match (&**yes, &**no) {
                    (yes, Tree::Off) => guard(c, yes),
                    (Tree::Off, no) => guard(format!("~{c}"), no),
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

    fn written(&self, var: &str, writes: &[Write]) -> String {
        writes.iter().fold(var.to_string(), |now, w| {
            let value = self.term(&w.value);
            match &w.row {
                Some(row) => format!("[{now} EXCEPT ![{}] = {value}]", self.term(row)),
                None => value,
            }
        })
    }

    fn term(&self, t: &Rc<Term>) -> String {
        match &**t {
            Term::Lit(Lit::Number(n)) if *n < 0 => format!("(0 - {})", -n),
            Term::Lit(Lit::Number(n)) => n.to_string(),
            Term::Lit(Lit::Bool(b)) => if *b { "TRUE" } else { "FALSE" }.into(),
            Term::Lit(Lit::Text(s)) => text(s),
            Term::Key => "key".into(),
            Term::Each(depth) => format!("x{depth}"),
            Term::On(m) => self.mutants[*m].clone(),
            Term::Read((e, f), writes, row) => {
                let now = self.written(&self.fields[*e][*f], writes);
                match row {
                    Some(row) => format!("{now}[{}]", self.term(row)),
                    None => now,
                }
            }
            Term::Not(a) => format!("(~{})", self.term(a)),
            Term::Minus(a) => format!("(0 - {})", self.term(a)),
            Term::If(c, a, b) => format!(
                "(IF {} THEN {} ELSE {})",
                self.term(c),
                self.term(a),
                self.term(b)
            ),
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
                format!("({} {op} {})", self.term(a), self.term(b))
            }
            Term::Among(a, items) => {
                let items: Vec<_> = items.iter().map(|i| self.term(i)).collect();
                format!("({} \\in {{{}}})", self.term(a), items.join(", "))
            }
            Term::Rows(over, entity, depth, body) => {
                let (rows, body) = (&self.rows[*entity], self.term(body));
                match over {
                    Over::Some => format!("(\\E x{depth} \\in {rows} : {body})"),
                    Over::Every => format!("(\\A x{depth} \\in {rows} : {body})"),
                    Over::Count => format!("Cardinality({{x{depth} \\in {rows} : {body}}})"),
                }
            }
        }
    }
}
