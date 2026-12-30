//! Looks at the running service with the eyes of a flow file: which fields can be
//! read and where, what they are now, and what an `expect`, an `until` and each
//! `never` say of them. What cannot be read is never taken for true.

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fmt;
use std::sync::Arc;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::Value as Json;

use super::FlowFile;
use super::ast::Op;
use super::program::{
    Code, EntityId, Lit, LocalId, Origin, Over, Places, Program, Reading, SceneKind, Sent, Type,
    Value, Who, Words,
};
use anabasis_core::config::DatabaseKind;
use anabasis_core::redact::{REDACTED, is_secret_field};

/// A look at the service in a run of a scenario.
#[derive(Clone)]
pub struct Look {
    pub file: Arc<FlowFile>,
    pub scenario: usize,
    pub asks: Asks,
}

/// What a look is for. Each one also holds every `never`.
#[derive(Debug, Clone, PartialEq)]
pub enum Asks {
    /// The service starts as the file says.
    Start,
    /// The calls of this step were answered as the design does. `None` when what
    /// the design answers is not known.
    Answers {
        step: usize,
        design: Option<BTreeSet<Vec<bool>>>,
    },
    /// Only the `never`s.
    Rules,
    /// The `until` of this step comes true in this time.
    Until { step: usize, within: Duration },
    /// The `expect` of this step.
    Expect { step: usize },
}

impl fmt::Debug for Look {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Look({}, {:?})", self.scenario, self.asks)
    }
}

impl PartialEq for Look {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.file, &other.file)
            && self.scenario == other.scenario
            && self.asks == other.asks
    }
}

/// Something to ask the service, for one row or for all.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub enum Ask {
    Route {
        path: String,
        persona: Option<String>,
        headers: Vec<(String, String)>,
    },
    /// One statement, so that all of it is of the same moment, and the ids that it takes as
    /// `$1`, `$2`...
    Tables { query: String, ids: Vec<String> },
    /// The same in MySQL, which has no row as a value: a statement for each row, in one snapshot.
    Selects(Vec<Select>),
    /// What a stand-in counted.
    StandIn(String),
}

/// A statement that finds at most one row, the name of that row in the answer, and the ids it
/// takes as `?`.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct Select {
    pub name: String,
    pub query: String,
    pub ids: Vec<String>,
}

/// What came back.
#[derive(Debug, Clone)]
pub enum Came {
    Body(Json),
    /// 404 of a route about one row.
    NoRow,
}

/// What a look saw, as it goes to the evidence.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Seen {
    pub reads: Vec<Read>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub not_read: Vec<NotRead>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub claim: Option<Said>,
    /// Each `never` of the file, in order.
    pub rules: Vec<Said>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Read {
    pub what: String,
    pub value: Json,
    pub from: String,
    /// The row is not there, so the field is as the file starts it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub no_row: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct NotRead {
    pub what: String,
    pub why: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Verdict {
    Held,
    Broken,
    /// It needs something that cannot be read.
    NotChecked,
}

/// What the service says of an `expect`, an `until` or a `never`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Said {
    pub verdict: Verdict,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub found: Option<String>,
    /// The fields that it looked at.
    pub looked_at: Vec<String>,
    /// For a `never`, each way in which it could be broken, and whether the service came close to
    /// it: only one side kept it from happening, and something of it had moved.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tried: Vec<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub why: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Val {
    Number(i64),
    Bool(bool),
    Text(String),
    Row(usize),
}

impl Val {
    fn shown(&self) -> String {
        match self {
            Val::Number(n) => n.to_string(),
            Val::Bool(b) => b.to_string(),
            Val::Text(t) => format!("'{t}'"),
            Val::Row(_) => "a row".into(),
        }
    }

    fn json(&self) -> Json {
        match self {
            Val::Number(n) => Json::from(*n),
            Val::Bool(b) => Json::from(*b),
            Val::Text(t) => Json::from(t.clone()),
            Val::Row(_) => Json::Null,
        }
    }
}

/// A field of a row, or of a `one` (row 0).
type Cell = (EntityId, usize, usize);

/// The fields of the service at one moment.
#[derive(Clone, PartialEq)]
pub struct Picture {
    values: BTreeMap<Cell, (Val, Json, String, bool)>,
    not_read: BTreeMap<Cell, String>,
}

/// What a call of the test was told.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Told {
    Status(u16),
    /// Nothing yet: a stand-in holds what it asked.
    Held,
    /// Nothing yet, and nobody knows why.
    Nothing,
    /// It was not a request: it was done, and nobody answers.
    Done,
}

/// Something in the service that the file does not know how to read.
#[derive(Debug)]
pub struct Unreadable(pub String);

fn id_in(text: &str, id: Option<&str>) -> String {
    id.map_or_else(|| text.to_string(), |id| text.replace("{id}", id))
}

/// `calls - refused`, as what to add and what to take. A route has a space in it, and no sign
/// between spaces.
pub fn terms(text: &str) -> Vec<(i64, String)> {
    let mut all = Vec::new();
    let (mut sign, mut now) = (1, String::new());
    for word in text.split_whitespace() {
        match word {
            "+" | "-" => {
                all.push((sign, std::mem::take(&mut now)));
                sign = if word == "+" { 1 } else { -1 };
            }
            word => {
                if !now.is_empty() {
                    now.push(' ');
                }
                now.push_str(word);
            }
        }
    }
    all.push((sign, now));
    all
}

