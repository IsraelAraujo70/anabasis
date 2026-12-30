//! Tells a counterexample in the words and lines of the flow file.

use std::fmt::Write as _;

use serde::Serialize;

use super::FlowFile;
use super::ast::At;
use super::steps::Var;
use super::tla::{FOUND, Is, Told};
use anabasis_core::redact;
use anabasis_core::trace::TraceStep;

/// How a `never` happens, or how an `expect` finds something else.
#[derive(Debug, Clone, Serialize)]
pub struct Story {
    pub file: String,
    /// The sentence of the `never`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub never: Option<String>,
    /// The `expect` of a scenario, and what it finds at the end of these steps.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expect: Option<Expected>,
    /// The line of the `never` or of the `expect`.
    pub line: usize,
    pub steps: Vec<Moment>,
}

#[derive(Debug, Clone, Serialize)]
pub struct Expected {
    pub text: String,
    pub found: String,
}

/// One step: a flow that ran.
#[derive(Debug, Clone, Serialize)]
pub struct Moment {
    /// The flow, or the topic of a consumer.
    pub flow: String,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub consumer: bool,
    /// The row it was about, when the step changed one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub row: Option<String>,
    /// Which of the runs in the middle, for a flow that waits.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub run: Option<String>,
    /// The file of the line, when it is not the one of the story: a flow of an imported file.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub file: Option<String>,
    pub line: usize,
    pub text: String,
    /// What the provider answered in this step.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub answer: Option<String>,
    /// The process died here, while it waited.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub died: bool,
    /// The call was refused, or changed nothing.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub nothing: bool,
    pub changes: Vec<Change>,
    /// What happened to the messages.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub messages: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct Change {
    pub what: String,
    pub from: String,
    pub to: String,
    /// The lines that may have done it.
    pub lines: Vec<usize>,
    /// Those in another file than the story's, as `file:line`.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub elsewhere: Vec<String>,
}

