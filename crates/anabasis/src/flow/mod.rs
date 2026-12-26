//! Flow files (experimental): one TypeScript file says what a backend does and
//! what must never happen, and `anabasis check` searches every order of events.
//!
//! The file is read, never run, and there is no Node. `syntax.rs` keeps the part
//! of TypeScript that a flow may use, `resolve.rs` checks names and types,
//! `steps.rs` walks each flow, `tla.rs` writes the model that the checker runs,
//! and `story.rs` tells a violation with the lines of the file. A form that is
//! not supported is an error with its line, never ignored.

pub(crate) mod api_test;
mod ast;
pub(crate) mod look;
mod names;
mod program;
pub(crate) mod providers;
mod resolve;
mod scenes;
mod steps;
mod story;
mod syntax;
mod tla;

#[cfg(test)]
mod tests;

use std::cell::RefCell;
use std::collections::{BTreeMap, HashMap};
use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};

use self::ast::{At, Read, Refusal};
use self::program::Program;
pub(crate) use self::scenes::{Begins, Scenic};
use self::steps::{Tree, Var};
pub use self::story::{Change, Expected, Growth, Moment, Story};
use self::tla::Model;

/// Limits of a check of a flow file when nobody gives another: past them a flow
/// most likely grows for ever.
pub const MAX_STATES: u64 = 10_000_000;
pub const TIMEOUT_S: u64 = 300;
pub const MAX_MEMORY_MB: u64 = 4096;

/// Enough for a flow of the largest size that is accepted.
const STACK_BYTES: usize = 1 << 30;

/// The text of a file and the name it has in messages.
#[derive(Debug)]
pub struct Text {
    label: String,
    text: String,
}

struct Place {
    line: usize,
    column: usize,
    /// The line, to be shown.
    text: String,
}

impl Text {
    fn place(&self, at: At) -> Place {
        let at = (at.0 as usize).min(self.text.len());
        let start = self.text[..at].rfind('\n').map_or(0, |i| i + 1);
        let end = self.text[at..]
            .find('\n')
            .map_or(self.text.len(), |i| at + i);
        Place {
            line: self.text[..start].matches('\n').count() + 1,
            column: self.text[start..at].chars().count() + 1,
            text: crate::redact::redact_text(self.text[start..end].trim()),
        }
    }

    fn say(&self, refusal: &Refusal) -> String {
        match refusal.at {
            Some(at) => {
                let p = self.place(at);
                format!(
                    "{}:{}:{}  {}\n    {}",
                    self.label, p.line, p.column, refusal.message, p.text
                )
            }
            None => format!("{}  {}", self.label, refusal.message),
        }
    }
}

/// A flow file that was read, and its model.
#[derive(Debug)]
pub struct FlowFile {
    source: Text,
    program: Program,
    model: Model,
    /// For each action, the places that change each field.
    changes: Vec<Changes>,
    /// What each file of `providers/` says, by name.
    providers: BTreeMap<String, providers::File>,
    /// Where the generated model is, for who wants to see it.
    dist: PathBuf,
}

/// Whether the path is a flow file, by its extension.
pub fn is_flow(path: &Path) -> bool {
    path.extension().is_some_and(|e| e == "ts")
}

/// Refuses a flow file, or one of tests, where only a spec will do.
pub(crate) fn not_here(path: &Path) -> Result<()> {
    if api_test::is_api_test(path) {
        bail!(
            "'{}' is a file of tests, and only `run`, `check`, `validate`, `pair` and `mutant` take one",
            path.display()
        );
    }
    if is_flow(path) {
        bail!(
            "'{}' is a flow file, and only `check` and `run` take one. To see a scenario fail with a \
             defect in the service, commit the defect and use `run --sha <COMMIT>`",
            path.display()
        );
    }
    Ok(())
}

fn changes(tree: &Tree, out: &mut Changes) {
    match tree {
        Tree::Off | Tree::Refused(_) => {}
        Tree::Leaf(writes, _) => {
            for (var, all) in writes {
                let places = out.entry(*var).or_default();
                places.extend(all.iter().flat_map(|w| &w.at));
                places.sort();
                places.dedup();
            }
        }
        Tree::If(_, yes, no) => {
            changes(yes, out);
            changes(no, out);
        }
        Tree::Or(all) => all.iter().for_each(|(_, t)| changes(t, out)),
        Tree::May(_, no, yes) => {
            changes(no, out);
            changes(yes, out);
        }
        Tree::Answered(_, t) => changes(t, out),
    }
}

/// The places of the file that change each field.
type Changes = HashMap<Var, Vec<At>>;