/// `{id}` in SQL is a parameter, so what is in an id never changes the statement.
pub(super) fn bound(
    kind: DatabaseKind,
    sql: &str,
    id: Option<&str>,
    ids: &mut Vec<String>,
) -> String {
    let Some(id) = id else { return sql.to_string() };
    let mut parts = sql.split("{id}");
    let mut out = parts.next().unwrap_or_default().to_string();
    for part in parts {
        // One for each place: Postgres gives each parameter one type.
        ids.push(id.to_string());
        match kind {
            DatabaseKind::Postgres => out.push_str(&format!("${}{part}", ids.len())),
            DatabaseKind::Mysql => out.push_str(&format!("?{part}")),
        }
    }
    out
}

fn quoted(kind: DatabaseKind, name: &str) -> String {
    let quote = match kind {
        DatabaseKind::Postgres => '"',
        DatabaseKind::Mysql => '`',
    };
    let plain = |part: &str| {
        !part.is_empty()
            && !part.starts_with(|c: char| c.is_ascii_digit())
            && part.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
    };
    match name.split('.').all(plain) {
        true => (name.split('.'))
            .map(|part| format!("{quote}{part}{quote}"))
            .collect::<Vec<_>>()
            .join("."),
        false => name.to_string(),
    }
}

impl Look {
    fn program(&self) -> &Program {
        &self.file.program
    }

    /// The rows of an entity: their place, and their id.
    fn rows(&self, e: EntityId) -> Vec<(usize, Option<&str>)> {
        match &self.program().entities[e].rows {
            Some(ids) => ids
                .iter()
                .enumerate()
                .map(|(i, id)| (i, Some(id.as_str())))
                .collect(),
            None => vec![(0, None)],
        }
    }

    fn label(&self, (e, row, f): Cell) -> String {
        let entity = &self.program().entities[e];
        let field = &entity.fields[f].name;
        match &entity.rows {
            Some(ids) => format!("{}[{}].{field}", entity.name, ids[row]),
            None => format!("{}.{field}", entity.name),
        }
    }

    /// Whether the value of a field is not to be shown.
    fn is_secret(&self, (e, _, f): Cell) -> bool {
        let place = self.place(e, f);
        is_secret_field(&self.program().entities[e].fields[f].name)
            || place.is_some_and(|(_, _, p)| p.split('.').any(is_secret_field))
    }

    /// Where a field is read: the place that names it, or else the one for all the fields. A
    /// route that only names others is the last, and only when it cannot be of another row.
    fn place(&self, e: EntityId, f: usize) -> Option<(usize, &Reading, String)> {
        let of = || (self.program().readings.iter().enumerate()).filter(|(_, r)| r.of == Some(e));
        let named = of().find_map(|(i, r)| match &r.fields {
            Places::Named(all) => {
                let (_, place) = all.iter().find(|(g, _)| *g == f)?;
                Some((i, r, place.clone()))
            }
            _ => None,
        });
        let field = &self.program().entities[e].fields[f].name;
        named
            .or_else(|| {
                of().find_map(|(i, r)| match &r.fields {
                    Places::Same => Some((i, r, field.clone())),
                    Places::Pattern(p) => Some((i, r, p.replace("{field}", field))),
                    Places::Named(_) => None,
                })
            })
            .or_else(|| {
                let one = self.program().entities[e].rows.is_none();
                of().find_map(|(i, r)| match &r.from {
                    Origin::Route { path, .. } if one || path.contains("{id}") => {
                        Some((i, r, field.clone()))
                    }
                    _ => None,
                })
            })
    }

    fn is_named(&self, e: EntityId, f: usize) -> bool {
        let readings = &self.program().readings;
        readings.iter().any(|r| {
            r.of == Some(e)
                && matches!(&r.fields, Places::Named(all) if all.iter().any(|(g, _)| *g == f))
        })
    }

    fn route(path: &str, who: &Who, id: Option<&str>) -> Ask {
        Ask::Route {
            path: id_in(path, id),
            persona: who.persona.clone(),
            headers: (who.headers.iter())
                .map(|(name, value)| (name.to_ascii_lowercase(), text_of(value, id)))
                .collect(),
        }
    }

    /// The name of a row in the statement that reads the tables.
    fn column(reading: usize, row: usize) -> String {
        format!("r{reading}_{row}")
    }

    /// Everything to ask for one picture of the service.
    pub fn asks(&self, kind: DatabaseKind) -> Vec<Ask> {
        let mut routes = BTreeSet::new();
        let (mut tables, mut ids) = (Vec::new(), Vec::new());
        let mut selects = Vec::new();
        for (i, r) in self.program().readings.iter().enumerate() {
            let Some(e) = r.of else { continue };
            match &r.from {
                Origin::Route { path, who } => {
                    let all = self.rows(e).into_iter();
                    routes.extend(all.map(|(_, id)| Self::route(path, who, id)));
                }
                Origin::Table { name, condition } => {
                    for (row, id) in self.rows(e) {
                        let columns = match &r.fields {
                            Places::Named(all) => (all.iter())
                                .map(|(f, place)| {
                                    let place = quoted(kind, place);
                                    format!("{} AS f{f}", bound(kind, &place, id, &mut ids))
                                })
                                .collect::<Vec<_>>()
                                .join(", "),
                            _ => "*".into(),
                        };
                        let select = format!(
                            "SELECT {columns} FROM {} WHERE {}",
                            quoted(kind, name),
                            bound(kind, condition, id, &mut ids),
                        );
                        let name = Self::column(i, row);
                        match kind {
                            DatabaseKind::Postgres => tables
                                .push(format!("(SELECT to_jsonb(r) FROM ({select}) r) AS {name}")),
                            DatabaseKind::Mysql => selects.push(Select {
                                name,
                                query: select,
                                ids: std::mem::take(&mut ids),
                            }),
                        }
                    }
                }
                Origin::Fake(name) => {
                    routes.insert(Ask::StandIn(name.clone()));
                }
            }
        }
        let tables = (!tables.is_empty()).then(|| Ask::Tables {
            query: format!("SELECT\n  {}", tables.join(",\n  ")),
            ids,
        });
        let selects = (!selects.is_empty()).then_some(Ask::Selects(selects));
        routes.into_iter().chain(tables).chain(selects).collect()
    }

