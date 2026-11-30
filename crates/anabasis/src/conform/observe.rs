//! From a mapped trace to the observations `everystate conform` reads, for
//! one model and one row: the steps of the trace the model has a step for,
//! each with what it saw or left of that row.

use std::collections::{BTreeMap, BTreeSet};

use serde_json::{Map, Value, json};

use super::map::{Index, Mapping, Site, SiteKind, changes};
use super::trace::{Event, EventKind, Query};
use crate::check::model::{Model, PRESENT, StmtKind};
use crate::ir::{Ir, Key, KeyPart, Row};

/// One step of the trace, as the model must take it.
#[derive(Debug, Clone)]
pub struct Obs {
    /// Index of the event in the trace.
    pub event: usize,
    pub run: u64,
    /// The process in the model (`p`).
    pub pid: usize,
    /// The instance (`k`), assigned by [`assign_instances`].
    pub k: u32,
    /// The statement (`s`); `None` for a commit.
    pub site: Option<usize>,
    pub key: Option<String>,
    pub t: Option<&'static str>,
    pub o: Option<&'static str>,
    pub v: Option<String>,
    pub n: Option<BTreeMap<String, i64>>,
}

impl Obs {
    /// The line of the observations file, `everystate conform`'s input.
    pub fn json(&self) -> Value {
        let mut step = Map::new();
        step.insert("p".into(), json!(self.pid));
        step.insert("k".into(), json!(self.k));
        if let Some(s) = &self.key {
            step.insert("s".into(), json!(s));
        }
        if let Some(t) = self.t {
            step.insert("t".into(), json!(t));
        }
        if let Some(o) = self.o {
            step.insert("o".into(), json!(o));
        }
        if let Some(v) = &self.v {
            step.insert("v".into(), json!(v));
        }
        if let Some(n) = &self.n {
            step.insert("n".into(), json!(n));
        }
        step.insert("...".into(), json!(0));
        json!({ "event": self.event, "state": { "step": step } })
    }
}

/// A statement of the trace that changed what the model tracks, for which
/// the model has no step.
#[derive(Debug, Clone)]
pub struct NoStep {
    pub event: usize,
    pub run: u64,
    pub site: usize,
}

pub struct Projection {
    pub obs: Vec<Obs>,
    pub missing: Vec<NoStep>,
    /// Statements whose row could not be told, left out.
    pub untold: Vec<usize>,
}

/// The events of transactions that failed for a reason the model does not
/// show (a serialization failure, a deadlock, a unique violation), and of
/// statements that did: the run stopped before them.
pub fn failed(events: &[Event]) -> BTreeSet<usize> {
    let mut bad_tx = BTreeSet::new();
    let mut out = BTreeSet::new();
    for (i, e) in events.iter().enumerate() {
        match &e.kind {
            EventKind::Query(q) => {
                if q.error.as_ref().is_some_and(|f| !f.modeled()) {
                    out.insert(i);
                    bad_tx.extend(q.tx);
                }
            }
            EventKind::Rollback { tx, error: Some(f) } if !f.modeled() => {
                bad_tx.insert(*tx);
            }
            _ => {}
        }
    }
    for (i, e) in events.iter().enumerate() {
        if let EventKind::Query(q) = &e.kind
            && q.tx.is_some_and(|t| bad_tx.contains(&t))
        {
            out.insert(i);
        }
    }
    out
}

/// Every row of `entity` some query found or changed, by id, in order.
pub fn rows(events: &[Event], entity: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for e in events {
        let EventKind::Query(q) = &e.kind else {
            continue;
        };
        if q.model.as_deref() != Some(entity) {
            continue;
        }
        let mut add = |v: &Value| {
            if let Some(id) = id_of(v)
                && !out.contains(&id)
            {
                out.push(id);
            }
        };
        match &q.result {
            Some(Value::Array(items)) => items.iter().for_each(&mut add),
            Some(v) => add(v),
            None => {}
        }
    }
    out
}

fn id_of(v: &Value) -> Option<String> {
    scalar(v.get("id")?)
}

fn scalar(v: &Value) -> Option<String> {
    match v {
        Value::String(s) => Some(s.clone()),
        Value::Number(n) => Some(n.to_string()),
        Value::Object(o) => o.get("equals").and_then(scalar),
        _ => None,
    }
}