type Compiled = (Program, Model, Vec<Changes>);

fn compile(source: &Text, module: String) -> Read<Compiled> {
    let program = resolve::resolve(syntax::read(&source.text)?)?;
    let terms = RefCell::default();
    let walked = program
        .flows
        .iter()
        .map(|f| steps::walk(&program, f, &terms))
        .collect::<Read<Vec<_>>>()?;
    let changed = tla::mutants_in(&walked, &terms.borrow());
    for (m, mutant) in program.mutants.iter().enumerate() {
        if mutant.of.is_empty() && !changed.contains(&m) {
            return ast::refuse(
                mutant.at,
                "this mutant changes nothing that a flow does, only the data or the rules at \
                 most, so it shows nothing about them: put the defect in what a flow uses",
            );
        }
    }
    for (flow, walked) in program.flows.iter().zip(&walked) {
        if let (Some((_, at)), true) = (flow.at_once, walked.pauses.is_empty()) {
            return ast::refuse(
                at,
                "this flow never waits, so each run ends before another begins: leave `atOnce` out",
            );
        }
    }
    if let Some(crashes) = &program.crashes {
        let mut pauses = walked.iter().flat_map(|w| &w.pauses).peekable();
        let waits = pauses.peek().is_some();
        if pauses.all(|p| p.crash.is_none()) {
            return ast::refuse(
                crashes.at,
                match waits {
                    true => {
                        "every wait asks a provider, and there the process only dies with \
                         `crashes(1, { duringProvider: true })`"
                    }
                    false => "no flow waits, so there is no middle where the process may die",
                },
            );
        }
    }
    for (f, at) in &program.running {
        let mut pauses = walked.iter().flat_map(|w| &w.pauses);
        if !pauses.any(|p| p.inside.contains(f)) {
            return ast::refuse(
                *at,
                "no flow waits inside this function, so nobody ever sees it running",
            );
        }
    }
    let (model, changes) = tla::write(&program, &walked, &terms, source, module);
    Ok((program, model, changes))
}

/// The files that a flow file names: what stands for each provider, which has to
/// give every answer of the design, and what a test needs before it begins.
fn check_files(program: &Program, path: &Path) -> Read<BTreeMap<String, providers::File>> {
    let mut all = BTreeMap::new();
    for (at, name) in &program.files {
        let file = path.parent().unwrap_or(Path::new("")).join(name);
        if !file.is_file() {
            return ast::refuse(*at, format!("there is no file '{}'", file.display()));
        }
    }
    for s in &program.stand_ins {
        let file = project_of(path)
            .join("providers")
            .join(format!("{}.ts", s.name));
        if s.has_modes {
            continue;
        }
        let Ok(text) = std::fs::read_to_string(&file) else {
            return ast::refuse(
                s.at,
                format!(
                    "there is no '{}'. Write it, or say the mode of a program of your own for \
                     each answer: `answers(charge, '{}', {{ paid: 'default' }})`",
                    file.display(),
                    s.name
                ),
            );
        };
        let source = Text {
            label: file.display().to_string(),
            text,
        };
        let read = match providers::read(&source.text) {
            Ok(read) => read,
            Err(refusal) => return ast::refuse(s.at, source.say(&refusal)),
        };
        if let Some(word) = s
            .words
            .iter()
            .find(|w| !read.answers().contains(w.as_str()))
        {
            return ast::refuse(
                s.at,
                format!("no route of '{}' answers '{word}'", file.display()),
            );
        }
        all.insert(s.name.clone(), read);
    }
    for r in &program.readings {
        let (program::Origin::Fake(name), program::Places::Named(places)) = (&r.from, &r.fields)
        else {
            continue;
        };
        let Some(file) = all.get(name) else { continue };
        for (_, place) in places {
            let terms = look::terms(place);
            if let Some((_, wrong)) = terms.iter().find(|(_, what)| !file.counts(what)) {
                return ast::refuse(
                    r.at,
                    format!(
                        "'{name}' does not count '{wrong}': write `calls`, an answer, a route such \
                         as `POST /charges`, or a sum of them, `calls - refused`"
                    ),
                );
            }
        }
    }
    Ok(all)
}

