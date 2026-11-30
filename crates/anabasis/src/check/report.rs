//! What `anabasis check` reports: a verdict per promise and entity, where
//! each violation happens, and a counterexample in the code's words.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::{self, Write as _};
use std::time::Duration;

use serde::Serialize;

use super::model::{Micro, Model, Outcome, StmtKind};
use super::run::{Exploration, TraceState};
use super::tla::EventKind;
use super::value::Value;
use crate::ir::{Entity, Loc, Uncovered};

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum Promise {
    TerminalIsFinal,
    TransitionIsGuarded,
    NoStaleTransition,
    NoDeadState,
    FollowsTransitionTable,
}

impl Promise {
    pub const ALL: [Promise; 5] = [
        Promise::TerminalIsFinal,
        Promise::TransitionIsGuarded,
        Promise::NoStaleTransition,
        Promise::NoDeadState,
        Promise::FollowsTransitionTable,
    ];

    pub fn name(self) -> &'static str {
        match self {
            Promise::TerminalIsFinal => "terminal-is-final",
            Promise::TransitionIsGuarded => "transition-is-guarded",
            Promise::NoStaleTransition => "no-stale-transition",
            Promise::NoDeadState => "no-dead-state",
            Promise::FollowsTransitionTable => "follows-transition-table",
        }
    }
}

impl fmt::Display for Promise {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub enum Verdict {
    #[serde(rename = "holds")]
    Holds,
    #[serde(rename = "violated")]
    Violated,
    #[serde(rename = "n/a")]
    NotApplicable,
}

impl fmt::Display for Verdict {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Verdict::Holds => "holds",
            Verdict::Violated => "violated",
            Verdict::NotApplicable => "n/a",
        })
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct Report {
    pub checker: String,
    pub entities: Vec<EntityReport>,
    /// Entities not checked because nothing they depend on changed since
    /// `since` (`check --changed`).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub unchanged: Vec<String>,
    /// The commit `unchanged` is relative to.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub since: Option<String>,
    /// About the run as a whole.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub notes: Vec<String>,
    pub uncovered: Vec<Uncovered>,
}

impl Report {
    /// Whether any promise is violated on any entity.
    pub fn violated(&self) -> bool {
        self.entities
            .iter()
            .flat_map(|e| &e.promises)
            .any(|p| p.verdict == Verdict::Violated)
    }