    /// The fields in what came back.
    pub fn picture(&self, came: &BTreeMap<Ask, Came>) -> Result<Picture, Unreadable> {
        let mut out = Picture {
            values: BTreeMap::new(),
            not_read: BTreeMap::new(),
        };
        let nothing = Json::Null;
        let tables = came.iter().find_map(|(ask, came)| match (ask, came) {
            (Ask::Tables { .. } | Ask::Selects(_), Came::Body(all)) => {
                Some(all.get(0).unwrap_or(&nothing))
            }
            _ => None,
        });
        // MySQL has no type for true and false: they are 1 and 0.
        let bits = came.keys().any(|ask| matches!(ask, Ask::Selects(_)));
        for (e, entity) in self.program().entities.iter().enumerate() {
            for (row, id) in self.rows(e) {
                let mut missing: Vec<(Cell, String)> = Vec::new();
                let mut found = BTreeSet::new();
                for (f, field) in entity.fields.iter().enumerate() {
                    let cell = (e, row, f);
                    let Some((i, reading, place)) = self.place(e, f) else {
                        let why = "the file does not say where it is: `readFrom`".to_string();
                        out.not_read.insert(cell, why);
                        continue;
                    };
                    let sum;
                    let truth;
                    let (value, from) = match &reading.from {
                        Origin::Fake(name) => {
                            let from = format!("stand-in {name} → {place}");
                            let counts = match came.get(&Ask::StandIn(name.clone())) {
                                Some(Came::Body(counts)) => counts,
                                _ => &nothing,
                            };
                            let all = terms(&place).into_iter();
                            let all = all.map(|(sign, what)| Some(sign * counts[what].as_i64()?));
                            sum = all.sum::<Option<i64>>().map(Json::from);
                            found.insert(i);
                            (sum.as_ref(), from)
                        }
                        Origin::Route { path, who } => {
                            let place = id_in(&place, id);
                            let from = format!("GET {} → {place}", id_in(path, id));
                            let value = match came.get(&Self::route(path, who, id)) {
                                Some(Came::Body(body)) => {
                                    let value = anabasis_core::json_match::lookup(body, &place);
                                    // The row is there, whatever it says of the field.
                                    if value.is_some() || path.contains("{id}") {
                                        found.insert(i);
                                    }
                                    value
                                }
                                _ => None,
                            };
                            (value, from)
                        }
                        Origin::Table { name, .. } => {
                            let key = match &reading.fields {
                                Places::Named(_) => format!("f{f}"),
                                _ => place.clone(),
                            };
                            let of = tables.and_then(|t| t.get(Self::column(i, row)));
                            let value = of.filter(|r| !r.is_null()).and_then(|r| r.get(&key));
                            // A NULL in a row that is there is a value that the file cannot have.
                            if value.is_some_and(Json::is_null) {
                                return Err(Unreadable(format!(
                                    "`{}` is NULL in the table {name} → {place}: say what that \
                                     means there, such as `coalesce(sum(amount), 0)` or \
                                     `paid_at IS NOT NULL`",
                                    self.label(cell)
                                )));
                            }
                            let row_is_there = of.is_some_and(|r| !r.is_null());
                            if value.is_none() && row_is_there {
                                found.insert(i);
                            }
                            let is_bit = bits && field.ty == Type::Bool;
                            let value = match value.and_then(Json::as_u64).filter(|_| is_bit) {
                                Some(bit @ (0 | 1)) => {
                                    truth = Json::Bool(bit == 1);
                                    Some(&truth)
                                }
                                _ => value,
                            };
                            (value, format!("table {name} → {place}"))
                        }
                    };
                    match value.filter(|v| !v.is_null()) {
                        Some(raw) => {
                            let value = read(raw, &field.ty).map_err(|why| {
                                let why = match self.is_secret(cell) {
                                    true => "is not what the file has there".to_string(),
                                    false => why,
                                };
                                Unreadable(format!("`{}` {why} ({from})", self.label(cell)))
                            })?;
                            found.insert(i);
                            out.values.insert(cell, (value, raw.clone(), from, false));
                        }
                        None => missing.push((cell, from)),
                    }
                }
                for (cell, from) in missing {
                    let (i, ..) = self.place(e, cell.2).expect("it has a place");
                    let is_there = found.contains(&i);
                    if !is_there && (entity.rows.is_some() || from.starts_with("table ")) {
                        let start = &entity.fields[cell.2].start;
                        let start = Eval::new(self.program(), None)
                            .value(start, &HashMap::new())
                            .expect("a start reads nothing");
                        let json = start.json();
                        out.values.insert(cell, (start, json, from, true));
                    } else if self.is_named(e, cell.2) {
                        let what = self.label(cell);
                        return Err(Unreadable(format!(
                            "there is no `{what}` in {from}, or it is null"
                        )));
                    } else {
                        out.not_read
                            .insert(cell, format!("it is not in {from}, or it is null"));
                    }
                }
            }
        }
        Ok(out)
    }

    pub fn service(&self) -> Option<String> {
        self.program().services.first().cloned()
    }

    /// Whether this path is of one row, which may not be there.
    pub fn is_of_a_row(&self, path: &str) -> bool {
        self.program()
            .readings
            .iter()
            .any(|r| match (&r.from, r.of) {
                (Origin::Route { path: route, .. }, Some(e)) if route.contains("{id}") => {
                    self.rows(e).iter().any(|(_, id)| id_in(route, *id) == path)
                }
                _ => false,
            })
    }

