//! Local imports of a flow file or a file of tests, followed without running anything.
//!
//! `import { rows } from './model'` brings in a file of the project, which is read with oxc like
//! the first one. The files are put in one text, each after the files that it imports, with the
//! `import` and `export` lines blanked (same length, so every offset stays where it was) and the
//! `covers(...)` calls taken out. The reader of the flow or of the tests reads that text, and a
//! [`Segment`] says which file and which line an offset is.
//!
//! All files of a bundle share one set of names, as one file does: a name that two of them
//! declare is an error, as it is in a single file.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::{Component, Path, PathBuf};

use anyhow::{Result, bail};
use oxc_allocator::Allocator;
use oxc_ast::ast as ts;
use oxc_ast_visit::Visit;
use oxc_span::GetSpan;

use super::Text;
use super::ast::{At, Refusal};
use super::syntax;

/// Words that make a `.ts` file a flow file when it calls them at the top.
pub const FLOW_CALLS: &[&str] = &[
    "flow",
    "consumer",
    "never",
    "scenario",
    "regression",
    "mutant",
];

/// Words of anabasis that are read here, before the reader of the flow or of the tests sees the
/// file: they are no part of what it says.
pub const WORDS: &[&str] = &["covers"];

/// Where the text of one file begins in the text of a bundle.
#[derive(Debug, Clone)]
pub struct Segment {
    pub start: usize,
    pub label: String,
    /// The folder of the file, where it really is: what a name written in it is relative to.
    pub dir: PathBuf,
}

/// A file and the files that it imports, as one text.
#[derive(Debug)]
pub struct Bundle {
    pub text: String,
    /// Empty when the file imports nothing.
    pub segments: Vec<Segment>,
    /// The folder of the file that was asked for, where it really is.
    pub dir: PathBuf,
    /// Every file of the bundle, the one that was asked for last.
    pub files: Vec<PathBuf>,
    /// The files that it imports, as messages name them, in the order they were read.
    pub imports: Vec<PathBuf>,
    /// The paths of `covers(...)`, without repeats, in order.
    pub covers: Vec<String>,
    /// Words that a call at the top of any file of the bundle uses.
    pub calls: BTreeSet<String>,
}

/// How deep a chain of imports may go: past it there is a mistake, and no stack for it.
const MAX_DEPTH: usize = 64;

/// The folder that a file may import from: the one that holds the nearest `flows/` or `tests/`
/// above it, and never past the folder of the repository (`.git`) or of `anabasis.yaml`. The
/// folder of the file when it is in none. `path` is a real path: a link is followed first.
pub fn root_of(path: &Path) -> PathBuf {
    let real = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
    let dir = real.parent().unwrap_or(Path::new("/"));
    for up in dir.ancestors() {
        if up.file_name().is_some_and(|n| n == "flows" || n == "tests") {
            return up.parent().unwrap_or(up).to_path_buf();
        }
        if up.join(".git").exists() || up.join("anabasis.yaml").is_file() {
            return up.to_path_buf();
        }
    }
    dir.to_path_buf()
}

/// The folders between the nearest `flows` and a file, from the path it was given: `[]` for a file right in
/// `flows`, `None` for one that is not in one. A `flows` above the folder of the repository (`.git`
/// or `anabasis.yaml`) is not one of the project.
pub fn flows_context(path: &Path) -> Option<Vec<String>> {
    // Where it was named, not where a link leads: a flow that is a link is in the project of the link.
    let here = std::env::current_dir().unwrap_or_default().join(path);
    let here = normal(&here);
    let dir = here.parent()?;
    let mut parts = Vec::new();
    for up in dir.ancestors() {
        if up.file_name().is_some_and(|n| n == "flows") {
            parts.reverse();
            return Some(parts);
        }
        if up.join(".git").exists() || up.join("anabasis.yaml").is_file() {
            return None;
        }
        parts.extend(up.file_name().map(|n| n.to_string_lossy().into_owned()));
    }
    None
}

/// A place in one of the files that were read.
#[derive(Debug, Clone, Copy)]
struct Loc {
    source: usize,
    at: u32,
}