    /// The verdict of `promise` over the whole project: violated on any
    /// entity, else holds on any, else n/a.
    pub fn verdict(&self, promise: Promise) -> Verdict {
        let verdicts: Vec<Verdict> = self
            .entities
            .iter()
            .flat_map(|e| &e.promises)
            .filter(|p| p.promise == promise)
            .map(|p| p.verdict)
            .collect();
        if verdicts.contains(&Verdict::Violated) {
            Verdict::Violated
        } else if verdicts.contains(&Verdict::Holds) {
            Verdict::Holds
        } else {
            Verdict::NotApplicable
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct EntityReport {
    pub entity: String,
    pub processes: usize,
    pub instances: u32,
    /// Distinct states of the model, from the last (complete) run.
    pub states: u64,
    pub runs: usize,
    /// Wall time of the check, from the IR to the report.
    pub seconds: f64,
    pub notes: Vec<String>,
    pub promises: Vec<PromiseReport>,
}

#[derive(Debug, Clone, Serialize)]
pub struct PromiseReport {
    pub promise: Promise,
    pub verdict: Verdict,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub why: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub findings: Vec<Finding>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Finding {
    /// Transitions a write can make that break the promise.
    Write {
        at: Loc,
        transitions: Vec<TransitionFinding>,
    },
    /// A write that enforces nothing about the status it starts from.
    Unguarded { at: Loc },
    /// A status no run reaches, or one with no way out.
    State {
        state: String,
        at: Loc,
        unreachable: bool,
    },
}

#[derive(Debug, Clone, Serialize)]
pub struct TransitionFinding {
    pub from: String,
    pub to: String,
    pub trace: Vec<Step>,
}

/// One step of a counterexample.
#[derive(Debug, Clone, Serialize)]
pub struct Step {
    pub process: String,
    pub run: usize,
    pub at: Loc,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub via: Vec<Loc>,
    pub what: String,
}

pub fn entity_report(
    entity: &Entity,
    model: &Model,
    exploration: &Exploration,
    unguarded: &[Loc],
    elapsed: Duration,
) -> EntityReport {
    let mut notes = Vec::new();
    if !model.starts_absent {
        notes.push(format!(
            "nothing in the code creates {}: the row may start in any status",
            entity.name
        ));
    }
    let mut by_kind: BTreeMap<EventKind, BTreeMap<String, Vec<&super::run::Found>>> =
        BTreeMap::new();
    let mut reached = BTreeSet::new();
    let mut exits = BTreeSet::new();
    for found in &exploration.found {
        let e = &found.event;
        match e.kind {
            EventKind::Reach => {
                reached.insert(e.to.clone());
            }
            EventKind::Exit => {
                exits.insert(e.from.clone());
            }
            kind => by_kind
                .entry(kind)
                .or_default()
                .entry(e.at.clone())
                .or_default()
                .push(found),
        }
    }
    if !model.starts_absent {
        reached.extend(model.states.iter().cloned());
    }
    let writes = |kind: EventKind| -> Vec<Finding> {
        let Some(by_at) = by_kind.get(&kind) else {
            return vec![];
        };
        by_at
            .iter()
            .map(|(at, founds)| {
                let mut transitions: Vec<TransitionFinding> = founds
                    .iter()
                    .map(|f| TransitionFinding {
                        from: f.event.from.clone(),
                        to: f.event.to.clone(),
                        trace: translate(model, &f.trace, &f.event.to),
                    })
                    .collect();
                transitions.sort_by(|a, b| (&a.from, &a.to).cmp(&(&b.from, &b.to)));
                Finding::Write {
                    at: Loc::try_from(at.clone()).unwrap_or(Loc {
                        file: at.clone(),
                        line: 0,
                        column: 0,
                    }),
                    transitions,
                }
            })
            .collect()
    };
    let verdict = |findings: &[Finding]| {
        if findings.is_empty() {
            Verdict::Holds
        } else {
            Verdict::Violated
        }
    };
    let mut promises = Vec::new();
    for promise in Promise::ALL {
        let report = match promise {
            Promise::TerminalIsFinal => {
                if model.terminal.is_empty() {
                    PromiseReport {
                        promise,
                        verdict: Verdict::NotApplicable,
                        why: Some(format!("{} has no terminal status", entity.name)),
                        findings: vec![],
                    }
                } else {
                    let findings = writes(EventKind::Terminal);
                    PromiseReport {
                        promise,
                        verdict: verdict(&findings),
                        why: None,
                        findings,
                    }
                }
            }
            Promise::TransitionIsGuarded => {
                let findings: Vec<Finding> = unguarded
                    .iter()
                    .map(|at| Finding::Unguarded { at: at.clone() })
                    .collect();
                PromiseReport {
                    promise,
                    verdict: verdict(&findings),
                    why: None,
                    findings,
                }
            }
            Promise::NoStaleTransition => {
                let findings = writes(EventKind::Stale);
                PromiseReport {
                    promise,
                    verdict: verdict(&findings),
                    why: None,
                    findings,
                }
            }
            Promise::NoDeadState => {
                let findings: Vec<Finding> = entity
                    .states
                    .iter()
                    .filter_map(|s| {
                        let unreachable = !reached.contains(&s.name);
                        let stuck = !model.terminal.contains(&s.name) && !exits.contains(&s.name);
                        (unreachable || stuck).then(|| Finding::State {
                            state: s.name.clone(),
                            at: s.at.clone(),
                            unreachable,
                        })
                    })
                    .collect();
                PromiseReport {
                    promise,
                    verdict: verdict(&findings),
                    why: None,
                    findings,
                }
            }
            Promise::FollowsTransitionTable => {
                if model.tables.is_empty() {
                    PromiseReport {
                        promise,
                        verdict: Verdict::NotApplicable,
                        why: Some("no transition table is declared".into()),
                        findings: vec![],
                    }
                } else {
                    let findings = writes(EventKind::Table);
                    PromiseReport {
                        promise,
                        verdict: verdict(&findings),
                        why: None,
                        findings,
                    }
                }
            }
        };
        promises.push(report);
    }
    EntityReport {
        entity: entity.name.clone(),
        processes: model.procs.len(),
        instances: model.instances,
        states: exploration.distinct,
        runs: exploration.runs,
        seconds: elapsed.as_secs_f64(),
        notes,
        promises,
    }
}

fn status_of(state: &TraceState, var: &str) -> String {
    state
        .vars
        .get(var)
        .and_then(Value::as_str)
        .unwrap_or("?")
        .to_owned()
}

/// What instance `me` saw of the row in `state`.
fn view(model: &Model, state: &TraceState, me: (usize, usize)) -> String {
    if !model.has_tx {
        return status_of(state, "status");
    }
    let holder = state.vars.get("rowLock").map(|v| v.items().to_vec());
    let mine = holder.is_some_and(|h| {
        h.len() == 2 && h[0].as_int() == Some(me.0 as i64) && h[1].as_int() == Some(me.1 as i64)
    });
    status_of(state, if mine { "status" } else { "committed" })
}

/// A counterexample, step by step, in the code's words. `last_to` is the
/// status the last step wrote (the event's), which a rollback in the same
/// step hides from the state after it.
pub fn translate(model: &Model, trace: &[TraceState], last_to: &str) -> Vec<Step> {
    let steps_total = trace.len().saturating_sub(1);
    let mut steps = Vec::new();
    if let Some(first) = trace.first()
        && !model.starts_absent
    {
        steps.push(Step {
            process: "(start)".into(),
            run: 0,
            at: Loc {
                file: "-".into(),
                line: 0,
                column: 0,
            },
            via: vec![],
            what: format!(
                "the {} row exists with status {}",
                model.entity,
                status_of(first, "status")
            ),
        });
    }
    for (i, pair) in trace.windows(2).enumerate() {
        let (before, after) = (&pair[0], &pair[1]);
        let (pid, k, aid) = after.step();
        let Some(proc) = model.procs.iter().find(|p| p.pid == pid) else {
            continue;
        };
        let Some(action) = proc.actions.iter().find(|a| a.id == aid) else {
            continue;
        };
        let stmt = &proc.stmts[action.stmt];
        let outcome = action.micro.iter().find_map(|m| match m {
            Micro::Run { outcome, .. } => Some(*outcome),
            _ => None,
        });
        let entity = &model.entity;
        let from = view(model, before, (pid, k));
        let rolled_back = action
            .micro
            .iter()
            .any(|m| matches!(m, Micro::TxEnd { commit: false, .. }));
        let to = if !rolled_back {
            status_of(after, "status")
        } else if i + 1 == steps_total && last_to != "-" {
            last_to.to_owned()
        } else {
            match &stmt.kind {
                StmtKind::Create {
                    status: super::model::Vals::One(v),
                }
                | StmtKind::Write {
                    to: super::model::Vals::One(v),
                    ..
                } => v.clone(),
                _ => "some status".into(),
            }
        };
        let mut what = match (&stmt.kind, outcome) {
            (StmtKind::Create { .. }, Some(Outcome::Hit)) => {
                format!("creates the {entity} row as {to}")
            }
            (StmtKind::Create { .. }, _) => format!("creates another {entity} row"),
            (StmtKind::Read { .. }, Some(Outcome::Hit)) => {
                format!("reads the {entity} row: {from}")
            }
            (StmtKind::Read { .. }, _) => format!("reads no {entity} row"),
            (StmtKind::ReadMany { .. }, Some(Outcome::Hit)) => {
                format!("lists {entity} rows: the row is among them, as {from}")
            }
            (StmtKind::ReadMany { .. }, _) => {
                format!("lists {entity} rows: the row is not among them")
            }
            (StmtKind::Write { .. }, Some(Outcome::Hit)) => {
                let landed = if stmt.in_tx { "" } else { " (committed)" };
                format!("writes {from} -> {to}{landed}")
            }
            (StmtKind::Write { .. }, _) => "updates no row".into(),
            (StmtKind::LockRow, Some(Outcome::Locked)) => {
                format!("locks the {entity} row (FOR UPDATE)")
            }
            (StmtKind::LockRow, _) => format!("finds no {entity} row to lock"),
            (StmtKind::LockKey { key }, _) => {
                format!("takes the advisory lock {}", model.keys[*key])
            }
            (StmtKind::Havoc, _) => {
                format!("runs code anabasis cannot follow, which leaves the row {to}")
            }
            (StmtKind::Commit { .. }, _) => "reaches the end of its transaction".into(),
        };
        for m in &action.micro {
            match m {
                Micro::TxEnd { commit: true, .. } => what.push_str(", commits"),
                Micro::TxEnd { commit: false, .. } => what.push_str(", rolls back"),
                Micro::Throw => what.push_str(", throws"),
                _ => {}
            }
        }
        steps.push(Step {
            process: proc.id.clone(),
            run: k,
            at: stmt.at.clone(),
            via: stmt.via.clone(),
            what,
        });
    }
    steps
}

/// The report as text, for people.
pub fn render(report: &Report) -> String {
    let mut out = String::new();
    for note in &report.notes {
        let _ = writeln!(out, "note: {note}\n");
    }
    for e in &report.entities {
        let _ = writeln!(
            out,
            "{} ({} processes, {} concurrent runs each; {} states, {} {} runs, {:.1} s)",
            e.entity, e.processes, e.instances, e.states, e.runs, report.checker, e.seconds
        );
        for note in &e.notes {
            let _ = writeln!(out, "  note: {note}");
        }
        for p in &e.promises {
            let why = p
                .why
                .as_ref()
                .map(|w| format!(" ({w})"))
                .unwrap_or_default();
            let _ = writeln!(out, "  {:<26}{}{why}", p.promise.name(), p.verdict);
            for f in &p.findings {
                match f {
                    Finding::Write { at, transitions } => {
                        let list: Vec<String> = transitions
                            .iter()
                            .map(|t| format!("{} -> {}", t.from, t.to))
                            .collect();
                        let _ = writeln!(out, "    {at}  {}", list.join(", "));
                        if let Some(t) = transitions.first() {
                            let _ = writeln!(out, "      how {} -> {} happens:", t.from, t.to);
                            for (i, s) in t.trace.iter().enumerate() {
                                let who = if s.run == 0 {
                                    s.process.clone()
                                } else {
                                    format!("{} #{}", s.process, s.run)
                                };
                                let _ = writeln!(out, "        {:>2}. {who}: {}", i + 1, s.what);
                                if s.run != 0 {
                                    let _ = writeln!(out, "            at {}", s.at);
                                }
                            }
                        }
                    }
                    Finding::Unguarded { at } => {
                        let _ = writeln!(
                            out,
                            "    {at}  constrains no status, and no lock taken before a tested read guards it"
                        );
                    }
                    Finding::State {
                        state,
                        at,
                        unreachable,
                    } => {
                        let why = if *unreachable {
                            "no run reaches it"
                        } else {
                            "no transition leaves it"
                        };
                        let _ = writeln!(out, "    {state} ({at}): {why}");
                    }
                }
            }
        }
        out.push('\n');
    }
    if !report.unchanged.is_empty() {
        let since = report
            .since
            .as_deref()
            .map(|s| format!(" since {s}"))
            .unwrap_or_default();
        let _ = writeln!(
            out,
            "Unchanged{since}, not checked: {}\n",
            report.unchanged.join(", ")
        );
    }
    if !report.uncovered.is_empty() {
        let _ = writeln!(
            out,
            "Not covered (modeled as \"anything may happen\", or left out):"
        );
        for u in &report.uncovered {
            let _ = writeln!(out, "  {}: {}", u.at, u.why);
        }
    }
    out
}