    /// What was read for something that was said, or everything.
    pub fn shown(&self, seen: &Seen, said: Option<&Said>) -> String {
        let of = |r: &&Read| said.is_none_or(|s| s.looked_at.contains(&r.what));
        let all: Vec<_> = (seen.reads.iter().filter(of))
            .map(|r| match r.no_row {
                true => format!("{} = {} (there is no row)", r.what, r.value),
                false => format!("{} = {}", r.what, r.value),
            })
            .collect();
        all.join(", ")
    }

    /// The `never`s that the service broke.
    pub fn broken(&self, seen: &Seen) -> Option<String> {
        let nevers = self.program().nevers.iter().zip(&seen.rules);
        let all: Vec<_> = nevers
            .filter(|(_, said)| said.verdict == Verdict::Broken)
            .map(|(never, said)| {
                let (line, file) = self.file.source.spot(never.at);
                let at = match file {
                    Some(file) => format!("{file}:{line}"),
                    None => format!("line {line}"),
                };
                let read = self.shown(seen, Some(said));
                format!("'{}' happened ({at}): {read}", never.label)
            })
            .collect();
        (!all.is_empty()).then(|| all.join("; "))
    }

    /// What is as it should be, or what is not. A broken `never` says the most.
    pub fn wrong(&self, seen: &Seen, calls: &[Told], asked: usize) -> Result<String, String> {
        if let Asks::Start = self.asks {
            return match &seen.claim {
                Some(said) => Err(said.why.clone().unwrap_or_default()),
                None => Ok(format!(
                    "it starts as the file says: {}",
                    self.shown(seen, None)
                )),
            };
        }
        let mut wrong: Vec<String> = self.broken(seen).into_iter().collect();
        if let Asks::Answers { design, .. } = &self.asks {
            wrong.extend(answered(design.as_ref(), calls, asked).err());
        }
        if let Some(said) = seen.claim.as_ref().filter(|s| s.verdict == Verdict::Broken) {
            wrong.push(match (&said.expected, &said.found) {
                (Some(expected), Some(found)) => format!("expected {expected}, found {found}"),
                _ => format!("it is not so: {}", self.shown(seen, Some(said))),
            });
        }
        if !wrong.is_empty() {
            return Err(wrong.join("; "));
        }
        let unchecked = seen.claim.as_ref().and_then(|s| s.why.as_ref());
        Ok(match unchecked {
            Some(why) => format!("not checked: {why}"),
            None => self.shown(seen, seen.claim.as_ref()),
        })
    }

    /// The `never`s that this picture breaks and that read more than one place,
    /// which were not looked at in the same moment.
    pub fn is_torn(&self, seen: &Seen) -> bool {
        let several = |said: &Said| {
            let of = |r: &&Read| said.looked_at.contains(&r.what);
            let places = seen.reads.iter().filter(of).map(|r| {
                let place = r.from.split(" → ").next().unwrap_or_default();
                if place.starts_with("table ") {
                    "table"
                } else {
                    place
                }
            });
            places.collect::<BTreeSet<_>>().len() > 1
        };
        // An `until` looks again by itself.
        let claim = (seen.claim.iter()).filter(|_| !matches!(self.asks, Asks::Until { .. }));
        (seen.rules.iter().chain(claim)).any(|s| s.verdict == Verdict::Broken && several(s))
    }

    /// What `picture` says. `earlier` has the ones before it in the same run.
    pub fn see(&self, picture: &Picture, earlier: &[Picture]) -> Seen {
        let program = self.program();
        let trial = Trial {
            program,
            pictures: earlier.iter().chain([picture]).collect(),
        };
        let nevers = program.nevers.iter();
        let rules = nevers.map(|n| Said {
            tried: trial.of(&n.is),
            ..self.said(&n.is, picture, true)
        });
        let rules = rules.collect();
        let step = |step: usize| &program.scenarios[self.scenario].steps[step].kind;
        let claim = match &self.asks {
            Asks::Start => self.starts(picture),
            Asks::Answers { .. } | Asks::Rules => None,
            Asks::Until { step: s, .. } => match step(*s) {
                SceneKind::Until(is, _) => Some(self.said(is, picture, false)),
                _ => None,
            },
            Asks::Expect { step: s } => match step(*s) {
                SceneKind::Expect { value, is } => {
                    let mut said = self.said(is, picture, false);
                    let eval = Eval::new(program, Some(picture));
                    let show = |v: &Value| eval.value(v, &HashMap::new()).map(|v| v.shown());
                    said.found = show(value);
                    said.expected = match is {
                        Value::Binary(Op::Equal, _, wanted) => show(wanted),
                        Value::Among(_, all) => {
                            let all: Option<Vec<_>> = all.iter().map(show).collect();
                            all.map(|all| format!("one of {}", all.join(", ")))
                        }
                        _ => None,
                    };
                    let secret = (eval.reads.borrow().iter())
                        .chain(eval.unknown.borrow().iter())
                        .any(|cell| self.is_secret(*cell));
                    if secret {
                        said.found = said.found.map(|_| REDACTED.into());
                        said.expected = said.expected.map(|_| REDACTED.into());
                    }
                    Some(said)
                }
                _ => None,
            },
        };
        Seen {
            reads: (picture.values.iter())
                .map(|(cell, (_, raw, from, no_row))| {
                    let what = self.label(*cell);
                    Read {
                        value: match self.is_secret(*cell) {
                            true => Json::from(REDACTED),
                            false => raw.clone(),
                        },
                        what,
                        from: from.clone(),
                        no_row: *no_row,
                    }
                })
                .collect(),
            not_read: (picture.not_read.iter())
                .map(|(cell, why)| NotRead {
                    what: self.label(*cell),
                    why: why.clone(),
                })
                .collect(),
            claim,
            rules,
        }
    }

