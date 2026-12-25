//! Tells a counterexample in the words and lines of the flow file.

use std::fmt::Write as _;

use serde::Serialize;

use super::FlowFile;
use super::tla::Is;
use crate::redact;
use crate::tla_check::TraceStep;

/// How a `never` happens.
#[derive(Debug, Clone, Serialize)]
pub struct Story {
    pub file: String,
    /// The sentence of the `never`, and its line.
    pub never: String,
    pub line: usize,
    pub steps: Vec<Moment>,
}

/// One step: a flow that ran.
#[derive(Debug, Clone, Serialize)]
pub struct Moment {
    pub flow: String,
    /// The row it was about, when the step changed one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub row: Option<String>,
    pub line: usize,
    pub text: String,
    pub changes: Vec<Change>,
}

#[derive(Debug, Clone, Serialize)]
pub struct Change {
    pub what: String,
    pub from: String,
    pub to: String,
    /// The lines that may have done it.
    pub lines: Vec<usize>,
}

impl Story {
    pub fn render(&self) -> String {
        let (file, line, never) = (&self.file, self.line, &self.never);
        let mut out = match self.steps.len() {
            0 => format!("{file}:{line}  never('{never}') is true before anything happens\n"),
            1 => format!("{file}:{line}  never('{never}') happens in 1 step:\n"),
            n => format!("{file}:{line}  never('{never}') happens in {n} steps:\n"),
        };
        for (i, m) in self.steps.iter().enumerate() {
            let row = m.row.as_ref().map(|r| format!(" {r}")).unwrap_or_default();
            let _ = writeln!(
                out,
                "  {}. {file}:{}  '{}'{row}  {}",
                i + 1,
                m.line,
                m.flow,
                m.text
            );
            for c in &m.changes {
                let lines: Vec<_> = c.lines.iter().map(|l| format!("line {l}")).collect();
                let _ = writeln!(
                    out,
                    "       {}: {} -> {}   ({})",
                    c.what,
                    c.from,
                    c.to,
                    lines.join(" or ")
                );
            }
        }
        out
    }
}

/// A field that goes up, or down, again and again.
#[derive(Debug, Clone, Serialize)]
pub struct Growth {
    pub what: String,
    /// Where it got, and in how many steps.
    pub to: String,
    pub steps: usize,
    /// Every line that changes it.
    pub lines: Vec<usize>,
}

impl Growth {
    pub fn say(&self) -> String {
        let lines: Vec<_> = self.lines.iter().map(|l| format!("line {l}")).collect();
        format!(
            "`{}` grows: it is {} after {} steps ({}). Give the flow a `times`, or change it only \
             under a condition that ends",
            self.what,
            self.to,
            self.steps,
            lines.join(", ")
        )
    }
}

/// The values of a variable as the checker prints it: one, or one for each row.
/// Rows are printed `[t1 |-> 0, t2 |-> 1]`, or `("a b" :> 0 @@ "c d" :> 1)`
/// when an id is not a name.
pub(super) fn cells(text: &str) -> Vec<(Option<String>, String)> {
    let text = text.trim();
    let inside = |open, close| {
        text.strip_prefix(open)
            .and_then(|t: &str| t.strip_suffix(close))
    };
    let (body, between, arrow) = match (inside('[', ']'), inside('(', ')')) {
        (Some(b), _) => (b, ",", "|->"),
        (_, Some(b)) => (b, "@@", ":>"),
        _ => return vec![(None, unquoted(text))],
    };
    split(body, between)
        .into_iter()
        .map(|cell| match split(cell, arrow).as_slice() {
            [row, value] => (Some(unquoted(row)), unquoted(value)),
            _ => (None, unquoted(cell)),
        })
        .collect()
}

