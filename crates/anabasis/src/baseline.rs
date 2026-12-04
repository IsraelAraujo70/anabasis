//! The baseline of known findings (#47): `anabasis.baseline.toml` lists the
//! findings a project accepts for now, so `check` fails only on new ones.
//!
//! A finding is named without its line: promise, entity, file, the function
//! that holds the write, and the transition (a dead status by its name and
//! kind). Moving code leaves the name as it was. An entry accepts one
//! finding: two findings of the same name need two entries, and the ones
//! past the count, in source order, are new. `docs/formats.md` has the file
//! format.

use std::collections::{BTreeMap, HashMap};
use std::fmt;
use std::path::Path;

use miette::{Report as Error, miette};
use oxc_ast::AstKind;
use oxc_ast::ast::{MethodDefinitionKind, PropertyKey};
use serde::{Deserialize, Serialize};

use crate::check::report::{Finding, Mark, Promise, Report, UserFinding, Verdict};
use crate::ir::Loc;
use crate::project::Project;

/// The baseline's file name, at the project root.
pub const FILE: &str = "anabasis.baseline.toml";
/// The version of the file, in its `baseline` field.
pub const VERSION: u32 = 1;
/// The function of a write outside any named function.
pub const TOP_LEVEL: &str = "(top level)";

const HEADER: &str = "# Findings this project accepts for now: `anabasis check` exits 0 while no\n# other finding appears. Rewrite with `anabasis check --update-baseline`,\n# which keeps each entry's `reason`. See docs/formats.md.\n";

/// One accepted finding.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Entry {
    /// A built-in promise's name, or `promise/<name>` for a user promise.
    pub promise: String,
    pub entity: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub function: Option<String>,
    /// `FROM -> TO`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transition: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub state: Option<String>,
    /// `unreachable` or `dead-end`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dead: Option<String>,
    /// The finding is at code the extractor cannot follow (a not-covered
    /// entry at the same place), modeled as "anything may happen": the entry
    /// accepts whatever that code does, now and after it changes.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub opaque: bool,
    /// Why the finding is accepted; not part of its name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

impl Entry {
    /// The finding's name: the entry without its reason.
    fn name(&self) -> Entry {
        Entry {
            reason: None,
            ..self.clone()
        }
    }

    /// The fingerprint of a SARIF result: the name without the transition,
    /// since one result holds every transition of its write.
    pub fn fingerprint(&self) -> String {
        let parts = [
            Some(self.promise.as_str()),
            Some(self.entity.as_str()),
            self.file.as_deref(),
            self.function.as_deref(),
            self.state.as_deref(),
            self.dead.as_deref(),
            self.opaque.then_some("opaque"),
        ];
        parts.into_iter().flatten().collect::<Vec<_>>().join(" ")
    }
}

impl fmt::Display for Entry {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut parts = vec![self.promise.as_str(), self.entity.as_str()];
        parts.extend(
            [
                &self.file,
                &self.function,
                &self.transition,
                &self.state,
                &self.dead,
            ]
            .into_iter()
            .filter_map(|p| p.as_deref()),
        );
        if self.opaque {
            parts.push("(opaque)");
        }
        f.write_str(&parts.join(" "))
    }
}

/// The file as TOML.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Doc {
    baseline: u32,
    #[serde(default)]
    finding: Vec<Entry>,
}

/// The fields each kind of finding is named by.
struct Shape {
    file_and_function: bool,
    transition: bool,
    state: bool,
}

fn shape(promise: &str) -> Option<Shape> {
    if let Some(name) = promise.strip_prefix("promise/") {
        return (!name.is_empty()).then_some(Shape {
            file_and_function: true,
            transition: false,
            state: false,
        });
    }
    let p = Promise::ALL.into_iter().find(|p| p.name() == promise)?;
    Some(match p {
        Promise::TransitionIsGuarded => Shape {
            file_and_function: true,
            transition: false,
            state: false,
        },
        Promise::NoDeadState => Shape {
            file_and_function: false,
            transition: false,
            state: true,
        },
        Promise::TerminalIsFinal | Promise::NoStaleTransition | Promise::FollowsTransitionTable => {
            Shape {
                file_and_function: true,
                transition: true,
                state: false,
            }
        }
    })
}