/// What `covers` takes, before the names are looked up.
#[derive(Debug, Clone)]
enum Value {
    Text(String, Loc),
    List(Vec<Value>),
    Name(String, Loc),
    Spread(Box<Value>, Loc),
    Other(Loc),
}

struct Module {
    source: usize,
    label: String,
    dir: PathBuf,
    /// The file as the reader gets it.
    text: String,
    exports: BTreeSet<String>,
    path: PathBuf,
}

/// A statement of a file that was read: which one, where it begins and where it ends.
type Statement = (usize, usize, usize);

struct Loader {
    root: PathBuf,
    /// Label and text of each file that was read, in the order it was begun.
    sources: Vec<(String, String)>,
    modules: Vec<Module>,
    index: HashMap<PathBuf, usize>,
    stack: Vec<(PathBuf, String)>,
    /// Each constant, and the statement that declares it when it is the only one in it.
    constants: HashMap<String, (Value, Option<Statement>)>,
    covers: Vec<Vec<Value>>,
    /// Each place that reads a name other than in a `covers`.
    references: Vec<(String, Loc)>,
    calls: BTreeSet<String>,
}

/// Reads `entry` and what it imports. `label` is how messages name `entry`.
pub fn load(entry: &Path, label: &str) -> Result<Bundle> {
    let root = root_of(entry);
    let mut loader = Loader {
        root,
        sources: Vec::new(),
        modules: Vec::new(),
        index: HashMap::new(),
        stack: Vec::new(),
        constants: HashMap::new(),
        covers: Vec::new(),
        references: Vec::new(),
        calls: BTreeSet::new(),
    };
    loader.visit(entry, label.to_string())?;
    let (covers, used) = loader.covers()?;
    // What only `covers` reads is not part of the flow: a list is not a value of one.
    for name in used {
        let Some((value, span)) = loader.constants.get(&name).cloned() else {
            continue;
        };
        let elsewhere = loader.references.iter().find(|(n, _)| *n == name);
        match (elsewhere, value, span) {
            (Some((_, at)), Value::List(_), _) => {
                let message = format!(
                    "'{name}' is a list that `covers` reads, and a flow has no list value: use \
                     another name for what this reads"
                );
                return Err(loader.say(*at, message));
            }
            // A text that is also read by the file stays in it.
            (Some(_), ..) | (None, _, None) => {}
            (None, _, Some((source, start, end))) => {
                if let Some(m) = loader.modules.iter_mut().find(|m| m.source == source) {
                    blank(&mut m.text, start, end);
                }
            }
        }
    }
    let (calls, modules) = (loader.calls, loader.modules);
    let dir = modules.last().map(|m| m.dir.clone()).unwrap_or_default();
    let files = modules.iter().map(|m| m.path.clone()).collect();
    let mut imports: Vec<PathBuf> = modules.iter().map(|m| PathBuf::from(&m.label)).collect();
    imports.pop();
    if let [only] = modules.as_slice() {
        return Ok(Bundle {
            text: only.text.clone(),
            segments: Vec::new(),
            dir,
            files,
            imports,
            covers,
            calls,
        });
    }
    // The first byte is before every file: a refusal without a place is told of the last.
    let mut text = String::from("\n");
    let mut segments = Vec::new();
    for m in &modules {
        segments.push(Segment {
            start: text.len(),
            label: m.label.clone(),
            dir: m.dir.clone(),
        });
        text.push_str(&m.text);
        if !text.ends_with('\n') {
            text.push('\n');
        }
    }
    Ok(Bundle {
        text,
        segments,
        dir,
        files,
        imports,
        covers,
        calls,
    })
}

fn blank(text: &mut String, from: usize, to: usize) {
    let part: String = text[from..to]
        .chars()
        .map(|c| match c {
            '\n' | '\r' => c.to_string(),
            c => " ".repeat(c.len_utf8()),
        })
        .collect();
    text.replace_range(from..to, &part);
}