/// What the projection of one row needs.
pub struct Context<'a> {
    pub events: &'a [Event],
    pub mapping: &'a Mapping,
    pub index: &'a Index,
    pub ir: &'a Ir,
    pub model: &'a Model,
    pub failed: &'a BTreeSet<usize>,
}

/// The tracked row: its id and the last whole row the trace showed.
struct Tracked<'a> {
    id: &'a str,
    row: Option<&'a Value>,
}

impl Tracked<'_> {
    fn field(&self, field: &str) -> Option<String> {
        if field == "id" {
            return Some(self.id.to_owned());
        }
        self.row.and_then(|r| r.get(field)).and_then(scalar)
    }

    /// Whether the row a statement names by `field` is this one: the row it
    /// returned, else the value its `where` gives the field.
    fn is(&self, q: &Query, field: &str) -> Option<bool> {
        if let Some(id) = q.result.as_ref().and_then(id_of) {
            return Some(id == self.id);
        }
        let given = q
            .args
            .get("where")
            .and_then(|w| w.get(field))
            .and_then(scalar)?;
        Some(Some(given) == self.field(field))
    }
}

pub fn project(cx: &Context<'_>, entity: &str, id: &str) -> Projection {
    let model = cx.model;
    let row = cx
        .events
        .iter()
        .filter_map(|e| match &e.kind {
            EventKind::Query(q) if q.model.as_deref() == Some(entity) => q.result.as_ref(),
            _ => None,
        })
        .flat_map(|r| match r {
            Value::Array(items) => items.iter().collect::<Vec<_>>(),
            v => vec![v],
        })
        .filter(|v| id_of(v).as_deref() == Some(id))
        .max_by_key(|v| v.as_object().map_or(0, Map::len));
    let tracked = Tracked { id, row };
    let status = model
        .promise
        .as_ref()
        .is_none_or(|p| p.status_field.is_some());
    let mut queries: Vec<(usize, u64, usize, &[usize])> = Vec::new();
    for run in &cx.mapping.runs {
        for m in &run.queries {
            queries.push((m.event, run.id, run.proc, &m.sites));
        }
    }
    queries.sort_by_key(|q| q.0);
    let mut out = Projection {
        obs: Vec::new(),
        missing: Vec::new(),
        untold: Vec::new(),
    };
    // Transactions that ran a create of the entity: the model pauses at
    // their commit.
    let mut creating: BTreeMap<u64, (u64, usize)> = BTreeMap::new();
    let mut qi = 0;
    for (e, event) in cx.events.iter().enumerate() {
        if let EventKind::Commit { tx } = &event.kind {
            if let Some((run, pid)) = creating.remove(tx) {
                let has_commit = model.procs.iter().find(|p| p.pid == pid).is_some_and(|p| {
                    p.stmts
                        .iter()
                        .any(|s| matches!(s.kind, StmtKind::Commit { .. }))
                });
                if has_commit {
                    out.obs.push(Obs {
                        event: e,
                        run,
                        pid,
                        k: 0,
                        site: None,
                        key: None,
                        t: Some("commit"),
                        o: Some("hit"),
                        v: None,
                        n: None,
                    });
                }
            }
            continue;
        }
        let Some(&(qe, run, proc, sites)) = queries.get(qi) else {
            continue;
        };
        if qe != e {
            continue;
        }
        qi += 1;
        if cx.failed.contains(&e) {
            continue;
        }
        let EventKind::Query(q) = &event.kind else {
            unreachable!("mapped events are queries")
        };
        let first: &Site = &cx.index.sites[sites[0]];
        if first.entity.as_deref().is_some_and(|en| en != entity) {
            continue;
        }
        let key = first.key();
        let pid_proc = model
            .procs
            .iter()
            .find(|p| p.id == cx.ir.processes[proc].id);
        let in_model = pid_proc.is_some_and(|p| p.stmts.iter().any(|s| s.key() == key));
        let Some(p) = pid_proc.filter(|_| in_model) else {
            if touches(q, model, entity, cx.ir) {
                out.missing.push(NoStep {
                    event: e,
                    run,
                    site: sites[0],
                });
            }
            continue;
        };
        let kinds: Vec<&SiteKind> = sites.iter().map(|s| &cx.index.sites[*s].kind).collect();
        let Some(step) = step_of(q, &kinds, &tracked, status, model) else {
            continue;
        };
        let step = match step {
            Some(s) => s,
            None => {
                out.untold.push(e);
                continue;
            }
        };
        if kinds.iter().any(|k| **k == SiteKind::Create)
            && let Some(tx) = q.tx
        {
            creating.insert(tx, (run, p.pid));
        }
        let t = match kinds.as_slice() {
            [one] => Some(one.tag()),
            _ => None,
        };
        out.obs.push(Obs {
            event: e,
            run,
            pid: p.pid,
            k: 0,
            site: Some(sites[0]),
            key: Some(key),
            t,
            o: step.o,
            v: step.v,
            n: step.n,
        });
    }
    out
}