/// Why `e` is not a well-formed entry, if it is not.
fn invalid(e: &Entry) -> Option<String> {
    if e.promise.starts_with("refinement/") {
        return Some(
            "refinement findings cannot be baselined: refinement stops at the first counterexample, so accepting one violation would hide deeper or sibling bugs in the same refinement"
                .into(),
        );
    }
    let Some(shape) = shape(&e.promise) else {
        return Some(format!(
            "`{}` is not a promise: a built-in one ({}), or `promise/<name>`",
            e.promise,
            Promise::ALL.map(Promise::name).join(", ")
        ));
    };
    let fields = [
        ("file", e.file.is_some(), shape.file_and_function),
        ("function", e.function.is_some(), shape.file_and_function),
        ("transition", e.transition.is_some(), shape.transition),
        ("state", e.state.is_some(), shape.state),
        ("dead", e.dead.is_some(), shape.state),
    ];
    for (field, present, wanted) in fields {
        if present != wanted {
            let verb = if wanted { "needs" } else { "takes no" };
            return Some(format!("{} {verb} `{field}`", e.promise));
        }
    }
    if e.opaque && !shape.file_and_function {
        return Some(format!("{} takes no `opaque`", e.promise));
    }
    if e.entity.is_empty() {
        return Some("`entity` is empty".into());
    }
    if let Some(t) = &e.transition
        && t.split(" -> ").filter(|s| !s.is_empty()).count() != 2
    {
        return Some(format!("transition `{t}` is not `FROM -> TO`"));
    }
    if let Some(d) = &e.dead
        && d != "unreachable"
        && d != "dead-end"
    {
        return Some(format!("dead = `{d}`: it is `unreachable` or `dead-end`"));
    }
    None
}

/// The entries of the project's baseline, or `None` when it has none.
pub fn read(dir: &Path) -> Result<Option<Vec<Entry>>, Error> {
    let path = dir.join(FILE);
    let text = match std::fs::read_to_string(&path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(miette!("cannot read {}: {e}", path.display())),
    };
    let doc: Doc = toml::from_str(&text).map_err(|e| miette!("{FILE}: {e}"))?;
    if doc.baseline != VERSION {
        return Err(miette!(
            "{FILE}: baseline = {} is not a version this anabasis reads ({VERSION}); rewrite it with `anabasis check --update-baseline`",
            doc.baseline
        ));
    }
    for (i, e) in doc.finding.iter().enumerate() {
        if let Some(why) = invalid(e) {
            return Err(miette!("{FILE}: finding {} ({e}): {why}", i + 1));
        }
    }
    Ok(Some(doc.finding))
}

/// Writes `entries` as the project's baseline.
pub fn write(dir: &Path, entries: Vec<Entry>) -> Result<(), Error> {
    let path = dir.join(FILE);
    let doc = Doc {
        baseline: VERSION,
        finding: entries,
    };
    let body = toml::to_string(&doc).map_err(|e| miette!("cannot write {FILE}: {e}"))?;
    std::fs::write(&path, format!("{HEADER}\n{body}"))
        .map_err(|e| miette!("cannot write {}: {e}", path.display()))
}

/// Where a finding is, to order findings of the same name.
type Pos = (String, u32, u32);

fn pos(at: &Loc) -> Pos {
    (at.file.clone(), at.line, at.column)
}

fn function_of(function: Option<&String>) -> String {
    function.cloned().unwrap_or_else(|| TOP_LEVEL.to_owned())
}