/// `a/./b/../c` as `a/c`.
pub(crate) fn normal(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for part in path.components() {
        match part {
            Component::CurDir => {}
            // `..` only takes away a name: another `..` stays.
            Component::ParentDir => match out.components().next_back() {
                Some(Component::Normal(_)) => {
                    out.pop();
                }
                _ => out.push(".."),
            },
            part => out.push(part),
        }
    }
    out
}

fn is_local(source: &str) -> bool {
    source.starts_with("./") || source.starts_with("../")
}

const ALIAS: &str = "the names of all files are one set: use the name as it is, without `as`";

impl Loader {
    fn say(&self, at: Loc, message: impl Into<String>) -> anyhow::Error {
        let (label, text) = &self.sources[at.source];
        let text = Text::plain(label.clone(), text.clone());
        let refusal = Refusal {
            at: Some(At(at.at)),
            message: message.into(),
        };
        anyhow::anyhow!("{}", text.say(&refusal))
    }

    fn visit(&mut self, path: &Path, label: String) -> Result<usize> {
        let canonical = path
            .canonicalize()
            .map_err(|e| anyhow::anyhow!("failed to read '{label}': {e}"))?;
        if let Some(i) = self.index.get(&canonical) {
            return Ok(*i);
        }
        let read = std::fs::read(&canonical)
            .map_err(|e| anyhow::anyhow!("failed to read '{label}': {e}"))?;
        let original = String::from_utf8(read)
            .map_err(|_| anyhow::anyhow!("'{label}' is not valid UTF-8"))?
            .trim_start_matches('\u{feff}')
            .to_string();
        let source = self.sources.len();
        self.sources.push((label.clone(), original));
        self.stack.push((canonical.clone(), label.clone()));
        let result = self.read(path, source);
        self.stack.pop();
        let (text, exports) = result?;
        let i = self.modules.len();
        self.index.insert(canonical.clone(), i);
        self.modules.push(Module {
            source,
            dir: path.parent().unwrap_or(Path::new("")).to_path_buf(),
            label,
            text,
            exports,
            path: canonical,
        });
        Ok(i)
    }

    /// The file that `source`, written in `from`, names.
    fn find(&self, from: &Path, source: &str) -> Option<(PathBuf, String)> {
        let base = normal(&from.parent().unwrap_or(Path::new("")).join(source));
        let with_ts = {
            let mut name = base.clone().into_os_string();
            name.push(".ts");
            PathBuf::from(name)
        };
        let candidates = match source.ends_with(".ts") {
            true => vec![base],
            false => vec![with_ts, base.join("index.ts")],
        };
        let found = candidates.into_iter().find(|c| c.is_file())?;
        let label = found.display().to_string();
        Some((found, label))
    }

    /// The file that an `import` or `export ... from` names, read.
    fn follow(&mut self, from: &Path, source: &str, at: Loc) -> Result<usize> {
        let Some((file, label)) = self.find(from, source) else {
            return Err(self.say(
                at,
                format!(
                    "there is no file for '{source}': write a `.ts` file, or a folder that has an \
                     `index.ts`"
                ),
            ));
        };
        if self.stack.len() >= MAX_DEPTH {
            return Err(self.say(
                at,
                format!("files import files more than {MAX_DEPTH} deep: that is a mistake"),
            ));
        }
        let target = file
            .canonicalize()
            .map_err(|e| anyhow::anyhow!("failed to read '{label}': {e}"))?;
        if !target.starts_with(&self.root) {
            return Err(self.say(
                at,
                format!(
                    "'{source}' is outside of the project folder '{}': a file only imports files \
                     of its project",
                    self.root.display()
                ),
            ));
        }
        if let Some(p) = self.stack.iter().position(|(c, _)| *c == target) {
            let mut cycle: Vec<&str> = self.stack[p..].iter().map(|(_, l)| l.as_str()).collect();
            cycle.push(&self.stack[p].1);
            return Err(self.say(
                at,
                format!("these files import each other: {}", cycle.join(" -> ")),
            ));
        }
        self.visit(&file, label)
    }