    /// Whether each field that is read starts as the file says.
    fn starts(&self, picture: &Picture) -> Option<Said> {
        let program = self.program();
        for (cell, (value, _, from, _)) in &picture.values {
            let start = &program.entities[cell.0].fields[cell.2].start;
            let start = Eval::new(program, None).value(start, &HashMap::new())?;
            if *value != start {
                let what = self.label(*cell);
                let show = |v: &Val| match self.is_secret(*cell) {
                    true => REDACTED.to_string(),
                    false => v.shown(),
                };
                return Some(Said {
                    verdict: Verdict::Broken,
                    expected: Some(show(&start)),
                    found: Some(show(value)),
                    why: Some(format!(
                        "before the first step `{what}` is {} in the service ({from}), and the \
                         file starts it as {}: make them the same, with `setup('...')` or in the \
                         file",
                        show(value),
                        show(&start)
                    )),
                    looked_at: vec![what],
                    tried: Vec::new(),
                });
            }
        }
        None
    }

    /// Whether `is` is so. A `never` is broken when it is.
    fn said(&self, is: &Value, picture: &Picture, never: bool) -> Said {
        let eval = Eval::new(self.program(), Some(picture));
        let verdict = match eval.value(is, &HashMap::new()) {
            Some(Val::Bool(b)) if b != never => Verdict::Held,
            Some(_) => Verdict::Broken,
            None => Verdict::NotChecked,
        };
        let why = (verdict == Verdict::NotChecked).then(|| {
            let mut all: Vec<String> = (eval.unknown.borrow().iter())
                .map(|cell| match picture.not_read.get(cell) {
                    Some(why) => format!("`{}`: {why}", self.label(*cell)),
                    None => format!("`{}` is not read", self.label(*cell)),
                })
                .collect();
            if eval.unseen.take() {
                all.push("nobody outside sees which runs are in the middle".into());
            }
            all.join("; ")
        });
        let looked_at = eval.reads.borrow().iter().map(|c| self.label(*c)).collect();
        Said {
            verdict,
            expected: None,
            found: None,
            looked_at,
            tried: Vec::new(),
            why,
        }
    }
}

/// Whether the service answered the calls as the design may.
/// Of the calls that were told nothing, at least `asked` went on to ask the provider.
fn answered(
    design: Option<&BTreeSet<Vec<bool>>>,
    calls: &[Told],
    asked: usize,
) -> Result<(), String> {
    let statuses = calls.iter().filter_map(|c| match c {
        Told::Status(s) => Some(*s),
        _ => None,
    });
    let statuses: Vec<u16> = statuses.collect();
    if let Some(status) = statuses.iter().find(|s| **s >= 500) {
        return Err(format!("the service answered {status}"));
    }
    let Some(design) = design else { return Ok(()) };
    let accepted: Vec<bool> = statuses.iter().map(|s| *s < 400).collect();
    let is_as = |way: &&Vec<bool>| {
        let went_on = (way.iter().zip(calls))
            .filter(|(accepts, told)| **accepts && **told == Told::Nothing)
            .count();
        let mut calls = way.iter().zip(calls);
        went_on >= asked
            && calls.all(|(accepts, told)| match told {
                Told::Status(s) => *accepts == (*s < 400),
                // It went on to ask the provider, so it was not refused.
                Told::Held => *accepts,
                Told::Nothing | Told::Done => true,
            })
    };
    if design.iter().any(|way| is_as(&way)) {
        return Ok(());
    }
    let word = |accepted: &bool| if *accepted { "accepts" } else { "refuses" };
    Err(
        match (
            statuses.as_slice(),
            design.iter().collect::<Vec<_>>().as_slice(),
        ) {
            ([status], [only]) if calls.len() == 1 => {
                let hint = match status {
                    401 | 403 => ": check who asks, `{ as: '...' }`",
                    404 | 405 => ": check the path, or whether what it is about exists",
                    429 => ": a rate limit may have said it, see `http_rate_limit`",
                    _ => "",
                };
                format!(
                    "the design {} this call, and the service answered {status}{hint}",
                    word(&only[0])
                )
            }
            _ => {
                let mut counts: BTreeSet<usize> = BTreeSet::new();
                counts.extend(design.iter().map(|d| d.iter().filter(|a| **a).count()));
                let counts: Vec<_> = counts.iter().map(usize::to_string).collect();
                let got: Vec<_> = statuses.iter().map(u16::to_string).collect();
                let took = accepted.iter().filter(|a| **a).count();
                let held = calls.iter().filter(|c| **c == Told::Held).count() + asked;
                if held > 0 {
                    let got = match got.is_empty() {
                        true => String::new(),
                        false => format!(", and it answered {} to the others", got.join(", ")),
                    };
                    return Err(format!(
                        "of these {} calls the design accepts {}, and {held} went on to ask the \
                         provider{got}",
                        calls.len(),
                        counts.join(" or ")
                    ));
                }
                if design
                    .iter()
                    .any(|d| d.iter().filter(|a| **a).count() == took)
                {
                    // As many as it may, and not the ones that it may.
                    let ways = design.iter().map(|way| {
                        let way: Vec<_> = way.iter().map(word).collect();
                        way.join(" and ")
                    });
                    let ways = ways.collect::<Vec<_>>().join(", or ");
                    return Err(format!(
                        "of these {} calls, in this order, the design {ways}, and the service \
                         answered {}",
                        calls.len(),
                        got.join(", ")
                    ));
                }
                format!(
                    "of these {} calls the design accepts {}, and the service answered {}",
                    calls.len(),
                    counts.join(" or "),
                    got.join(", ")
                )
            }
        },
    )
}