/// Every finding of `report`, named, with its mark, in report order.
fn findings(report: &mut Report) -> Vec<(Entry, Pos, &mut Option<Mark>)> {
    let opaque: std::collections::BTreeSet<Pos> = report
        .uncovered
        .iter()
        .filter(|u| !u.exact)
        .map(|u| pos(&u.at))
        .collect();
    let mut out: Vec<(Entry, Pos, &mut Option<Mark>)> = Vec::new();
    for p in &mut report.promises {
        let promise = format!("promise/{}", p.promise);
        for f in &mut p.findings {
            match f {
                UserFinding::Step {
                    at,
                    function,
                    baseline,
                    ..
                } => {
                    let name = Entry {
                        promise: promise.clone(),
                        entity: p.entity.clone(),
                        file: Some(at.file.clone()),
                        function: Some(function_of(function.as_ref())),
                        transition: None,
                        state: None,
                        dead: None,
                        opaque: false,
                        reason: None,
                    };
                    out.push((name, pos(at), baseline));
                }
                UserFinding::Havoc { places, .. } => {
                    for place in places {
                        let name = Entry {
                            promise: promise.clone(),
                            entity: p.entity.clone(),
                            file: Some(place.at.file.clone()),
                            function: Some(function_of(place.function.as_ref())),
                            transition: None,
                            state: None,
                            dead: None,
                            opaque: false,
                            reason: None,
                        };
                        out.push((name, pos(&place.at), &mut place.baseline));
                    }
                }
            }
        }
    }
    for e in &mut report.entities {
        for p in &mut e.promises {
            let promise = p.promise.name().to_owned();
            for f in &mut p.findings {
                let base = Entry {
                    promise: promise.clone(),
                    entity: e.entity.clone(),
                    file: None,
                    function: None,
                    transition: None,
                    state: None,
                    dead: None,
                    opaque: false,
                    reason: None,
                };
                match f {
                    Finding::Write {
                        at,
                        function,
                        transitions,
                    } => {
                        for t in transitions {
                            let name = Entry {
                                file: Some(at.file.clone()),
                                function: Some(function_of(function.as_ref())),
                                transition: Some(format!("{} -> {}", t.from, t.to)),
                                ..base.clone()
                            };
                            out.push((name, pos(at), &mut t.baseline));
                        }
                    }
                    Finding::Havoc {
                        places,
                        transitions,
                    } => {
                        for place in places {
                            // A slot per transition, for its mark.
                            place.baseline.resize(transitions.len(), None);
                            let p = pos(&place.at);
                            let file = Some(place.at.file.clone());
                            let fun = Some(function_of(place.function.as_ref()));
                            for (t, mark) in transitions.iter().zip(&mut place.baseline) {
                                let name = Entry {
                                    file: file.clone(),
                                    function: fun.clone(),
                                    transition: Some(format!("{} -> {}", t.from, t.to)),
                                    ..base.clone()
                                };
                                out.push((name, p.clone(), mark));
                            }
                        }
                    }
                    Finding::Unguarded {
                        at,
                        function,
                        baseline,
                    } => {
                        let name = Entry {
                            file: Some(at.file.clone()),
                            function: Some(function_of(function.as_ref())),
                            ..base
                        };
                        out.push((name, pos(at), baseline));
                    }
                    Finding::State {
                        state,
                        at,
                        unreachable,
                        baseline,
                    } => {
                        let name = Entry {
                            state: Some(state.clone()),
                            dead: Some(
                                if *unreachable {
                                    "unreachable"
                                } else {
                                    "dead-end"
                                }
                                .into(),
                            ),
                            ..base
                        };
                        out.push((name, pos(at), baseline));
                    }
                }
            }
        }
    }
    // A finding at a not-covered entry is at code the extractor cannot follow.
    for (name, at, _) in &mut out {
        name.opaque = opaque.contains(at);
    }
    out
}

/// The entries that accept every finding of `report`, sorted, keeping the
/// reason of each entry of `old` with the same name.
pub fn entries(report: &Report, old: &[Entry]) -> Vec<Entry> {
    let mut reasons: BTreeMap<Entry, Vec<Option<String>>> = BTreeMap::new();
    for e in old.iter().rev() {
        reasons.entry(e.name()).or_default().push(e.reason.clone());
    }
    let mut named: Vec<(Entry, Pos)> = names_with_pos(report);
    named.sort();
    named
        .into_iter()
        .map(|(name, _)| {
            let reason = reasons.get_mut(&name).and_then(Vec::pop).flatten();
            Entry { reason, ..name }
        })
        .collect()
}

