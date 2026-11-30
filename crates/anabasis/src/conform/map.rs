//! Which statement of the IR each query of a trace is, and which entry point
//! each run of the trace is.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use serde_json::Value;

use super::trace::{Event, EventKind, Frame, Query, frames};
use crate::ir::{Ir, Key, Loc, Lock, Op, Row};

/// What a statement of the IR does, as far as conformance cares.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SiteKind {
    Create,
    Read { row: Row },
    ReadMany,
    Write { row: Row },
    LockRow { row: Row },
    LockKey { key: Key },
    Havoc,
}

impl SiteKind {
    /// The kind's name in the model (`tla::describe_kind`).
    pub fn tag(&self) -> &'static str {
        match self {
            SiteKind::Create => "create",
            SiteKind::Read { .. } => "read",
            SiteKind::ReadMany => "read_many",
            SiteKind::Write { .. } => "write",
            SiteKind::LockRow { .. } => "row lock",
            SiteKind::LockKey { .. } => "advisory lock",
            SiteKind::Havoc => "havoc",
        }
    }
}

/// One database statement of a process of the IR.
#[derive(Debug, Clone)]
pub struct Site {
    /// Index of the process in the IR.
    pub proc: usize,
    pub kind: SiteKind,
    /// `None` for an advisory lock.
    pub entity: Option<String>,
    pub at: Loc,
    pub via: Vec<Loc>,
}

impl Site {
    /// As `check::model::Stmt::key`.
    pub fn key(&self) -> String {
        let mut parts: Vec<String> = self.via.iter().map(ToString::to_string).collect();
        parts.push(self.at.to_string());
        parts.join(" > ")
    }
}

/// Every statement of every process of `ir`, and where its transactions start.
pub struct Index {
    pub sites: Vec<Site>,
    pub transactions: Vec<Transaction>,
}

/// A transaction of the IR: where it is filed, and which entities its code
/// creates rows of (the model pauses at its commit for those).
pub struct Transaction {
    pub proc: usize,
    pub at: Loc,
    pub creates: BTreeSet<String>,
}

fn creates(ops: &[Op], out: &mut BTreeSet<String>) {
    for op in ops {
        match op {
            // The model pauses before the commit of a transaction whose
            // body creates the row, and code it cannot follow may create.
            Op::Create { entity, .. } | Op::Havoc { entity, .. } => {
                out.insert(entity.clone());
            }
            Op::Transaction { body, .. } | Op::ForEach { body, .. } => creates(body, out),
            Op::If {
                then, otherwise, ..
            } => {
                creates(then, out);
                creates(otherwise, out);
            }
            _ => {}
        }
    }
}

impl Index {
    pub fn new(ir: &Ir) -> Index {
        let mut index = Index {
            sites: Vec::new(),
            transactions: Vec::new(),
        };
        for (i, p) in ir.processes.iter().enumerate() {
            index.walk(i, &p.body);
        }
        index
    }

    fn walk(&mut self, proc: usize, ops: &[Op]) {
        for op in ops {
            let (kind, entity, at, via) = match op {
                Op::Create {
                    entity, at, via, ..
                } => (SiteKind::Create, Some(entity), at, via),
                Op::Read {
                    entity,
                    row,
                    at,
                    via,
                    ..
                } => (SiteKind::Read { row: row.clone() }, Some(entity), at, via),
                Op::ReadMany {
                    entity, at, via, ..
                } => (SiteKind::ReadMany, Some(entity), at, via),
                Op::Write {
                    entity,
                    row,
                    at,
                    via,
                    ..
                } => (SiteKind::Write { row: row.clone() }, Some(entity), at, via),
                Op::Lock {
                    lock: Lock::Row { entity, row },
                    at,
                    via,
                } => (
                    SiteKind::LockRow { row: row.clone() },
                    Some(entity),
                    at,
                    via,
                ),
                Op::Lock {
                    lock: Lock::Advisory { key },
                    at,
                    via,
                } => (SiteKind::LockKey { key: key.clone() }, None, at, via),
                Op::Havoc { entity, at, via } => (SiteKind::Havoc, Some(entity), at, via),
                Op::Transaction { at, body, .. } => {
                    let mut made = BTreeSet::new();
                    creates(body, &mut made);
                    self.transactions.push(Transaction {
                        proc,
                        at: at.clone(),
                        creates: made,
                    });
                    self.walk(proc, body);
                    continue;
                }
                Op::If {
                    then, otherwise, ..
                } => {
                    self.walk(proc, then);
                    self.walk(proc, otherwise);
                    continue;
                }
                Op::ForEach { body, .. } => {
                    self.walk(proc, body);
                    continue;
                }
                Op::Throw { .. } => continue,
            };
            self.sites.push(Site {
                proc,
                kind,
                entity: entity.cloned(),
                at: at.clone(),
                via: via.clone(),
            });
        }
    }
}