    fn read(&mut self, path: &Path, source: usize) -> Result<(String, BTreeSet<String>)> {
        let (label, original) = self.sources[source].clone();
        let allocator = Allocator::default();
        let program = match syntax::parse(&allocator, &original) {
            Ok(program) => program,
            Err(refusal) => bail!("{}", Text::plain(label, original).say(&refusal)),
        };
        let is_entry = self.stack.len() == 1;
        let here = |at: u32| Loc { source, at };
        let mut text = original.clone();
        let mut exports = BTreeSet::new();
        let mut declared = HashSet::new();
        for s in &program.body {
            declare(s, &mut declared);
        }
        // A file that does not import `covers` and has a name of its own for it is not about it.
        let covers_imported = program.body.iter().any(|s| {
            let ts::Statement::ImportDeclaration(i) = s else {
                return false;
            };
            i.source.value == "anabasis"
                && i.specifiers.iter().flatten().any(|sp| {
                    matches!(sp, ts::ImportDeclarationSpecifier::ImportSpecifier(sp)
                        if sp.imported.name() == "covers")
                })
        });
        let own_covers = declared.contains("covers") && !covers_imported;
        let mut imported = HashSet::new();
        for s in &program.body {
            match s {
                ts::Statement::ImportDeclaration(i) => {
                    let from = i.source.value.display().to_string();
                    let from = from.as_str();
                    if from == "anabasis" {
                        for spec in i.specifiers.iter().flatten() {
                            if let ts::ImportDeclarationSpecifier::ImportSpecifier(spec) = spec
                                && spec.imported.name() == "covers"
                                && spec.local.name != "covers"
                            {
                                return Err(self.say(here(spec.span.start), COVERS_ALONE));
                            }
                        }
                        continue;
                    }
                    if !is_local(from) {
                        return Err(self.say(
                            here(i.span.start),
                            "a file only imports from 'anabasis' and from files of its project, \
                             written './name' or '../name'",
                        ));
                    }
                    if let Some(with) = &i.with_clause {
                        return Err(self.say(
                            here(with.span.start),
                            "an import has nothing after its file",
                        ));
                    }
                    let mut names = Vec::new();
                    for spec in i.specifiers.iter().flatten() {
                        let ts::ImportDeclarationSpecifier::ImportSpecifier(spec) = spec else {
                            return Err(self.say(
                                here(spec.span().start),
                                "import by name: `import { rows } from './model'`",
                            ));
                        };
                        let name = spec.local.name.to_string();
                        if spec.imported.name() != name.as_str() {
                            return Err(self.say(here(spec.span.start), ALIAS));
                        }
                        imported.insert(name.clone());
                        names.push((name, spec.span.start));
                    }
                    let target = self.follow(path, from, here(i.span.start))?;
                    for (name, at) in names {
                        if !self.modules[target].exports.contains(&name) {
                            let message = format!("'{from}' does not export '{name}'");
                            return Err(self.say(here(at), message));
                        }
                    }
                    blank(&mut text, i.span.start as usize, i.span.end as usize);
                }
                ts::Statement::ExportDeclaration(e) => {
                    let start = e.declaration.span().start as usize;
                    exports.extend(names_of(&e.declaration));
                    blank(&mut text, e.span.start as usize, start);
                    if let ts::Declaration::TSInterfaceDeclaration(_) = e.declaration
                        && !is_entry
                    {
                        // A type that a flow cannot use: there is nothing in it to read.
                        blank(&mut text, start, e.span.end as usize);
                    }
                    if let ts::Declaration::VariableDeclaration(v) = &e.declaration {
                        self.constants(v, source)?;
                    }
                }
                ts::Statement::TSInterfaceDeclaration(i) if !is_entry => {
                    blank(&mut text, i.span.start as usize, i.span.end as usize);
                }
                ts::Statement::VariableDeclaration(v) => self.constants(v, source)?,
                ts::Statement::ExportNamedDeclaration(e) => {
                    for spec in &e.specifiers {
                        let name = spec.local.name().to_string();
                        if name == "covers" && covers_imported {
                            return Err(self.say(here(spec.span.start), COVERS_ALONE));
                        }
                        if spec.exported.name() != name.as_str() {
                            return Err(self.say(here(spec.span.start), ALIAS));
                        }
                        if !declared.contains(&name) && !imported.contains(&name) {
                            let message = format!("'{name}' is not declared in this file");
                            return Err(self.say(here(spec.span.start), message));
                        }
                        exports.insert(name);
                    }
                    blank(&mut text, e.span.start as usize, e.span.end as usize);
                }
                ts::Statement::ExportFromDeclaration(e) => {
                    let from = e.source.value.display().to_string();
                    let from = from.as_str();
                    if !is_local(from) {
                        return Err(self.say(
                            here(e.span.start),
                            "a file only exports from files of its project, written './name'",
                        ));
                    }
                    let target = self.follow(path, from, here(e.span.start))?;
                    for spec in &e.specifiers {
                        let name = spec.local.name().to_string();
                        if spec.exported.name() != name.as_str() {
                            return Err(self.say(here(spec.span.start), ALIAS));
                        }
                        if !self.modules[target].exports.contains(&name) {
                            let message = format!("'{from}' does not export '{name}'");
                            return Err(self.say(here(spec.span.start), message));
                        }
                        exports.insert(name);
                    }
                    blank(&mut text, e.span.start as usize, e.span.end as usize);
                }
                ts::Statement::ExportAllDeclaration(e) => {
                    let from = e.source.value.display().to_string();
                    let from = from.as_str();
                    if e.exported.is_some() || !is_local(from) {
                        return Err(self.say(
                            here(e.span.start),
                            "write `export * from './name'`, a file of the project, without a name",
                        ));
                    }
                    let target = self.follow(path, from, here(e.span.start))?;
                    exports.extend(self.modules[target].exports.iter().cloned());
                    blank(&mut text, e.span.start as usize, e.span.end as usize);
                }
                ts::Statement::ExportDefaultDeclaration(e) => {
                    return Err(self.say(
                        here(e.span.start),
                        "there is no default export: write `export const name = ...`",
                    ));
                }
                ts::Statement::ExpressionStatement(e) => {
                    let ts::Expression::CallExpression(call) = &e.expression else {
                        continue;
                    };
                    let ts::Expression::Identifier(callee) = &call.callee else {
                        continue;
                    };
                    if callee.name != "covers" || own_covers {
                        self.calls.insert(callee.name.to_string());
                        continue;
                    }
                    let args = call.arguments.iter().map(|a| argument(a, &here)).collect();
                    self.covers.push(args);
                    blank(&mut text, e.span.start as usize, e.span.end as usize);
                }
                _ => {}
            }
        }
        // Where a name is read other than by `covers`, and a `covers` that is not at the top.
        let mut refs = Refs::default();
        for s in &program.body {
            // A list that only `covers` reads is not a value of the file, but `covers` is not read in it.
            let list = match s {
                ts::Statement::VariableDeclaration(v) => is_list_constant(v),
                ts::Statement::ExportDeclaration(e) => match &e.declaration {
                    ts::Declaration::VariableDeclaration(v) => is_list_constant(v),
                    _ => false,
                },
                _ => false,
            };
            match s {
                ts::Statement::ExpressionStatement(e) if is_covers_call(&e.expression) => {}
                // The names of an `export { }` are those that it declares, and are checked above.
                ts::Statement::ExportNamedDeclaration(_) => {}
                _ if list => {
                    let mut inside = Refs::default();
                    inside.visit_statement(s);
                    refs.covers.extend(inside.covers);
                }
                _ => refs.visit_statement(s),
            }
        }
        if let Some(at) = refs.covers.first().filter(|_| covers_imported) {
            return Err(self.say(here(*at), COVERS_ALONE));
        }
        for (name, at) in refs.names {
            self.references.push((name, here(at)));
        }
        Ok((text, exports))
    }