fn names_with_pos(report: &Report) -> Vec<(Entry, Pos)> {
    let mut copy = report.clone();
    findings(&mut copy)
        .into_iter()
        .map(|(n, p, _)| (n, p))
        .collect()
}

/// Marks each finding of `report` known or new against `entries`, and adds
/// the baseline's summary: counts and the entries no finding matched. With
/// `--changed` or `--entity`, entries about what was not checked are not
/// stale.
pub fn apply(report: &mut Report, entries: &[Entry]) {
    let mut left: BTreeMap<Entry, Vec<&Entry>> = BTreeMap::new();
    for e in entries.iter().rev() {
        left.entry(e.name()).or_default().push(e);
    }
    let partial = report.since.is_some() || !report.not_selected.is_empty();
    let checked_entities: Vec<String> = report.entities.iter().map(|e| e.entity.clone()).collect();
    let checked_promises: Vec<(String, String)> = report
        .promises
        .iter()
        .map(|p| (format!("promise/{}", p.promise), p.entity.clone()))
        .collect();
    // A model over its budget has no findings, known or not.
    let over_entities: Vec<String> = report
        .entities
        .iter()
        .filter(|e| e.promises.iter().any(|p| p.verdict == Verdict::TooLarge))
        .map(|e| e.entity.clone())
        .collect();
    let over_promises: Vec<(String, String)> = report
        .promises
        .iter()
        .filter(|p| p.verdict == Verdict::TooLarge)
        .map(|p| (format!("promise/{}", p.promise), p.entity.clone()))
        .collect();
    let (mut known, mut new) = (0, 0);
    let mut found = findings(report);
    found.sort_by(|a, b| (&a.0, &a.1).cmp(&(&b.0, &b.1)));
    for (name, _, mark) in found {
        if left.get_mut(&name).and_then(Vec::pop).is_some() {
            *mark = Some(Mark::Known);
            known += 1;
        } else {
            *mark = Some(Mark::New);
            new += 1;
        }
    }
    let mut stale: Vec<Entry> = left
        .into_values()
        .flatten()
        .filter(|e| {
            let over = if e.promise.starts_with("promise/") {
                over_promises.contains(&(e.promise.clone(), e.entity.clone()))
            } else {
                over_entities.contains(&e.entity)
            };
            !over
                && (!partial
                    || if e.promise.starts_with("promise/") {
                        checked_promises.contains(&(e.promise.clone(), e.entity.clone()))
                    } else {
                        checked_entities.contains(&e.entity)
                    })
        })
        .cloned()
        .collect();
    stale.sort();
    report.baseline = Some(crate::check::report::BaselineSummary {
        file: FILE.into(),
        known,
        new,
        stale,
    });
}

/// A named function: where it starts and where it ends (line, column), and
/// its name.
type Named = ((u32, u32), (u32, u32), String);

/// A property's name as written: `#name` for a private one; `None` when it
/// is computed at run time.
fn key_name(key: &PropertyKey<'_>) -> Option<String> {
    match key {
        PropertyKey::PrivateIdentifier(p) => Some(format!("#{}", p.name)),
        key => key.static_name()?.into_cow_str().map(|c| c.into_owned()),
    }
}

/// The named functions of a project's source files, to name the function
/// that holds a write.
#[derive(Debug, Clone, Default)]
pub struct Functions {
    /// Per file: where each named function starts and ends, and its name.
    by_file: HashMap<String, Vec<Named>>,
}