/// The call path of a query in the project, outermost frame first: the
/// stack of its call, joined, inside an interactive transaction, to the
/// stack of the `$transaction` call up to the frame where the IR files the
/// transaction (frames from there in are the transaction's plumbing, such as
/// a configured wrapper, which `via` does not hold).
pub fn chain(q: &Query, root: &Path, index: &Index) -> Vec<Frame> {
    let mut out = Vec::new();
    // No call site of its own: the transaction's frames alone would make
    // its `$transaction` call look like the statement.
    let site = q.site.as_ref().map(|s| frames(s, root)).unwrap_or_default();
    if site.is_empty() {
        return out;
    }
    if let Some(tx) = &q.tx_site {
        let tx = frames(tx, root);
        let cut = tx
            .iter()
            .position(|f| index.transactions.iter().any(|t| f.on(&t.at)))
            .unwrap_or(tx.len());
        out.extend(tx[..cut].iter().cloned());
    }
    out.extend(site);
    out
}

/// The statements a call path can be, each with how many of its locations
/// the path shows (more is a better fit). The innermost frame must be the
/// statement's line; the outer frames are matched in order against `via`,
/// and frames that are not in it (the test calling in, a caller whose frame
/// the runtime kept) are skipped, as are entries of `via` the stack lacks (a
/// caller that returned the promise without awaiting it).
pub fn candidates(chain: &[Frame], index: &Index) -> Vec<(usize, usize)> {
    let Some(inner) = chain.last() else {
        return Vec::new();
    };
    let on_line: Vec<usize> = (0..index.sites.len())
        .filter(|&i| inner.on(&index.sites[i].at))
        .collect();
    // Two statements on one line: the one that starts last before the frame's
    // column (the frame points into the call).
    let columns: BTreeSet<u32> = on_line.iter().map(|&i| index.sites[i].at.column).collect();
    let column = columns
        .iter()
        .rev()
        .find(|c| **c <= inner.column)
        .or_else(|| columns.iter().next())
        .copied();
    let outer = &chain[..chain.len() - 1];
    on_line
        .into_iter()
        .filter(|&i| Some(index.sites[i].at.column) == column)
        .map(|i| (i, 1 + common(outer, &index.sites[i].via)))
        .collect()
}

/// The longest common subsequence of frames and locations, by line.
fn common(frames: &[Frame], via: &[Loc]) -> usize {
    let mut row = vec![0usize; via.len() + 1];
    for f in frames {
        let mut prev = 0;
        for (j, loc) in via.iter().enumerate() {
            let up = row[j + 1];
            row[j + 1] = if f.on(loc) { prev + 1 } else { up.max(row[j]) };
            prev = up;
        }
    }
    row[via.len()]
}

/// The statements a query may be, each with its score ([`candidates`]).
type Candidates = Vec<(usize, usize)>;

/// A query of the trace with the statement it is.
#[derive(Debug, Clone)]
pub struct Mapped {
    /// Index of the event in the trace.
    pub event: usize,
    /// The statements it may be, all of one process and with one key (an
    /// `upsert` is a create and a write at one place).
    pub sites: Vec<usize>,
}

/// A run of the trace: its entry point and its statements.
#[derive(Debug, Clone)]
pub struct Run {
    pub id: u64,
    pub proc: usize,
    pub queries: Vec<Mapped>,
}

/// A query that matches no statement of the IR.
#[derive(Debug, Clone)]
pub struct Unmapped {
    pub event: usize,
    /// Where the code made it (the innermost frame in the project).
    pub at: Option<Loc>,
    /// No `traceRun` around it.
    pub outside_run: bool,
    /// Whether it can change what a model tracks.
    pub changes: bool,
}

pub struct Mapping {
    pub runs: Vec<Run>,
    pub unmapped: Vec<Unmapped>,
}