struct Step {
    o: Option<&'static str>,
    v: Option<String>,
    n: Option<BTreeMap<String, i64>>,
}

/// What a statement saw or left of the row, as the model words it.
fn seen(
    row: &Value,
    status: bool,
    model: &Model,
) -> (Option<String>, Option<BTreeMap<String, i64>>) {
    let v = if status {
        row.get("status").and_then(Value::as_str).map(str::to_owned)
    } else {
        Some(PRESENT.to_owned())
    };
    let n = if model.nums.is_empty() {
        None
    } else {
        model
            .nums
            .iter()
            .map(|f| row.get(f).and_then(Value::as_i64).map(|x| (f.clone(), x)))
            .collect()
    };
    (v, n)
}

fn hit(row: &Value, status: bool, model: &Model) -> Step {
    let (v, n) = seen(row, status, model);
    Step {
        o: Some("hit"),
        v,
        n,
    }
}

fn bare(o: Option<&'static str>) -> Step {
    Step {
        o,
        v: None,
        n: None,
    }
}

/// The step a query is for the tracked row: `None` when it is not one,
/// `Some(None)` when the trace cannot tell which row it was on.
fn step_of(
    q: &Query,
    kinds: &[&SiteKind],
    tracked: &Tracked<'_>,
    status: bool,
    model: &Model,
) -> Option<Option<Step>> {
    let result = q.result.as_ref();
    let mine = |v: &Value| id_of(v).as_deref() == Some(tracked.id);
    if kinds.contains(&&SiteKind::Havoc) {
        return Some(Some(bare(Some("changed"))));
    }
    if kinds.contains(&&SiteKind::Create) {
        // A create (or an upsert) makes the tracked row or another one.
        return Some(Some(match result {
            Some(r) if mine(r) => hit(r, status, model),
            _ => bare(Some("miss")),
        }));
    }
    match kinds[0] {
        SiteKind::ReadMany => Some(Some(
            match result
                .and_then(Value::as_array)
                .and_then(|rs| rs.iter().find(|r| mine(r)))
            {
                Some(r) => {
                    let mut s = hit(r, status, model);
                    // A list that selected only some fields says nothing
                    // about the others.
                    if status && r.get("status").is_none() {
                        s.v = None;
                    }
                    s
                }
                None => bare(Some("miss")),
            },
        )),
        SiteKind::Read { row } => {
            let Row::Unique { field, .. } = row else {
                return Some(None);
            };
            match tracked.is(q, field) {
                Some(true) => Some(Some(match result {
                    Some(r) if r.is_object() => hit(r, status, model),
                    _ => bare(Some("miss")),
                })),
                Some(false) => None,
                None => Some(None),
            }
        }
        SiteKind::Write { row: Row::All } => {
            let count = result.and_then(count_of);
            Some(Some(bare(if count == Some(0) {
                Some("miss")
            } else {
                None
            })))
        }
        SiteKind::Write {
            row: Row::Unique { field, .. },
        } => match tracked.is(q, field) {
            Some(true) => Some(Some(match result {
                Some(r) if r.get("id").is_some() => hit(r, status, model),
                Some(r) => match count_of(r) {
                    Some(0) => bare(Some("miss")),
                    Some(_) => {
                        let to = q.args.get("data").and_then(|d| d.get("status"));
                        let v = to
                            .and_then(Value::as_str)
                            .filter(|_| status)
                            .map(str::to_owned);
                        Step {
                            o: Some("hit"),
                            v,
                            n: None,
                        }
                    }
                    None => bare(None),
                },
                None => bare(Some("miss")),
            })),
            Some(false) => None,
            None => Some(None),
        },
        SiteKind::LockRow { .. } => {
            let rows = result.and_then(Value::as_array);
            let named = rows.is_some_and(|rs| rs.iter().any(mine))
                || values(&q.args).iter().any(|v| v.contains(tracked.id));
            if !named {
                return None;
            }
            Some(Some(bare(Some(if rows.is_some_and(|r| !r.is_empty()) {
                "locked"
            } else {
                "miss"
            }))))
        }
        SiteKind::LockKey { key } => {
            let Key::Known { parts, .. } = key else {
                return None;
            };
            let given = values(&q.args);
            for part in parts {
                if let KeyPart::Row { field, .. } = part {
                    let Some(value) = tracked.field(field) else {
                        return Some(None);
                    };
                    if !given.iter().any(|g| g.contains(&value)) {
                        return None;
                    }
                }
            }
            Some(Some(bare(Some("locked"))))
        }
        SiteKind::Create | SiteKind::Havoc => unreachable!("handled above"),
    }
}