impl FlowFile {
    /// Reads a flow file. `label` is how messages name it. An error has the line
    /// and what to write instead.
    pub fn load(path: &Path, label: &str) -> Result<FlowFile> {
        let text = std::fs::read_to_string(path)
            .with_context(|| format!("failed to read the flow file '{}'", path.display()))?;
        let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else {
            bail!("'{}' has no name", path.display());
        };
        let source = Text {
            label: label.to_string(),
            text: text.trim_start_matches('\u{feff}').to_string(),
        };
        let module = names::module(stem);
        // A long flow, or a loop over many rows, is walked step inside step.
        let compiled = std::thread::scope(|scope| {
            let walk = || compile(&source, module);
            let thread = std::thread::Builder::new().stack_size(STACK_BYTES);
            thread.spawn_scoped(scope, walk).map(|t| t.join())
        });
        let compiled = match compiled {
            Ok(Ok(compiled)) => compiled,
            Ok(Err(panic)) => std::panic::resume_unwind(panic),
            Err(e) => bail!("failed to start the reader: {e}"),
        };
        let compiled = compiled.and_then(|all| {
            let providers = check_files(&all.0, path)?;
            Ok((all, providers))
        });
        let ((program, model, changes), providers) = match compiled {
            Ok(all) => all,
            Err(refusal) => bail!("{}", source.say(&refusal)),
        };
        Ok(FlowFile {
            source,
            program,
            model,
            changes,
            providers,
            dist: dist_of(path, stem),
        })
    }

    /// The checks of the file: the design, each mutant with each rule it breaks,
    /// and each scenario.
    pub fn checks(&self) -> usize {
        self.model.checks.len()
    }

    /// How far to search, in what the file says of itself.
    pub fn limits(&self) -> program::Limits {
        self.program.limits.unwrap_or_default()
    }

    /// The name of a check after the name of the file; `None` for the design.
    pub fn check_name(&self, check: usize) -> Option<&str> {
        let c = &self.model.checks[check];
        (c.mutant.is_some() || c.scenario.is_some()).then_some(c.name.as_str())
    }

    /// The invariant that the check must violate; `None` when it must hold. A
    /// scenario has to violate the one that says that it never ends.
    pub fn must_break(&self, check: usize) -> Option<&str> {
        if let (Some(i), Some(all)) = (self.model.checks[check].scenario, &self.model.scenarios) {
            return all.never[i].last().map(String::as_str);
        }
        let (_, rule) = self.model.checks[check].mutant?;
        Some(&self.model.rules[rule])
    }

    /// The modules of a check by file name, the one to run first. They are those that
    /// [`FlowFile::write_model`] writes, without the comments, which have lines of the file: an
    /// edit that changes no more than those gives the same text.
    pub fn modules(&self, check: usize) -> Vec<(String, String)> {
        let model = &self.model;
        let mut all = vec![(format!("{}.tla", model.module), no_comments(&model.tla))];
        if let (Some(_), Some(s)) = (model.checks[check].scenario, &model.scenarios) {
            all.insert(0, (format!("{}.tla", s.module), no_comments(&s.tla)));
        }
        all
    }

    /// The configurations that ask whether a scenario never gets past its last
    /// step, the one before, and so on to its first.
    pub fn stops(&self, check: usize) -> Vec<String> {
        match (self.model.checks[check].scenario, &self.model.scenarios) {
            (Some(i), Some(all)) => (1..=all.never[i].len())
                .rev()
                .map(|steps| all.stops(i, steps))
                .collect(),
            _ => Vec::new(),
        }
    }

    /// The check of the `expect`s of a scenario, when it has some.
    pub fn expects(&self, check: usize) -> Option<&str> {
        self.model.checks[check].expects.as_deref()
    }

    /// The step of a scenario by its number, from 0, as the file has it.
    pub fn scene(&self, check: usize, step: usize) -> Option<(String, usize)> {
        let scenario = &self.program.scenarios[self.model.checks[check].scenario?];
        let place = self.source.place(scenario.steps.get(step)?.at);
        Some((place.text, place.line))
    }

    pub fn cfg(&self, check: usize) -> &str {
        &self.model.checks[check].cfg
    }

    /// The model with other rules: each number of the file stays within `limit`.
    /// `None` when the file has no numbers.
    pub fn numbers_within(&self, check: usize, limit: i64) -> Option<(String, String)> {
        let model = &self.model;
        if model.checks[check].scenario.is_some() {
            return None;
        }
        let (mut tla, mut cfg) = (model.tla.trim_end().trim_end_matches('=').to_string(), {
            let cfg = self.cfg(check);
            cfg[..=cfg.find("\nINVARIANTS\n")?].to_string()
        });
        cfg.push_str("INVARIANTS\n");
        let mut any = false;
        for (i, v) in model.variables.iter().enumerate() {
            let within = |x: &str| format!("({x} <= {limit} /\\ {x} >= 0 - {limit})");
            let name = &v.name;
            let row = format!("\\A row \\in DOMAIN {name} : ");
            let rule = match self.number(v.is) {
                None => continue,
                Some(0) => within(name),
                Some(1) => format!("{row}{}", within(&format!("{name}[row]"))),
                Some(_) => format!(
                    "{row}\\A level \\in DOMAIN {name}[row] : {}",
                    within(&format!("{name}[row][level]"))
                ),
            };
            any = true;
            let _ = writeln!(tla, "grows_{i} == {rule}");
            let _ = writeln!(cfg, "  grows_{i}");
        }
        tla.push_str("====\n");
        any.then_some((tla, cfg))
    }