impl Functions {
    pub(crate) fn of(project: &Project<'_>) -> Functions {
        let mut by_file = HashMap::new();
        for f in &project.files {
            let nodes = f.semantic.nodes();
            let mut list = Vec::new();
            for node in nodes.iter() {
                let (span, own) = match node.kind() {
                    AstKind::Function(func) => (func.span, func.name().map(|n| n.to_string())),
                    AstKind::ArrowFunctionExpression(a) => (a.span, None),
                    _ => continue,
                };
                // What the function is the value of, through parentheses
                // and type assertions.
                let mut parent = nodes.parent_node(node.id());
                while matches!(
                    parent.kind(),
                    AstKind::ParenthesizedExpression(_)
                        | AstKind::TSAsExpression(_)
                        | AstKind::TSSatisfiesExpression(_)
                        | AstKind::TSNonNullExpression(_)
                ) {
                    parent = nodes.parent_node(parent.id());
                }
                let class = || {
                    nodes.ancestors(parent.id()).find_map(|n| match n.kind() {
                        AstKind::Class(c) => {
                            Some(c.name().map_or("(class)".to_owned(), |n| n.to_string()))
                        }
                        _ => None,
                    })
                };
                let member = |prefix: &str, key: &PropertyKey<'_>| {
                    let key = key_name(key)?;
                    Some(match class() {
                        Some(c) => format!("{c}.{prefix}{key}"),
                        None => format!("{prefix}{key}"),
                    })
                };
                let name = match parent.kind() {
                    AstKind::MethodDefinition(m) => {
                        let mut prefix = String::new();
                        if m.r#static {
                            prefix.push_str("static ");
                        }
                        match m.kind {
                            MethodDefinitionKind::Get => prefix.push_str("get "),
                            MethodDefinitionKind::Set => prefix.push_str("set "),
                            MethodDefinitionKind::Method | MethodDefinitionKind::Constructor => {}
                        }
                        member(&prefix, &m.key)
                    }
                    AstKind::PropertyDefinition(p) => {
                        member(if p.r#static { "static " } else { "" }, &p.key)
                    }
                    AstKind::ObjectProperty(p) => key_name(&p.key),
                    AstKind::VariableDeclarator(d) => own
                        .clone()
                        .or(d.id.get_identifier_name().map(|n| n.to_string())),
                    AstKind::ExportDefaultDeclaration(_) => {
                        Some(own.unwrap_or_else(|| "(default)".to_owned()))
                    }
                    _ => own,
                };
                if let Some(name) = name {
                    let start = project.loc_in(f, span.start);
                    let end = project.loc_in(f, span.end);
                    list.push(((start.line, start.column), (end.line, end.column), name));
                }
            }
            by_file.insert(f.rel.clone(), list);
        }
        Functions { by_file }
    }

    /// The named functions holding `at`, outermost first, joined by `/`
    /// (`OrdersService.ship/apply`), or [`TOP_LEVEL`].
    pub fn name(&self, at: &Loc) -> String {
        let here = (at.line, at.column);
        let mut around: Vec<&Named> = self
            .by_file
            .get(&at.file)
            .map(|list| {
                list.iter()
                    .filter(|(start, end, _)| *start <= here && here <= *end)
                    .collect()
            })
            .unwrap_or_default();
        if around.is_empty() {
            return TOP_LEVEL.to_owned();
        }
        around.sort_by_key(|(start, ..)| *start);
        around
            .iter()
            .map(|(.., name)| name.as_str())
            .collect::<Vec<_>>()
            .join("/")
    }

    /// Names the function of every write finding and user finding.
    pub fn annotate(&self, report: &mut Report) {
        for p in &mut report.promises {
            for f in &mut p.findings {
                match f {
                    UserFinding::Step { at, function, .. } => {
                        *function = Some(self.name(at));
                    }
                    UserFinding::Havoc { places, .. } => {
                        for place in places {
                            place.function = Some(self.name(&place.at));
                        }
                    }
                }
            }
        }
        for r in &mut report.refinements {
            for f in &mut r.findings {
                f.function = Some(self.name(&f.at));
            }
        }
        for e in &mut report.entities {
            for p in &mut e.promises {
                for f in &mut p.findings {
                    match f {
                        Finding::Write { at, function, .. }
                        | Finding::Unguarded { at, function, .. } => {
                            *function = Some(self.name(at));
                        }
                        Finding::Havoc { places, .. } => {
                            for place in places {
                                place.function = Some(self.name(&place.at));
                            }
                        }
                        Finding::State { .. } => {}
                    }
                }
            }
        }
    }
}