    fn constants(&mut self, v: &ts::VariableDeclaration, source: usize) -> Result<()> {
        for d in &v.declarations {
            if let (ts::BindingPattern::BindingIdentifier(id), Some(init)) = (&d.id, &d.init) {
                let value = value(init, &|at| Loc { source, at });
                let span = (v.declarations.len() == 1).then_some((
                    source,
                    v.span.start as usize,
                    v.span.end as usize,
                ));
                let name = id.name.to_string();
                if self.constants.contains_key(&name) {
                    // One of them would silently win in what `covers` reads.
                    let at = Loc {
                        source,
                        at: id.span.start,
                    };
                    let message = format!(
                        "'{name}' is declared twice: the names of all files are one set, so two \
                         files cannot each have a constant with this name"
                    );
                    return Err(self.say(at, message));
                }
                self.constants.insert(name, (value, span));
            }
        }
        Ok(())
    }

    /// The paths of every `covers(...)`: valid, without repeats, in order.
    fn covers(&mut self) -> Result<(Vec<String>, BTreeSet<String>)> {
        let mut out = BTreeSet::new();
        let mut used = BTreeSet::new();
        for args in std::mem::take(&mut self.covers) {
            let mut found = Vec::new();
            for a in &args {
                self.flatten(a, &mut Vec::new(), &mut used, &mut found)?;
            }
            for (path, at) in found {
                out.insert(self.covered(&path, at)?);
            }
        }
        Ok((out.into_iter().collect(), used))
    }