fn count_of(v: &Value) -> Option<u64> {
    v.as_u64()
        .or_else(|| v.get("count").and_then(Value::as_u64))
}

/// The parameters of a raw query, as text.
fn values(args: &Value) -> Vec<String> {
    let list = match args {
        Value::Object(o) => o.get("values").and_then(Value::as_array).cloned(),
        Value::Array(items) => Some(items.iter().skip(1).cloned().collect()),
        _ => None,
    };
    list.unwrap_or_default()
        .iter()
        .map(|v| match v {
            Value::String(s) => s.clone(),
            other => other.to_string(),
        })
        .collect()
}

/// Whether a query changed something the model tracks on `entity`.
fn touches(q: &Query, model: &Model, entity: &str, ir: &Ir) -> bool {
    match q.model.as_deref() {
        None => changes(q, ir),
        Some(m) if m != entity => false,
        Some(_) => match q.op.as_str() {
            "update" | "updateMany" | "updateManyAndReturn" => {
                let status = model
                    .promise
                    .as_ref()
                    .is_none_or(|p| p.status_field.is_some());
                q.args
                    .get("data")
                    .and_then(Value::as_object)
                    .is_none_or(|d| {
                        d.keys()
                            .any(|k| (status && k == "status") || model.nums.contains(k))
                    })
            }
            op => changes(q, ir) && !op.starts_with("find"),
        },
    }
}

/// Gives each run of each process an instance, the lowest one free from its
/// first step to its last; returns the most any process needed at once.
pub fn assign_instances(obs: &mut [Obs]) -> u32 {
    let mut span: BTreeMap<u64, (usize, usize)> = BTreeMap::new();
    for (i, o) in obs.iter().enumerate() {
        span.entry(o.run).and_modify(|s| s.1 = i).or_insert((i, i));
    }
    let pid_of: BTreeMap<u64, usize> = obs.iter().map(|o| (o.run, o.pid)).collect();
    let mut order: Vec<(u64, (usize, usize))> = span.into_iter().collect();
    order.sort_by_key(|(_, s)| s.0);
    // Per process, the last step of the run each instance holds.
    let mut busy: BTreeMap<usize, Vec<usize>> = BTreeMap::new();
    let mut k_of = BTreeMap::new();
    let mut most = 1;
    for (run, (first, last)) in order {
        let slots = busy.entry(pid_of[&run]).or_default();
        let k = match slots.iter().position(|end| *end < first) {
            Some(i) => {
                slots[i] = last;
                i
            }
            None => {
                slots.push(last);
                slots.len() - 1
            }
        };
        most = most.max(slots.len() as u32);
        k_of.insert(run, k as u32 + 1);
    }
    for o in obs {
        o.k = k_of[&o.run];
    }
    most
}

/// The smallest and largest value the observations hold.
pub fn value_span(obs: &[Obs]) -> Option<(i64, i64)> {
    let all: Vec<i64> = obs
        .iter()
        .filter_map(|o| o.n.as_ref())
        .flat_map(|n| n.values().copied())
        .collect();
    Some((*all.iter().min()?, *all.iter().max()?))
}