/// A value of the service as one of the file.
fn read(raw: &Json, ty: &Type) -> Result<Val, String> {
    let whole = |n: f64| (n.fract() == 0.0 && n.abs() < 9e15).then_some(n as i64);
    match ty {
        Type::Number => {
            let n = match raw {
                Json::Number(n) => n.as_i64().or_else(|| n.as_f64().and_then(whole)),
                Json::String(s) => {
                    (s.trim().parse().ok()).or_else(|| s.trim().parse::<f64>().ok().and_then(whole))
                }
                _ => None,
            };
            n.map(Val::Number)
                .ok_or_else(|| format!("is {raw}, and the file has a whole number there"))
        }
        Type::Bool => match raw {
            Json::Bool(b) => Ok(Val::Bool(*b)),
            _ => Err(format!("is {raw}, and the file has true or false there")),
        },
        Type::Text(words) => {
            let text = match raw {
                Json::String(s) => s.clone(),
                Json::Number(_) | Json::Bool(_) => raw.to_string(),
                _ => return Err(format!("is {raw}, and the file has a text there")),
            };
            match words {
                Words::These(all) if !all.contains(&text) => Err(format!(
                    "is '{text}', which is not one of its words: {}",
                    (all.iter().map(|w| format!("'{w}'")))
                        .collect::<Vec<_>>()
                        .join(", ")
                )),
                _ => Ok(Val::Text(text)),
            }
        }
        Type::Row(_) => Err("is a row".into()),
    }
}

/// A value of the file over a picture. `None` is "nobody knows", and goes on as
/// it does in logic: false and unknown is false.
struct Eval<'a> {
    program: &'a Program,
    picture: Option<&'a Picture>,
    reads: RefCell<BTreeSet<Cell>>,
    unknown: RefCell<BTreeSet<Cell>>,
    /// It asked about runs in the middle.
    unseen: std::cell::Cell<bool>,
}

type Locals = HashMap<LocalId, Option<Val>>;

impl<'a> Eval<'a> {
    fn new(program: &'a Program, picture: Option<&'a Picture>) -> Self {
        Eval {
            program,
            picture,
            reads: RefCell::default(),
            unknown: RefCell::default(),
            unseen: std::cell::Cell::new(false),
        }
    }

    fn bool(&self, v: &Value, locals: &Locals) -> Option<bool> {
        match self.value(v, locals)? {
            Val::Bool(b) => Some(b),
            _ => None,
        }
    }

    fn number(&self, v: &Value, locals: &Locals) -> Option<i64> {
        match self.value(v, locals)? {
            Val::Number(n) => Some(n),
            _ => None,
        }
    }

    fn value(&self, v: &Value, locals: &Locals) -> Option<Val> {
        match v {
            Value::Lit(Lit::Number(n)) => Some(Val::Number(*n)),
            Value::Lit(Lit::Bool(b)) => Some(Val::Bool(*b)),
            Value::Lit(Lit::Text(t)) => Some(Val::Text(t.clone())),
            // The service has the design, and no mutant.
            Value::Defect(_) => Some(Val::Bool(false)),
            Value::Const(c) => self.value(&self.program.constants[*c].real, &HashMap::new()),
            Value::Local(l) => locals.get(l).cloned().flatten(),
            Value::Field(e, f, row) => {
                let row = match row {
                    Some(row) => match self.value(row, locals)? {
                        Val::Row(row) => row,
                        _ => return None,
                    },
                    None => 0,
                };
                let cell = (*e, row, *f);
                match self.picture.and_then(|p| p.values.get(&cell)) {
                    Some((value, ..)) => {
                        self.reads.borrow_mut().insert(cell);
                        Some(value.clone())
                    }
                    None => {
                        self.unknown.borrow_mut().insert(cell);
                        None
                    }
                }
            }
            Value::Not(a) => self.bool(a, locals).map(|b| Val::Bool(!b)),
            Value::Minus(a) => (self.number(a, locals)?.checked_neg()).map(Val::Number),
            Value::Choose(cond, a, b) => match self.bool(cond, locals) {
                Some(true) => self.value(a, locals),
                Some(false) => self.value(b, locals),
                None => {
                    let (a, b) = (self.value(a, locals)?, self.value(b, locals)?);
                    (a == b).then_some(a)
                }
            },
            Value::Binary(op, a, b) => self.binary(*op, a, b, locals),
            Value::Among(a, all) => {
                let a = self.value(a, locals)?;
                let mut unknown = false;
                for item in all {
                    match self.value(item, locals) {
                        Some(item) if item == a => return Some(Val::Bool(true)),
                        Some(_) => {}
                        None => unknown = true,
                    }
                }
                (!unknown).then_some(Val::Bool(false))
            }
            Value::Rows(over, e, local, is) => {
                let rows = self.program.entities[*e].rows.as_ref()?.len();
                let is = |row: usize| {
                    let mut locals = locals.clone();
                    locals.insert(*local, Some(Val::Row(row)));
                    self.bool(is, &locals)
                };
                let all: Vec<Option<bool>> = (0..rows).map(is).collect();
                let decided = |by: bool| match all.contains(&Some(by)) {
                    true => Some(Val::Bool(by)),
                    false => (!all.contains(&None)).then_some(Val::Bool(!by)),
                };
                match over {
                    Over::Some => decided(true),
                    Over::Every => decided(false),
                    Over::Count => {
                        let all: Option<Vec<bool>> = all.into_iter().collect();
                        let count = all?.into_iter().filter(|is| *is).count();
                        Some(Val::Number(count as i64))
                    }
                }
            }
            Value::Call(f, args) => {
                let real = &self.program.functions[*f].real;
                let given = args.iter().map(|a| self.value(a, locals));
                let locals = real.params.iter().copied().zip(given).collect();
                match &real.code {
                    Code::Value(v) => self.value(v, &locals),
                    Code::Steps(_) => None,
                }
            }
            Value::Quiet | Value::Running(_) | Value::LastTry => {
                self.unseen.set(true);
                None
            }
            Value::OneOf(_) | Value::Maybe | Value::Wait(_) => None,
        }
    }