/// Splits outside the texts.
fn split<'a>(text: &'a str, by: &str) -> Vec<&'a str> {
    let (mut out, mut start, mut quoted, mut i) = (Vec::new(), 0, false, 0);
    let bytes = text.as_bytes();
    while i < bytes.len() {
        match bytes[i] {
            b'\\' if quoted => i += 1,
            b'"' => quoted = !quoted,
            _ if !quoted && bytes[i..].starts_with(by.as_bytes()) => {
                out.push(&text[start..i]);
                i += by.len();
                start = i;
                continue;
            }
            _ => {}
        }
        i += 1;
    }
    out.push(&text[start..]);
    out
}

fn unquoted(text: &str) -> String {
    let text = text.trim();
    match text.strip_prefix('"').and_then(|t| t.strip_suffix('"')) {
        Some(t) => t.replace("\\\"", "\"").replace("\\\\", "\\"),
        None => text.to_string(),
    }
}

impl FlowFile {
    /// The counterexample `trace`, which ends where `invariant` is violated.
    /// `None` when it is not about a rule of the file.
    pub fn story(&self, trace: &[TraceStep], invariant: &str) -> Option<Story> {
        let rule = self.model.rules.iter().position(|r| r == invariant)?;
        let never = &self.program.nevers[rule];
        let line = |at| self.source.place(at).line;
        let mut steps = Vec::new();
        for pair in trace.windows(2) {
            let [before, after] = pair else { continue };
            let action = after.action.as_deref()?;
            let f = self.model.actions.iter().position(|a| a == action)?;
            let flow = &self.program.flows[f];
            let mut row = None;
            let mut changes = Vec::new();
            for v in &self.model.variables {
                let Is::Field((e, field)) = v.is else {
                    continue;
                };
                let entity = &self.program.entities[e];
                let field_name = &entity.fields[field].name;
                let of = |s: &TraceStep| {
                    let found = s.state.0.iter().find(|(name, _)| *name == v.name);
                    found.map(|(_, value)| cells(value)).unwrap_or_default()
                };
                for ((id, from), (_, to)) in of(before).into_iter().zip(of(after)) {
                    if from == to {
                        continue;
                    }
                    if flow.each == Some(e) && row.is_none() {
                        row = id.clone();
                    }
                    let shown = |value: String| match redact::is_secret_field(field_name) {
                        true => redact::REDACTED.to_string(),
                        false => value,
                    };
                    let places = self.changes[f].get(&(e, field));
                    changes.push(Change {
                        what: format!("{}.{field_name}", id.as_ref().unwrap_or(&entity.name)),
                        from: shown(from),
                        to: shown(to),
                        lines: places.into_iter().flatten().map(|at| line(*at)).collect(),
                    });
                }
            }
            let place = self.source.place(flow.at);
            steps.push(Moment {
                flow: flow.label.clone(),
                row,
                line: place.line,
                text: place.text.to_string(),
                changes,
            });
        }
        Some(Story {
            file: self.source.label.clone(),
            never: never.label.clone(),
            line: line(never.at),
            steps,
        })
    }

    /// The number that passes its limit at the end of `trace`, which violates a
    /// rule of [`FlowFile::numbers_within`].
    pub fn growth(&self, trace: &[TraceStep], rule: &str) -> Option<Growth> {
        let v: usize = rule.strip_prefix("grows_")?.parse().ok()?;
        let v = self.model.variables.get(v)?;
        let Is::Field(var) = v.is else {
            return None;
        };
        let entity = &self.program.entities[var.0];
        let (_, value) = trace.last()?.state.0.iter().find(|(n, _)| *n == v.name)?;
        let largest = |(_, value): &(Option<String>, String)| {
            value.parse::<i64>().map_or(0, i64::unsigned_abs)
        };
        let (row, to) = cells(value).into_iter().max_by_key(largest)?;
        let places = self.changes.iter().filter_map(|c| c.get(&var)).flatten();
        let mut lines: Vec<_> = places.map(|at| self.source.place(*at).line).collect();
        lines.sort_unstable();
        lines.dedup();
        let field = &entity.fields[var.1].name;
        Some(Growth {
            what: format!("{}.{field}", row.as_ref().unwrap_or(&entity.name)),
            to,
            steps: trace.len() - 1,
            lines,
        })
    }
}