impl Story {
    pub fn render(&self) -> String {
        let (file, line) = (&self.file, self.line);
        let steps = match self.steps.len() {
            1 => "1 step".to_string(),
            n => format!("{n} steps"),
        };
        let mut out = match (&self.expect, self.never.as_deref().unwrap_or_default()) {
            (Some(e), _) if self.steps.is_empty() => {
                format!("{file}:{line}  {} finds {} at once\n", e.text, e.found)
            }
            (Some(e), _) => {
                format!(
                    "{file}:{line}  {} finds {} after {steps}:\n",
                    e.text, e.found
                )
            }
            (None, never) if self.steps.is_empty() => {
                format!("{file}:{line}  never('{never}') is true before anything happens\n")
            }
            (None, never) => format!("{file}:{line}  never('{never}') happens in {steps}:\n"),
        };
        for (i, m) in self.steps.iter().enumerate() {
            let row = m.row.as_ref().map(|r| format!(" {r}")).unwrap_or_default();
            let run = m
                .run
                .as_ref()
                .map(|r| format!(" (run {r})"))
                .unwrap_or_default();
            let answer = m
                .answer
                .as_ref()
                .map(|a| format!(" -> '{a}'"))
                .unwrap_or_default();
            let died = if m.died { "the process dies at " } else { "" };
            let answer = if m.nothing {
                "  (nothing changes)".into()
            } else {
                answer
            };
            let _ = writeln!(
                out,
                "  {}. {}:{}  {}'{}'{row}{run}  {died}{}{answer}",
                i + 1,
                m.file.as_deref().unwrap_or(file),
                m.line,
                if m.consumer { "consumer of " } else { "" },
                m.flow,
                m.text
            );
            for said in &m.messages {
                let _ = writeln!(out, "       {said}");
            }
            for c in &m.changes {
                let lines: Vec<_> = (c.lines.iter().map(|l| format!("line {l}")))
                    .chain(c.elsewhere.iter().cloned())
                    .collect();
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
    /// Those in another file than the one that was asked for, as `file:line`.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub elsewhere: Vec<String>,
}

impl Growth {
    pub fn say(&self) -> String {
        let lines: Vec<_> = (self.lines.iter().map(|l| format!("line {l}")))
            .chain(self.elsewhere.iter().cloned())
            .collect();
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

/// The values of a variable as the checker prints it, each with its row and run
/// when there are several. A function is `[t1 |-> 0, t2 |-> 1]`, `<<0, 1>>` when
/// it counts from 1, or `("a b" :> 0 @@ "c d" :> 1)` when an id is not a name.
pub(super) fn cells(text: &str) -> Vec<(Vec<String>, String)> {
    let mut out = Vec::new();
    cells_in(text, &mut Vec::new(), &mut out);
    out
}

fn cells_in(text: &str, path: &mut Vec<String>, out: &mut Vec<(Vec<String>, String)>) {
    let text = text.trim();
    let inside = |open, close| {
        text.strip_prefix(open)
            .and_then(|t: &str| t.strip_suffix(close))
    };
    let (body, between, arrow) = match (inside("[", "]"), inside("(", ")"), inside("<<", ">>")) {
        (Some(b), _, _) => (b, ",", "|->"),
        (_, Some(b), _) => (b, "@@", ":>"),
        (_, _, Some(b)) => (b, ",", ""),
        _ => return out.push((path.clone(), unquoted(text))),
    };
    for (i, cell) in split(body, between).into_iter().enumerate() {
        let (key, value) = match arrow.is_empty() {
            true => ((i + 1).to_string(), cell),
            false => match split(cell, arrow).as_slice() {
                [key, value] => (unquoted(key), *value),
                _ => return out.push((path.clone(), unquoted(text))),
            },
        };
        path.push(key);
        cells_in(value, path, out);
        path.pop();
    }
}

/// Splits outside the texts and the values inside others.
fn split<'a>(text: &'a str, by: &str) -> Vec<&'a str> {
    let (mut out, mut start, mut quoted, mut i) = (Vec::new(), 0, false, 0);
    let mut depth = 0usize;
    let bytes = text.as_bytes();
    while i < bytes.len() {
        let here = &bytes[i..];
        match bytes[i] {
            b'\\' if quoted => i += 1,
            b'"' => quoted = !quoted,
            _ if quoted => {}
            _ if depth == 0 && here.starts_with(by.as_bytes()) => {
                out.push(&text[start..i]);
                i += by.len();
                start = i;
                continue;
            }
            b'[' | b'(' | b'{' => depth += 1,
            b']' | b')' | b'}' => depth = depth.saturating_sub(1),
            b'<' if here.starts_with(b"<<") => (depth, i) = (depth + 1, i + 1),
            b'>' if here.starts_with(b">>") => (depth, i) = (depth.saturating_sub(1), i + 1),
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

/// The steps that are in another file than the story say which; the others say nothing.
fn in_file(mut steps: Vec<Moment>, file: &str) -> Vec<Moment> {
    for m in &mut steps {
        if m.file.as_deref() == Some(file) {
            m.file = None;
        }
    }
    steps
}

impl FlowFile {
    /// The lines of these places that are in `file`, and the others as `file:line`.
    fn lines_in<'a>(
        &self,
        places: impl Iterator<Item = &'a At>,
        file: &str,
    ) -> (Vec<usize>, Vec<String>) {
        let (mut here, mut elsewhere) = (Vec::new(), Vec::new());
        for at in places {
            let p = self.source.place(*at);
            match p.file == file {
                true => here.push(p.line),
                false => elsewhere.push(format!("{}:{}", p.file, p.line)),
            }
        }
        (here, elsewhere)
    }

    /// The counterexample `trace`, which ends where `invariant` is violated.
    /// `None` when it is not about a rule of the file.
    pub fn story(&self, trace: &[TraceStep], invariant: &str) -> Option<Story> {
        let rule = self.model.rules.iter().position(|r| r == invariant)?;
        let never = &self.program.nevers[rule];
        let place = self.source.place(never.at);
        Some(Story {
            steps: in_file(self.moments(trace)?, &place.file),
            file: place.file,
            never: Some(never.label.clone()),
            expect: None,
            line: place.line,
        })
    }

    /// The counterexample of an `expect` of the scenario of a check.
    pub fn expected_story(
        &self,
        check: usize,
        trace: &[TraceStep],
        invariant: &str,
    ) -> Option<Story> {
        let i = self.model.checks[check].scenario?;
        let expects = &self.model.scenarios.as_ref()?.expects[i];
        let (_, step) = expects.iter().find(|(rule, _)| rule == invariant)?;
        let (text, line, file) = self.scene_in(check, *step)?;
        let mut vars = trace.last()?.state.0.iter();
        let (_, found) = vars.find(|(name, _)| name == FOUND)?;
        let secret = text
            .split(|c: char| !(c.is_alphanumeric() || c == '_'))
            .any(redact::is_secret_field);
        Some(Story {
            steps: in_file(self.moments(trace)?, &file),
            file,
            never: None,
            expect: Some(Expected {
                found: match secret {
                    true => redact::REDACTED.to_string(),
                    false => found.trim().replace('"', "'"),
                },
                text,
            }),
            line,
        })
    }

    /// What each step of a trace is. `None` when one is not of the file.
    fn moments(&self, trace: &[TraceStep]) -> Option<Vec<Moment>> {
        let mut steps = Vec::new();
        for pair in trace.windows(2) {
            let [before, after] = pair else { continue };
            let name = after.action.as_deref()?;
            let model = &self.model;
            let told = (model.scenarios.as_ref()).and_then(|s| s.told.get(name));
            let f = match told {
                Some(Told::Silent) => continue,
                Some(Told::Action(f, _)) => *f,
                Some(Told::Nothing(flow, _)) => {
                    let of = |a: &super::tla::Action| a.flow == *flow;
                    model.actions.iter().position(of)?
                }
                None => model.actions.iter().position(|a| a.name == name)?,
            };
            let action = &model.actions[f];
            let acting_file = self.source.place(action.at).file;
            let flow = &self.program.flows[action.flow];
            let (mut row, mut run) = (None, None);
            if let Some(Told::Nothing(_, id)) = told {
                row = id.clone();
            }
            // The row of the message that a consumer has in hand.
            let message = flow.consumer.as_ref().and(flow.row);
            let mut message_of = None;
            let (mut changes, mut messages) = (Vec::new(), Vec::new());
            for v in &self.model.variables {
                let of = |s: &TraceStep| {
                    let found = s.state.0.iter().find(|(name, _)| *name == v.name);
                    found.map(|(_, value)| cells(value)).unwrap_or_default()
                };
                let changed = || {
                    of(before)
                        .into_iter()
                        .zip(of(after))
                        .filter(|(a, b)| a != b)
                };
                if let (Is::Kept(f, l), Some(m)) = (v.is, message)
                    && (f, l) == (action.flow, m)
                {
                    message_of = Some((of(before), of(after)));
                }
                let (e, field) = match v.is {
                    Is::Field(Var::Field(e, f)) => (e, f),
                    Is::Field(Var::Queue(t)) => {
                        let own = flow.consumer.as_ref().is_some_and(|c| c.topic == t);
                        for ((mut path, from), (_, to)) in changed() {
                            let level = path.pop().unwrap_or_default();
                            let about = path.pop();
                            let more = to.parse::<i64>().ok() > from.parse::<i64>().ok();
                            // The message that it takes, and not one that it sends.
                            if own && !more && row.is_none() {
                                row = about.clone();
                            }
                            let label = &self.program.topics[t].label;
                            let of = about.map(|a| format!(" about {a}")).unwrap_or_default();
                            messages.push(match (more, level.as_str()) {
                                (true, "0") => format!("a message{of} waits in '{label}'"),
                                (true, n) => {
                                    format!("the message{of} goes to retry {n} of '{label}'")
                                }
                                (false, "0") => continue,
                                (false, n) => format!("this is retry {n} of the message"),
                            });
                        }
                        continue;
                    }
                    // Which run moved, and of which row.
                    Is::At(of) if of == action.flow => {
                        if let Some(((mut path, _), _)) = changed().next() {
                            run = path.pop();
                            row = path.pop().or(row);
                        }
                        continue;
                    }
                    _ => continue,
                };
                let entity = &self.program.entities[e];
                let field_name = &entity.fields[field].name;
                for ((path, from), (_, to)) in changed() {
                    let id = path.first().cloned();
                    if flow.each == Some(e) && row.is_none() {
                        row = id.clone();
                    }
                    let shown = |value: String| match redact::is_secret_field(field_name) {
                        true => redact::REDACTED.to_string(),
                        false => value,
                    };
                    let places = self.changes[f].get(&Var::Field(e, field));
                    let (lines, elsewhere) =
                        self.lines_in(places.into_iter().flatten(), &acting_file);
                    changes.push(Change {
                        what: format!("{}.{field_name}", id.as_ref().unwrap_or(&entity.name)),
                        from: shown(from),
                        to: shown(to),
                        lines,
                        elsewhere,
                    });
                }
            }
            if let (Some((before, after)), Some(run), None) = (message_of, &run, &row) {
                let at = |all: Vec<(Vec<String>, String)>| {
                    let mine = all.into_iter().find(|(path, _)| path.last() == Some(run));
                    mine.map(|(_, id)| id).filter(|id| id != "-")
                };
                row = at(before).or_else(|| at(after));
            }
            let place = self.source.place(action.at);
            // With one run at a time, its number says nothing.
            let run = run.filter(|_| flow.at_once.is_none_or(|(n, _)| n > 1));
            steps.push(Moment {
                consumer: flow.consumer.is_some(),
                messages,
                run,
                answer: match told {
                    Some(Told::Action(_, Some(word))) => Some(word.clone()),
                    _ => action.answer.clone(),
                },
                died: action.crash,
                nothing: matches!(told, Some(Told::Nothing(..))),
                flow: flow.label.clone(),
                row,
                file: Some(place.file),
                line: place.line,
                text: place.text,
                changes,
            });
        }
        Some(steps)
    }

    /// The number that passes its limit at the end of `trace`, which violates a
    /// rule of [`FlowFile::numbers_within`].
    pub fn growth(&self, trace: &[TraceStep], rule: &str) -> Option<Growth> {
        let v: usize = rule.strip_prefix("grows_")?.parse().ok()?;
        let v = self.model.variables.get(v)?;
        let Is::Field(var) = v.is else {
            return None;
        };
        let (_, value) = trace.last()?.state.0.iter().find(|(n, _)| *n == v.name)?;
        let largest =
            |(_, value): &(Vec<String>, String)| value.parse::<i64>().map_or(0, i64::unsigned_abs);
        let (row, to) = cells(value).into_iter().max_by_key(largest)?;
        let places = self.changes.iter().filter_map(|c| c.get(&var)).flatten();
        let (mut lines, mut elsewhere) = self.lines_in(places, &self.source.label);
        lines.sort_unstable();
        lines.dedup();
        elsewhere.sort_unstable();
        elsewhere.dedup();
        Some(Growth {
            what: match var {
                Var::Field(e, f) => {
                    let entity = &self.program.entities[e];
                    let field = &entity.fields[f].name;
                    format!("{}.{field}", row.first().unwrap_or(&entity.name))
                }
                Var::Queue(t) => format!("messages in '{}'", self.program.topics[t].label),
            },
            to,
            steps: trace.len() - 1,
            lines,
            elsewhere,
        })
    }
}