    fn binary(&self, op: Op, a: &Value, b: &Value, locals: &Locals) -> Option<Val> {
        if let Op::And | Op::Or = op {
            let decides = op == Op::Or;
            let a = self.bool(a, locals);
            if a == Some(decides) {
                return Some(Val::Bool(decides));
            }
            let b = self.bool(b, locals);
            return match (a, b) {
                (_, Some(b)) if b == decides => Some(Val::Bool(decides)),
                (Some(_), Some(b)) => Some(Val::Bool(b)),
                _ => None,
            };
        }
        // Both are looked at, so that what is missing is said at once.
        let (a, b) = (self.value(a, locals), self.value(b, locals));
        let (a, b) = (a?, b?);
        let numbers = match (&a, &b) {
            (Val::Number(a), Val::Number(b)) => Some((*a, *b)),
            _ => None,
        };
        Some(match op {
            Op::Equal => Val::Bool(a == b),
            Op::Different => Val::Bool(a != b),
            Op::Less => numbers.map(|(a, b)| Val::Bool(a < b))?,
            Op::LessOrEqual => numbers.map(|(a, b)| Val::Bool(a <= b))?,
            Op::More => numbers.map(|(a, b)| Val::Bool(a > b))?,
            Op::MoreOrEqual => numbers.map(|(a, b)| Val::Bool(a >= b))?,
            Op::Plus => Val::Number(numbers.and_then(|(a, b)| a.checked_add(b))?),
            Op::Minus => Val::Number(numbers.and_then(|(a, b)| a.checked_sub(b))?),
            Op::Times => Val::Number(numbers.and_then(|(a, b)| a.checked_mul(b))?),
            Op::And | Op::Or => unreachable!("they are above"),
        })
    }
}

/// Whether the service was put in the situation that a `never` is about.
///
/// A `never` is written as the ways in which it could be broken: at each `||` another one, and at
/// each `&&` one more side of the same. See [`tried`] for when a way was tried.
struct Trial<'a> {
    program: &'a Program,
    /// All of them in this run, up to now.
    pictures: Vec<&'a Picture>,
}

/// One comparison, over the pictures.
#[derive(Clone, Copy)]
struct Side {
    is: Option<bool>,
    was_true: bool,
    was_false: bool,
    /// What it compares was something else before.
    moved: bool,
    /// Words move from one to another without getting any closer, and numbers do not.
    number: bool,
}

/// What has to be true at once.
type Sides = Vec<Side>;
/// The same way of breaking a rule, in each row.
type Way = Vec<Sides>;

/// More than this is not opened, and is one side.
const MOST_SIDES: usize = 4_096;

/// The locals in each picture.
type Every = Vec<Locals>;

