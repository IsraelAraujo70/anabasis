//! The trace `anabasis.trace.ts` writes: one JSON object per line.

use std::path::Path;

use serde::Deserialize;
use serde_json::Value;

use crate::ir::Loc;

/// The version of the trace format this reader knows.
pub const FORMAT: u64 = 1;

/// The file `anabasis init` writes the instrumentation to.
pub const FILE: &str = "anabasis.trace.ts";

/// What `anabasis init` writes to [`FILE`].
pub const SOURCE: &str = include_str!("../../assets/anabasis.trace.ts");

#[derive(Debug, Clone)]
pub struct Event {
    /// 1-based line in the trace file.
    pub line: usize,
    pub kind: EventKind,
}

#[derive(Debug, Clone)]
pub enum EventKind {
    Query(Box<Query>),
    Commit { tx: u64 },
    Rollback { tx: u64, error: Option<Failure> },
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Query {
    pub run: Option<u64>,
    pub tx: Option<u64>,
    /// `None` for raw SQL.
    pub model: Option<String>,
    pub op: String,
    #[serde(default)]
    pub args: Value,
    /// What the query returned; `None` when it failed.
    #[serde(default)]
    pub result: Option<Value>,
    #[serde(default)]
    pub error: Option<Failure>,
    /// The stack of the call that made the query, innermost frame first.
    #[serde(default)]
    pub site: Option<Vec<String>>,
    /// The stack of the `$transaction` call of the transaction it runs in.
    #[serde(default)]
    pub tx_site: Option<Vec<String>>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Failure {
    pub name: String,
    #[serde(default)]
    pub code: Option<String>,
    #[serde(default)]
    pub message: String,
}

impl Failure {
    /// A failure the model shows: a statement that found no row it must
    /// find (`update`, `findUniqueOrThrow`), or the code throwing.
    pub fn modeled(&self) -> bool {
        match self.code.as_deref() {
            Some("P2025") => true,
            Some(_) => false,
            None => !self.name.starts_with("Prisma"),
        }
    }
}

#[derive(Deserialize)]
struct Line {
    anabasis: Option<u64>,
    ev: String,
    #[serde(default)]
    tx: Option<u64>,
    #[serde(default)]
    error: Option<Failure>,
}

/// Reads a trace; the error names the line.
pub fn parse(text: &str) -> Result<Vec<Event>, String> {
    let mut events = Vec::new();
    for (i, raw) in text.lines().enumerate() {
        let line = i + 1;
        if raw.trim().is_empty() {
            continue;
        }
        let value: Value =
            serde_json::from_str(raw).map_err(|e| format!("line {line}: not JSON ({e})"))?;
        let head: Line = serde_json::from_value(value.clone())
            .map_err(|e| format!("line {line}: not a trace event ({e})"))?;
        if head.anabasis != Some(FORMAT) {
            return Err(format!(
                "line {line}: trace format {:?}, this anabasis reads {FORMAT}: write the trace with the anabasis.trace.ts `anabasis init` writes",
                head.anabasis
            ));
        }
        let kind = match head.ev.as_str() {
            "query" => EventKind::Query(Box::new(
                serde_json::from_value(value).map_err(|e| format!("line {line}: {e}"))?,
            )),
            "commit" => EventKind::Commit {
                tx: head
                    .tx
                    .ok_or_else(|| format!("line {line}: a commit with no tx"))?,
            },
            "rollback" => EventKind::Rollback {
                tx: head
                    .tx
                    .ok_or_else(|| format!("line {line}: a rollback with no tx"))?,
                error: head.error,
            },
            other => return Err(format!("line {line}: unknown event {other:?}")),
        };
        events.push(Event { line, kind });
    }
    Ok(events)
}

/// A frame of a stack, in the project: `file` relative to its root.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Frame {
    pub file: String,
    pub line: u32,
    pub column: u32,
}

impl Frame {
    pub fn loc(&self) -> Loc {
        Loc {
            file: self.file.clone(),
            line: self.line,
            column: self.column,
        }
    }

    /// The same line of the same file: stacks give the column of the called
    /// property or of an `await`, the IR the start of the call.
    pub fn on(&self, loc: &Loc) -> bool {
        self.file == loc.file && self.line == loc.line
    }
}

/// The frames of `stack` (innermost first) that are in the project at
/// `root`, outermost first. The instrumentation itself, dependencies and
/// files outside the project are left out.
pub fn frames(stack: &[String], root: &Path) -> Vec<Frame> {
    let root = root.to_string_lossy();
    let mut out: Vec<Frame> = stack
        .iter()
        .filter_map(|raw| {
            let raw = raw.strip_prefix("file://").unwrap_or(raw);
            let mut parts = raw.rsplitn(3, ':');
            let column = parts.next()?.parse().ok()?;
            let line = parts.next()?.parse().ok()?;
            let path = parts.next()?;
            let rel = path.strip_prefix(root.as_ref())?.strip_prefix('/')?;
            if rel.contains("node_modules/") || rel.rsplit('/').next() == Some(FILE) {
                return None;
            }
            Some(Frame {
                file: rel.to_owned(),
                line,
                column,
            })
        })
        .collect();
    out.reverse();
    out
}