/// Maps every query of `events` to its statement, and every run to its entry
/// point. An error names a run whose entry point cannot be told.
pub fn map(events: &[Event], ir: &Ir, root: &Path, index: &Index) -> Result<Mapping, String> {
    let mut by_run: BTreeMap<u64, Vec<(usize, Candidates)>> = BTreeMap::new();
    let mut unmapped = Vec::new();
    for (e, event) in events.iter().enumerate() {
        let EventKind::Query(q) = &event.kind else {
            continue;
        };
        let path = chain(q, root, index);
        let cands = candidates(&path, index);
        match (q.run, cands.is_empty()) {
            (Some(run), false) => by_run.entry(run).or_default().push((e, cands)),
            (run, _) => unmapped.push(Unmapped {
                event: e,
                at: path.last().map(Frame::loc),
                outside_run: run.is_none(),
                changes: changes(q, ir),
            }),
        }
    }
    let mut runs = Vec::new();
    for (id, queries) in by_run {
        let procs: BTreeSet<usize> = queries
            .iter()
            .flat_map(|(_, c)| c.iter().map(|(s, _)| index.sites[*s].proc))
            .collect();
        let mut best: Vec<(usize, usize)> = Vec::new();
        for p in procs {
            let mut total = 0;
            let mut fits = true;
            for (_, c) in &queries {
                match c
                    .iter()
                    .filter(|(s, _)| index.sites[*s].proc == p)
                    .map(|(_, score)| *score)
                    .max()
                {
                    Some(score) => total += score,
                    None => fits = false,
                }
            }
            if fits {
                best.push((p, total));
            }
        }
        let top = best.iter().map(|(_, t)| *t).max();
        let chosen: Vec<usize> = best
            .iter()
            .filter(|(_, t)| Some(*t) == top)
            .map(|(p, _)| *p)
            .collect();
        let first = &events[queries[0].0];
        let proc = match chosen.as_slice() {
            [p] => *p,
            [] => {
                return Err(format!(
                    "trace line {}: the statements of run {id} fit no single entry point of the IR",
                    first.line
                ));
            }
            many => {
                let names: Vec<&str> = many.iter().map(|p| ir.processes[*p].id.as_str()).collect();
                return Err(format!(
                    "trace line {}: run {id} may be any of {}; call it through its entry point, so the stack tells them apart",
                    first.line,
                    names.join(", ")
                ));
            }
        };
        let mut mapped = Vec::new();
        for (e, c) in queries {
            let top = c
                .iter()
                .filter(|(s, _)| index.sites[*s].proc == proc)
                .map(|(_, score)| *score)
                .max();
            let sites: Vec<usize> = c
                .iter()
                .filter(|(s, score)| index.sites[*s].proc == proc && Some(*score) == top)
                .map(|(s, _)| *s)
                .collect();
            let keys: BTreeSet<String> = sites.iter().map(|s| index.sites[*s].key()).collect();
            if keys.len() > 1 {
                return Err(format!(
                    "trace line {}: the statement may be any of {}",
                    events[e].line,
                    keys.into_iter().collect::<Vec<_>>().join(", ")
                ));
            }
            mapped.push(Mapped { event: e, sites });
        }
        runs.push(Run {
            id,
            proc,
            queries: mapped,
        });
    }
    Ok(Mapping { runs, unmapped })
}

const READS: [&str; 9] = [
    "findUnique",
    "findUniqueOrThrow",
    "findFirst",
    "findFirstOrThrow",
    "findMany",
    "count",
    "aggregate",
    "groupBy",
    "findRaw",
];

/// Whether a query can change what some model of `ir` tracks: anything but
/// a read, a write of a model that is not an entity, or an update that sets
/// neither the status nor a tracked number. Raw SQL other than a plain
/// `SELECT` can.
pub fn changes(q: &Query, ir: &Ir) -> bool {
    if READS.contains(&q.op.as_str()) {
        return false;
    }
    let Some(model) = &q.model else {
        let words = sql_words(&raw_sql(&q.args));
        let select = matches!(words.first().map(|w| w.0.as_str()), Some("SELECT" | "WITH"));
        let writes = words
            .iter()
            .enumerate()
            .any(|(i, (w, _))| match w.as_str() {
                // `FOR UPDATE` and `FOR NO KEY UPDATE` lock: a lock the IR does
                // not know only means fewer interleavings.
                "UPDATE" => {
                    let before = |n: usize| i.checked_sub(n).map(|j| words[j].0.as_str());
                    before(1) != Some("FOR") && (before(1), before(2)) != (Some("KEY"), Some("NO"))
                }
                "INSERT" | "DELETE" | "MERGE" | "CALL" | "DO" | "COPY" | "TRUNCATE" => true,
                _ => false,
            });
        // A function a `SELECT` calls may write (`SELECT close_order($1)`):
        // only the ones known not to are harmless.
        let calls = words
            .iter()
            .any(|(w, call)| *call && !HARMLESS.contains(&w.as_str()));
        return !(select && !writes && !calls);
    };
    // A nested write (`data: { order: { update: ... } }`) may change rows of
    // another model, an entity or not.
    if q.args.get("data").is_some_and(nested) {
        return true;
    }
    let Some(entity) = ir.entities.iter().find(|e| e.name == *model) else {
        return false;
    };
    match q.op.as_str() {
        "update" | "updateMany" | "updateManyAndReturn" => {
            let data = q.args.get("data").and_then(Value::as_object);
            data.is_none_or(|d| {
                d.keys().any(|k| {
                    entity.status.as_ref().is_some_and(|s| s.field == *k)
                        || entity.fields.iter().any(|f| f.name == *k)
                })
            })
        }
        _ => true,
    }
}