impl Trial<'_> {
    /// Whether each way of making `v` true was tried.
    fn of(&self, v: &Value) -> Vec<bool> {
        let ways = self.ways(v, false, &self.no_locals());
        ways.iter().map(|way| way.iter().any(tried)).collect()
    }

    fn no_locals(&self) -> Every {
        vec![Locals::new(); self.pictures.len()]
    }

    /// The ways in which `v` is true, or false with `not`.
    fn ways(&self, v: &Value, not: bool, locals: &Every) -> Vec<Way> {
        let all = |sides: Vec<Vec<Way>>| {
            let all = sides.into_iter().try_fold(vec![vec![Vec::new()]], both);
            all.unwrap_or_else(|| vec![vec![vec![self.side(v, not, locals)]]])
        };
        match v {
            Value::Lit(Lit::Bool(b)) if *b != not => vec![vec![Vec::new()]],
            Value::Lit(Lit::Bool(_)) => Vec::new(),
            // The service has the design, and no mutant.
            Value::Defect(_) => self.ways(&Value::Lit(Lit::Bool(false)), not, locals),
            Value::Const(c) => self.ways(&self.program.constants[*c].real, not, &self.no_locals()),
            Value::Not(a) => self.ways(a, !not, locals),
            Value::Call(f, args) => match self.open(*f, args, locals) {
                Some((body, locals)) => self.ways(body, not, &locals),
                None => vec![vec![vec![self.side(v, not, locals)]]],
            },
            Value::Binary(op @ (Op::And | Op::Or), a, b) => {
                let sides = [a, b].map(|side| self.ways(side, not, locals));
                match (*op == Op::And) != not {
                    true => all(sides.into()),
                    false => sides.concat(),
                }
            }
            Value::Choose(cond, a, b) => {
                let yes = [self.ways(cond, false, locals), self.ways(a, not, locals)];
                let no = [self.ways(cond, true, locals), self.ways(b, not, locals)];
                [all(yes.into()), all(no.into())].concat()
            }
            Value::Rows(over @ (Over::Some | Over::Every), e, local, is) => {
                let rows = self.program.entities[*e].rows.as_ref().map_or(0, Vec::len);
                let of = |row: usize| {
                    let mut locals = locals.clone();
                    for at in &mut locals {
                        at.insert(*local, Some(Val::Row(row)));
                    }
                    self.ways(is, not, &locals)
                };
                let sides = (0..rows).map(of);
                match (*over == Over::Every) != not {
                    true => all(sides.collect()),
                    false => (sides.reduce(|mut ways, more| {
                        (ways.iter_mut().zip(more)).for_each(|(way, more)| way.extend(more));
                        ways
                    }))
                    .unwrap_or_default(),
                }
            }
            _ => vec![vec![vec![self.side(v, not, locals)]]],
        }
    }

    /// What a function gives, and its locals.
    fn open(&self, f: usize, args: &[Value], locals: &Every) -> Option<(&Value, Every)> {
        let real = &self.program.functions[f].real;
        let Code::Value(body) = &real.code else {
            return None;
        };
        let given = self.pictures.iter().zip(locals).map(|(at, locals)| {
            let eval = Eval::new(self.program, Some(at));
            let given = args.iter().map(|a| eval.value(a, locals));
            real.params.iter().copied().zip(given).collect()
        });
        Some((body, given.collect()))
    }

    /// What `v` was in each picture, and is in the last one.
    fn values(&self, v: &Value, locals: &Every) -> Vec<Option<Val>> {
        (self.pictures.iter().zip(locals))
            .map(|(at, locals)| Eval::new(self.program, Some(at)).value(v, locals))
            .collect()
    }

    fn side(&self, v: &Value, not: bool, locals: &Every) -> Side {
        let mut compared = Vec::new();
        match v {
            Value::Binary(_, a, b) => {
                self.terms(a, locals, &mut compared);
                self.terms(b, locals, &mut compared);
            }
            Value::Among(a, _) => self.terms(a, locals, &mut compared),
            _ => compared.push(self.values(v, locals)),
        }
        let truth = self.values(v, locals).into_iter().map(|v| match v {
            Some(Val::Bool(b)) => Some(b != not),
            _ => None,
        });
        let truth: Vec<_> = truth.collect();
        let known = |term: &Vec<Option<Val>>| term.iter().flatten().cloned().collect::<Vec<_>>();
        let compared: Vec<_> = compared.iter().map(known).collect();
        Side {
            is: truth.last().copied().flatten(),
            was_true: truth.contains(&Some(true)),
            was_false: truth.contains(&Some(false)),
            moved: compared
                .iter()
                .any(|term| term.iter().any(|v| *v != term[0])),
            number: (compared.iter().flatten()).any(|v| matches!(v, Val::Number(_))),
        }
    }

    /// The terms of a sum: one that has to stay the same does not move, and its terms do.
    fn terms(&self, v: &Value, locals: &Every, out: &mut Vec<Vec<Option<Val>>>) {
        match v {
            Value::Binary(Op::Plus | Op::Minus | Op::Times, a, b) => {
                self.terms(a, locals, out);
                self.terms(b, locals, out);
            }
            Value::Minus(a) => self.terms(a, locals, out),
            Value::Call(f, args) => match self.open(*f, args, locals) {
                Some((body, locals)) => self.terms(body, &locals, out),
                None => out.push(self.values(v, locals)),
            },
            _ => out.push(self.values(v, locals)),
        }
    }
}

/// `&&`: each way of one with each way of the other. `None` when they are too many.
fn both(a: Vec<Way>, b: Vec<Way>) -> Option<Vec<Way>> {
    let size = |ways: &[Way]| {
        ways.iter()
            .flatten()
            .map(|sides| sides.len() + 1)
            .sum::<usize>()
    };
    if size(&a).saturating_mul(size(&b)) > MOST_SIDES {
        return None;
    }
    let join = |a: &Way, b: &Way| -> Way {
        let with = |a: &Sides| {
            b.iter()
                .map(|b| [a.as_slice(), b].concat())
                .collect::<Way>()
        };
        a.iter().flat_map(with).collect()
    };
    let with = |a: &Way| b.iter().map(|b| join(a, b)).collect::<Vec<_>>();
    Some(a.iter().flat_map(with).collect())
}

/// Whether one side alone keeps it from happening, and the run got there: that side moved, and it
/// is a number, or it was true before, or another side became true. A service that refunded nothing
/// does not try `refunded && !debited`, whatever else the status was.
fn tried(sides: &Sides) -> bool {
    let mut missing = sides.iter().filter(|s| s.is != Some(true));
    let (Some(one), None) = (missing.next(), missing.next()) else {
        return false;
    };
    let became = |s: &Side| s.is == Some(true) && s.was_false;
    let close = sides.len() == 1 || one.number || one.was_true || sides.iter().any(became);
    one.is == Some(false) && one.moved && close
}

fn fixed(l: &Lit) -> Json {
    match l {
        Lit::Number(n) => Json::from(*n),
        Lit::Bool(b) => Json::from(*b),
        Lit::Text(t) => Json::from(t.clone()),
    }
}

/// What a request sends, about this row.
pub fn json_of(sent: &Sent, id: Option<&str>) -> Json {
    match sent {
        Sent::Fixed(l) => fixed(l),
        Sent::Row => Json::from(id.unwrap_or_default()),
        Sent::List(all) => all.iter().map(|s| json_of(s, id)).collect(),
        Sent::Object(all) => (all.iter())
            .map(|(name, s)| (name.clone(), json_of(s, id)))
            .collect::<serde_json::Map<_, _>>()
            .into(),
        Sent::Text(_) => Json::from(text_of(sent, id)),
    }
}

/// The same, as one text.
pub fn text_of(sent: &Sent, id: Option<&str>) -> String {
    match sent {
        Sent::Text(all) => all.iter().map(|s| text_of(s, id)).collect(),
        _ => match json_of(sent, id) {
            Json::String(s) => s,
            other => other.to_string(),
        },
    }
}
