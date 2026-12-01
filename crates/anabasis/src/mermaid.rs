//! One Mermaid state diagram per entity, drawn from the IR.
//!
//! An edge is a transition some write can make as the code means it: from the
//! states its `where` allows and that the conditions on the way there (tests
//! on a read of the same row) allow, to the state it sets. It is a picture of
//! intent, not the model checker's verdict: a test that may be stale by the
//! time the write lands still narrows the edge here.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fmt::Write as _;

use crate::ir::{Cond, CreateStatus, Entity, Ir, Op, Row, To, Where};

const ANY: &str = "ANY_STATUS";

pub fn render(ir: &Ir) -> String {
    let mut out = String::new();
    for entity in ir.entities.iter().filter(|e| e.status.is_some()) {
        let _ = writeln!(
            out,
            "## {}\n\n```mermaid\n{}```\n",
            entity.name,
            diagram(ir, entity)
        );
    }
    if !ir.uncovered.is_empty() {
        out.push_str("## Not covered\n\n");
        for u in &ir.uncovered {
            let _ = writeln!(out, "- `{}`: {}", u.at, u.why);
        }
        out.push('\n');
    }
    out
}

/// The `stateDiagram-v2` body for one entity.
pub fn diagram(ir: &Ir, entity: &Entity) -> String {
    let states: Vec<String> = entity.states.iter().map(|s| s.name.clone()).collect();
    let mut edges: BTreeMap<(String, String), BTreeSet<String>> = BTreeMap::new();
    for process in &ir.processes {
        let mut walk = Walk {
            entity,
            states: &states,
            process: &process.id,
            edges: &mut edges,
            rows: HashMap::new(),
        };
        walk.block(&process.body, &Ctx::default());
    }
    let mut out = String::from("stateDiagram-v2\n");
    for state in &states {
        let _ = writeln!(out, "  {state}");
    }
    if edges.keys().any(|(_, to)| to == ANY) {
        let _ = writeln!(out, "  state \"any status\" as {ANY}");
    }
    let index = |s: &str| {
        if s == "[*]" {
            0
        } else {
            states
                .iter()
                .position(|x| x == s)
                .map_or(usize::MAX, |i| i + 1)
        }
    };
    let mut ordered: Vec<_> = edges.into_iter().collect();
    ordered.sort_by_key(|((from, to), _)| (index(from), index(to)));
    for ((from, to), processes) in ordered {
        let label: Vec<&str> = processes.iter().map(String::as_str).collect();
        let _ = writeln!(out, "  {from} --> {to}: {}", label.join(", "));
    }
    for terminal in &entity.terminal {
        let _ = writeln!(out, "  {terminal} --> [*]");
    }
    out
}

/// What the conditions on the way to a statement say about each bind.
#[derive(Clone, Default)]
struct Ctx {
    allowed: HashMap<String, BTreeSet<String>>,
}

struct Walk<'w> {
    entity: &'w Entity,
    states: &'w [String],
    process: &'w str,
    edges: &'w mut BTreeMap<(String, String), BTreeSet<String>>,
    /// The row each read bind of this entity selected.
    rows: HashMap<String, Row>,
}

impl Walk<'_> {
    fn edge(&mut self, from: &str, to: &str) {
        self.edges
            .entry((from.to_owned(), to.to_owned()))
            .or_default()
            .insert(self.process.to_owned());
    }

    fn block(&mut self, ops: &[Op], ctx: &Ctx) {
        let mut ctx = ctx.clone();
        for op in ops {
            match op {
                Op::Create { entity, status, .. } if *entity == self.entity.name => {
                    let to = match status {
                        CreateStatus::Default => {
                            self.entity.default.clone().unwrap_or_else(|| ANY.into())
                        }
                        CreateStatus::State(s) => s.clone(),
                        CreateStatus::Unknown => ANY.into(),
                    };
                    self.edge("[*]", &to);
                }
                Op::Read {
                    entity, row, bind, ..
                } if *entity == self.entity.name => {
                    self.rows.insert(bind.clone(), row.clone());
                }
                Op::Write {
                    entity,
                    row,
                    filter,
                    to,
                    ..
                } if *entity == self.entity.name => {
                    let mut from: BTreeSet<String> = self.allowed_by(filter);
                    for (bind, allowed) in &ctx.allowed {
                        if matches!(row, Row::Unique { .. }) && self.rows.get(bind) == Some(row) {
                            from = &from & allowed;
                        }
                    }
                    let from: Vec<String> = self
                        .states
                        .iter()
                        .filter(|s| from.contains(*s))
                        .cloned()
                        .collect();
                    for f in from {
                        match to {
                            Some(To::State(t)) if *t != f => self.edge(&f, t),
                            Some(To::State(_)) | None => {}
                            Some(To::Unknown) => self.edge(&f, ANY),
                        }
                    }
                }
                Op::Havoc { entity, .. } if *entity == self.entity.name => {
                    self.edge("[*]", ANY);
                    for s in self.states {
                        self.edge(s, ANY);
                    }
                }
                Op::If {
                    cond,
                    then,
                    otherwise,
                    ..
                } => {
                    self.block(then, &self.assume(&ctx, cond, true));
                    self.block(otherwise, &self.assume(&ctx, cond, false));
                    if ends_in_throw(then) {
                        ctx = self.assume(&ctx, cond, false);
                    } else if ends_in_throw(otherwise) {
                        ctx = self.assume(&ctx, cond, true);
                    }
                }
                Op::ForEach { body, .. }
                | Op::Transaction { body, .. }
                | Op::Block { body, .. } => self.block(body, &ctx),
                _ => {}
            }
        }
    }

    fn allowed_by(&self, filter: &Where) -> BTreeSet<String> {
        match filter {
            // The status a read saw: as far as the filter alone says, any;
            // the tests on that read narrow it (`assume`).
            Where::Any | Where::SameAs(_) => self.states.iter().cloned().collect(),
            Where::In(s) => s.iter().cloned().collect(),
            Where::NotIn(s) => self
                .states
                .iter()
                .filter(|x| !s.contains(x))
                .cloned()
                .collect(),
        }
    }

    fn assume(&self, ctx: &Ctx, cond: &Cond, truth: bool) -> Ctx {
        let mut ctx = ctx.clone();
        match (cond, truth) {
            (
                Cond::Status {
                    bind,
                    negated,
                    states,
                },
                truth,
            ) => {
                let holds = truth != *negated;
                let allowed: BTreeSet<String> = self
                    .states
                    .iter()
                    .filter(|s| states.contains(s) == holds)
                    .cloned()
                    .collect();
                let entry = ctx
                    .allowed
                    .entry(bind.clone())
                    .or_insert_with(|| self.states.iter().cloned().collect());
                *entry = &*entry & &allowed;
            }
            (Cond::Not(inner), truth) => ctx = self.assume(&ctx, inner, !truth),
            (Cond::And(items), true) | (Cond::Or(items), false) => {
                for item in items {
                    ctx = self.assume(&ctx, item, truth);
                }
            }
            _ => {}
        }
        ctx
    }
}

fn ends_in_throw(ops: &[Op]) -> bool {
    match ops.last() {
        Some(Op::Throw { .. }) => true,
        Some(Op::If {
            then, otherwise, ..
        }) => ends_in_throw(then) && ends_in_throw(otherwise),
        _ => false,
    }
}