/// The operations of a write through a relation (scalar updates such as
/// `{ set }`, `{ push }` or `{ increment }` are not among them).
const NESTED: [&str; 10] = [
    "create",
    "createMany",
    "connectOrCreate",
    "update",
    "updateMany",
    "upsert",
    "delete",
    "deleteMany",
    "connect",
    "disconnect",
];

/// Whether a `data` object holds a write through a relation.
fn nested(data: &Value) -> bool {
    data.as_object().is_some_and(|d| {
        d.values().any(|v| {
            v.as_object()
                .is_some_and(|o| o.keys().any(|k| NESTED.contains(&k.as_str())))
        })
    })
}

/// SQL words followed by `(` that call nothing that writes: keywords and
/// built-in functions, advisory locks included.
const HARMLESS: &[&str] = &[
    "LIMIT",
    "OFFSET",
    "BY",
    "THEN",
    "ELSE",
    "WHEN",
    "CASE",
    "SELECT",
    "WITH",
    "AS",
    "IN",
    "VALUES",
    "EXISTS",
    "ANY",
    "ALL",
    "FROM",
    "JOIN",
    "ON",
    "WHERE",
    "AND",
    "OR",
    "NOT",
    "OVER",
    "FILTER",
    "USING",
    "CAST",
    "COALESCE",
    "NULLIF",
    "GREATEST",
    "LEAST",
    "LOWER",
    "UPPER",
    "LENGTH",
    "CONCAT",
    "COUNT",
    "SUM",
    "MIN",
    "MAX",
    "AVG",
    "NOW",
    "ROW",
    "ARRAY",
    "HASHTEXT",
    "HASHTEXTEXTENDED",
    "EXTRACT",
    "DATE_TRUNC",
    "PG_ADVISORY_XACT_LOCK",
    "PG_ADVISORY_XACT_LOCK_SHARED",
    "PG_ADVISORY_LOCK",
    "PG_TRY_ADVISORY_XACT_LOCK",
    "PG_TRY_ADVISORY_LOCK",
];

/// The words of an SQL text, upper-cased, outside string literals and
/// quoted identifiers (`"deletedAt"` and `'TODO '` hold no keyword), each
/// with whether a `(` follows it.
fn sql_words(sql: &str) -> Vec<(String, bool)> {
    let mut out: Vec<(String, bool)> = Vec::new();
    let mut word = String::new();
    let mut quote: Option<char> = None;
    for c in sql.chars() {
        if let Some(q) = quote {
            if c == q {
                quote = None;
                // A quoted name is a word of its own: `"close_order"(` calls it.
                out.push(("\"".into(), false));
            }
            continue;
        }
        if c.is_alphanumeric() || c == '_' {
            word.extend(c.to_uppercase());
            continue;
        }
        if !word.is_empty() {
            out.push((std::mem::take(&mut word), false));
        }
        if c == '(' {
            if let Some(last) = out.last_mut().filter(|l| !l.0.is_empty()) {
                last.1 = true;
            }
        } else if c == '\'' || c == '"' {
            quote = Some(c);
        } else if !c.is_whitespace() {
            out.push((String::new(), false));
        }
    }
    if !word.is_empty() {
        out.push((word, false));
    }
    out.retain(|(w, _)| !w.is_empty());
    out
}

/// The text of a raw query, as far as the trace holds it.
pub fn raw_sql(args: &Value) -> String {
    match args {
        Value::String(s) => s.clone(),
        Value::Array(items) => items.first().map(raw_sql).unwrap_or_default(),
        Value::Object(o) => match (o.get("strings"), o.get("query"), o.get("sql")) {
            (Some(Value::Array(parts)), _, _) => parts
                .iter()
                .filter_map(Value::as_str)
                .collect::<Vec<_>>()
                .join("?"),
            (_, Some(q), _) | (_, _, Some(q)) => raw_sql(q),
            _ => String::new(),
        },
        _ => String::new(),
    }
}