    fn flatten(
        &self,
        value: &Value,
        seen: &mut Vec<String>,
        used: &mut BTreeSet<String>,
        out: &mut Vec<(String, Loc)>,
    ) -> Result<()> {
        match value {
            Value::Text(t, at) => out.push((t.clone(), *at)),
            Value::List(all) => {
                for v in all {
                    self.flatten(v, seen, used, out)?;
                }
            }
            Value::Spread(inner, at) => {
                if matches!(**inner, Value::Text(..)) {
                    return Err(self.say(*at, SPREAD));
                }
                self.flatten(inner, seen, used, out)?;
            }
            Value::Name(name, at) => {
                if seen.contains(name) {
                    return Err(self.say(*at, "this constant is made of itself"));
                }
                let Some((v, _)) = self.constants.get(name) else {
                    return Err(self.say(*at, NOT_READ));
                };
                used.insert(name.clone());
                seen.push(name.clone());
                self.flatten(v, seen, used, out)?;
                seen.pop();
            }
            Value::Other(at) => return Err(self.say(*at, NOT_READ)),
        }
        Ok(())
    }

    fn covered(&self, path: &str, at: Loc) -> Result<String> {
        let trimmed = path.trim_end_matches('/');
        let trimmed = trimmed.strip_prefix("./").unwrap_or(trimmed);
        let bad = |why: &str| self.say(at, format!("'{path}' is not a path to cover: {why}"));
        if trimmed.trim().is_empty() {
            return Err(bad("it is empty"));
        }
        if path.starts_with('/') || path.starts_with('\\') || path.chars().nth(1) == Some(':') {
            return Err(bad(
                "write it from the root of the repository, without a `/` before",
            ));
        }
        if path.chars().any(char::is_control) {
            return Err(bad("it has a control character"));
        }
        if trimmed
            .split(['/', '\\'])
            .any(|p| p == ".." || p == "." || p.is_empty())
        {
            return Err(bad(
                "it has `..`, `.` or an empty part: it must stay inside the repository",
            ));
        }
        Ok(trimmed.to_string())
    }
}

const COVERS_ALONE: &str = "`covers(...)` is a line of its own at the top of the file, called \
                            by that name: it is not read anywhere else";
const NOT_READ: &str = "`covers` takes texts: `covers('src/orders')`, or a constant of the files \
                        that is a text or a list of texts";
const SPREAD: &str = "`...` goes before a list of texts";

fn declare(s: &ts::Statement, out: &mut HashSet<String>) {
    match s {
        ts::Statement::VariableDeclaration(v) => out.extend(variables(v)),
        ts::Statement::FunctionDeclaration(f) => {
            out.extend(f.id.iter().map(|i| i.name.to_string()));
        }
        ts::Statement::TSTypeAliasDeclaration(t) => {
            out.insert(t.id.name.to_string());
        }
        ts::Statement::TSInterfaceDeclaration(i) => {
            out.insert(i.id.name.to_string());
        }
        ts::Statement::ExportDeclaration(e) => out.extend(names_of(&e.declaration)),
        _ => {}
    }
}