    /// For a variable with numbers that may grow, how many keys each has.
    fn number(&self, is: tla::Is) -> Option<usize> {
        match is {
            tla::Is::Field(Var::Field(e, f)) => {
                let entity = &self.program.entities[e];
                let number = entity.fields[f].ty == program::Type::Number;
                number.then_some(usize::from(entity.rows.is_some()))
            }
            tla::Is::Field(Var::Queue(t)) => {
                Some(1 + usize::from(self.program.topics[t].each.is_some()))
            }
            _ => None,
        }
    }

    pub fn tla_path(&self, check: usize) -> PathBuf {
        self.dist.join(&self.modules(check)[0].0)
    }

    pub fn cfg_path(&self, check: usize) -> PathBuf {
        let module = &self.model.module;
        self.dist.join(match self.check_name(check) {
            Some(name) => format!("{module}-{name}.cfg"),
            None => format!("{module}.cfg"),
        })
    }

    /// What the check is about, in the words of the file.
    pub fn about(&self, check: usize) -> About {
        let c = &self.model.checks[check];
        let line = |at| self.source.place(at).line;
        About {
            file: self.source.label.clone(),
            rules: self.program.nevers.len(),
            finding: c
                .mutant
                .is_some_and(|(m, _)| self.program.mutants[m].finding),
            scenario: c.scenario.map(|i| {
                let s = &self.program.scenarios[i];
                (s.label.clone(), line(s.at))
            }),
            mutant: c.mutant.map(|(m, _)| {
                let m = &self.program.mutants[m];
                (m.label.clone(), line(m.at))
            }),
            breaks: c
                .mutant
                .map(|(_, rule)| self.program.nevers[rule].label.clone()),
        }
    }

    /// The check of the data of a mutant without its defect, when it has data.
    pub fn control(&self, check: usize) -> Option<&str> {
        self.model.checks[check].control.as_deref()
    }

    /// Which mutant check `check` belongs to, if any.
    pub fn mutant_of(&self, check: usize) -> Option<usize> {
        self.model.checks[check].mutant.map(|(m, _)| m)
    }

    /// The `return refused()`s of the flows: the rule that says that each one
    /// never happens, or `None` when no path leads to it.
    pub fn guards(&self) -> Vec<Option<&str>> {
        let guards = self.model.guards.iter();
        guards.map(|g| g.never.as_deref()).collect()
    }

    /// The design with these rules instead of its own.
    pub fn design_with(&self, rules: &[&str]) -> String {
        cfg_with_rules(self.cfg(0), rules)
    }

    /// Configuration for `check` with its `INVARIANTS` replaced by `rules`.
    pub fn cfg_with_rules(&self, check: usize, rules: &[&str]) -> String {
        cfg_with_rules(self.cfg(check), rules)
    }

    /// Control configuration for `check` with its `INVARIANTS` replaced by `rules`.
    pub fn control_with_rules(&self, check: usize, rules: &[&str]) -> Option<String> {
        self.control(check).map(|cfg| cfg_with_rules(cfg, rules))
    }

    /// What is probably a mistake: what nothing uses, and the guards in `idle`.
    pub fn warnings(&self, idle: &[usize]) -> Vec<(String, usize)> {
        let mut all = self.program.warnings.clone();
        for g in idle {
            let guard = "this never refuses, in any order of events, so the design would be the \
                         same without it. Make the data tighter, or take it out";
            all.push((self.model.guards[*g].at, guard.into()));
        }
        all.sort();
        let place = |at| self.source.place(at);
        all.into_iter()
            .map(|(at, says)| (format!("{says}: `{}`", place(at).text), place(at).line))
            .collect()
    }

    /// The rules that no mutant breaks: nothing shows that they can catch something.
    pub fn untested_rules(&self) -> Vec<(String, usize)> {
        let nevers = self.program.nevers.iter().enumerate();
        nevers
            .filter(|(n, _)| !self.program.mutants.iter().any(|m| m.breaks.contains(n)))
            .map(|(_, n)| (n.label.clone(), self.source.place(n.at).line))
            .collect()
    }