fn variables(v: &ts::VariableDeclaration) -> Vec<String> {
    let names = v.declarations.iter().filter_map(|d| match &d.id {
        ts::BindingPattern::BindingIdentifier(id) => Some(id.name.to_string()),
        _ => None,
    });
    names.collect()
}

fn names_of(d: &ts::Declaration) -> Vec<String> {
    match d {
        ts::Declaration::VariableDeclaration(v) => variables(v),
        ts::Declaration::FunctionDeclaration(f) => {
            f.id.iter().map(|i| i.name.to_string()).collect()
        }
        ts::Declaration::TSTypeAliasDeclaration(t) => vec![t.id.name.to_string()],
        ts::Declaration::TSInterfaceDeclaration(i) => vec![i.id.name.to_string()],
        _ => Vec::new(),
    }
}

fn argument(a: &ts::Argument, place: &impl Fn(u32) -> Loc) -> Value {
    match a {
        ts::Argument::SpreadElement(s) => {
            Value::Spread(Box::new(value(&s.argument, place)), place(s.span.start))
        }
        other => match other.as_expression() {
            Some(e) => value(e, place),
            None => Value::Other(place(other.span().start)),
        },
    }
}

fn value(e: &ts::Expression, place: &impl Fn(u32) -> Loc) -> Value {
    match e {
        ts::Expression::StringLiteral(s) => {
            Value::Text(s.value.display().to_string(), place(s.span.start))
        }
        ts::Expression::TemplateLiteral(t) if t.expressions.is_empty() && t.quasis.len() == 1 => {
            match &t.quasis[0].value.cooked {
                Some(c) => Value::Text(c.display().to_string(), place(t.span.start)),
                None => Value::Other(place(t.span.start)),
            }
        }
        ts::Expression::Identifier(i) => Value::Name(i.name.to_string(), place(i.span.start)),
        ts::Expression::ArrayExpression(a) => Value::List(
            a.elements
                .iter()
                .map(|el| match el {
                    ts::ArrayExpressionElement::SpreadElement(s) => {
                        Value::Spread(Box::new(value(&s.argument, place)), place(s.span.start))
                    }
                    other => match other.as_expression() {
                        Some(e) => value(e, place),
                        None => Value::Other(place(other.span().start)),
                    },
                })
                .collect(),
        ),
        ts::Expression::TSAsExpression(a) => value(&a.expression, place),
        ts::Expression::TSSatisfiesExpression(a) => value(&a.expression, place),
        ts::Expression::ParenthesizedExpression(p) => value(&p.expression, place),
        other => Value::Other(place(other.span().start)),
    }
}

fn is_covers_call(e: &ts::Expression) -> bool {
    matches!(e, ts::Expression::CallExpression(c)
        if matches!(&c.callee, ts::Expression::Identifier(i) if i.name == "covers"))
}

fn is_list_constant(v: &ts::VariableDeclaration) -> bool {
    fn list(e: &ts::Expression) -> bool {
        match e {
            ts::Expression::ArrayExpression(_) => true,
            ts::Expression::TSAsExpression(a) => list(&a.expression),
            ts::Expression::TSSatisfiesExpression(a) => list(&a.expression),
            ts::Expression::ParenthesizedExpression(p) => list(&p.expression),
            _ => false,
        }
    }
    !v.declarations.is_empty()
        && v.declarations
            .iter()
            .all(|d| d.init.as_ref().is_some_and(list))
}

/// The names that a file reads, and the `covers` calls that are not a statement of their own.
#[derive(Default)]
struct Refs {
    names: Vec<(String, u32)>,
    covers: Vec<u32>,
}

impl<'a> Visit<'a> for Refs {
    // `covers` is read where it is a statement of its own; any other use of the word is a mistake
    // that would leave what a file covers empty without a word.
    fn visit_identifier_reference(&mut self, it: &ts::IdentifierReference<'a>) {
        match it.name == "covers" {
            true => self.covers.push(it.span.start),
            false => self.names.push((it.name.to_string(), it.span.start)),
        }
    }
}