    /// Writes the model next to the project, for who wants to see it or to run it
    /// with another checker. The check itself does not read these files.
    pub fn write_model(&self) -> Result<()> {
        let mut files = vec![(self.tla_path(0), self.model.tla.clone())];
        if let Some(s) = &self.model.scenarios {
            files.push((self.dist.join(format!("{}.tla", s.module)), s.tla.clone()));
        }
        let mut manifest = format!(
            "# Generated from {}. Do not edit it: change that file.\nversion: 1\nchecks:\n",
            self.source.label.replace(['\n', '\r'], " ")
        );
        for c in 0..self.checks() {
            let path = self.cfg_path(c);
            let name = self.check_name(c).unwrap_or("design");
            let expect = match self.must_break(c) {
                Some(rule) => format!("{{ violates: {rule} }}"),
                None => "pass".into(),
            };
            let _ = writeln!(
                manifest,
                "  - {{ name: \"{name}\", spec: {}, cfg: {}, expect: {expect} }}",
                self.modules(c)[0].0,
                path.file_name().unwrap_or_default().to_string_lossy()
            );
            files.push((path, self.cfg(c).to_string()));
            if let Some(expects) = self.expects(c) {
                let file = format!("{}-{name}-expects.cfg", self.model.module);
                let _ = writeln!(
                    manifest,
                    "  - {{ name: \"{name}-expects\", spec: {}, cfg: {file}, expect: pass }}",
                    self.modules(c)[0].0
                );
                files.push((self.dist.join(file), expects.to_string()));
            }
            if let Some(control) = self.control(c) {
                let file = format!("{}-{name}-data.cfg", self.model.module);
                let _ = writeln!(
                    manifest,
                    "  - {{ name: \"{name}-data\", spec: {}.tla, cfg: {file}, expect: pass }}",
                    self.model.module
                );
                files.push((self.dist.join(file), control.to_string()));
            }
        }
        files.push((self.dist.join("checks.yaml"), manifest));
        let failed = || format!("failed to write the model in '{}'", self.dist.display());
        std::fs::create_dir_all(&self.dist).with_context(failed)?;
        if let Some(all) = self.dist.parent() {
            let ignore = all.join(".gitignore");
            if !ignore.exists() {
                std::fs::write(&ignore, "*\n").with_context(failed)?;
            }
        }
        // A mutant that is gone from the file leaves no configuration behind.
        for old in std::fs::read_dir(&self.dist)
            .with_context(failed)?
            .flatten()
        {
            let path = old.path();
            let ours = path.extension().is_some_and(|e| e == "cfg" || e == "tla");
            if ours && !files.iter().any(|(p, _)| *p == path) {
                // Another run may have taken it first.
                let _ = std::fs::remove_file(&path);
            }
        }
        for (path, text) in &files {
            crate::tla_check::write_atomic(path, text).with_context(failed)?;
        }
        Ok(())
    }
}

/// What one check of a flow file is about.
#[derive(Debug, Clone)]
pub struct About {
    pub file: String,
    /// How many `never` the file has.
    pub rules: usize,
    /// The mutant is a bug that is known and still open.
    pub finding: bool,
    /// The scenario that is followed, and its line.
    pub scenario: Option<(String, usize)>,
    /// The mutant that is on, and its line.
    pub mutant: Option<(String, usize)>,
    /// The sentence that the mutant must break.
    pub breaks: Option<String>,
}

/// A model that was generated, where a comment is always a line of its own.
fn no_comments(tla: &str) -> String {
    let lines = tla.split_inclusive('\n');
    lines.filter(|l| !l.starts_with("\\* ")).collect()
}

fn cfg_with_rules(cfg: &str, rules: &[&str]) -> String {
    let end = cfg.find("\nINVARIANTS\n").map_or(cfg.len(), |i| i + 1);
    format!("{}INVARIANTS\n  {}\n", &cfg[..end], rules.join("\n  "))
}

/// `anabasis` for `anabasis/flows/pay.ts`, and its own folder for any other file.
fn project_of(path: &Path) -> &Path {
    let dir = path.parent().unwrap_or(Path::new(""));
    match dir.file_name().is_some_and(|n| n == "flows") {
        true => dir.parent().unwrap_or(Path::new("")),
        false => dir,
    }
}

/// `anabasis/flows/pay.ts` has its model in `anabasis/.dist/pay`; any other
/// file, in `.dist` next to it.
fn dist_of(path: &Path, stem: &str) -> PathBuf {
    project_of(path).join(".dist").join(stem)
}
