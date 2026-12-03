//! From a mapped trace to the observations `everystate conform` reads, for
//! one model and one row: the steps of the trace the model has a step for,
//! each with what it saw or left of that row.

use std::collections::{BTreeMap, BTreeSet};

use serde_json::{Map, Value, json};

use super::map::{Index, Mapping, Site, SiteKind, changes};
use super::trace::{Event, EventKind, Query};
use crate::adapter::{Database, prisma};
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
    /// Statements on one named row of the entity, in the model, that found
    /// or changed a row: each must be a step (or untold) of some row, or the
    /// trace touched a row it never identified.
    pub named: Vec<usize>,
}

/// The events of transactions that failed for a reason the model does not
/// show (a serialization failure, a deadlock, a unique violation), and of
/// statements that did: the run stopped before them.
pub fn failed(events: &[Event], database: &dyn Database) -> BTreeSet<usize> {
    let mut bad_tx = BTreeSet::new();
    // Transactions in which an error reached the database: a database that
    // aborts them on error rolls back their `COMMIT`.
    let mut aborted = BTreeSet::new();
    let mut out = BTreeSet::new();
    for (i, e) in events.iter().enumerate() {
        match &e.kind {
            EventKind::Query(q) => {
                if let Some(f) = q.error.as_ref().filter(|f| !f.modeled()) {
                    out.insert(i);
                    bad_tx.extend(q.tx);
                    if f.code.is_some() && database.error_aborts_transaction() {
                        aborted.extend(q.tx);
                    }
                }
            }
            EventKind::Rollback { tx, error: Some(f) } if !f.modeled() => {
                bad_tx.insert(*tx);
            }
            _ => {}
        }
    }
    // A transaction that committed after the code caught an error that
    // never reached the database (a validation error) is not left out: only
    // the failed query.
    for e in events {
        if let EventKind::Commit { tx } = &e.kind
            && !aborted.contains(tx)
        {
            bad_tx.remove(tx);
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

/// Every row of `entity` some non-failed query found, changed or named by id,
/// in order: a row an `updateMany` by id changed returns only a count.
pub fn rows(events: &[Event], entity: &str, failed: &BTreeSet<usize>) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for (i, e) in events.iter().enumerate() {
        if failed.contains(&i) {
            continue;
        }
        let EventKind::Query(q) = &e.kind else {
            continue;
        };
        if q.model.as_deref() != Some(entity) {
            continue;
        }
        if let Some(id) = q
            .args
            .get("where")
            .and_then(|w| w.get("id"))
            .and_then(scalar)
            && !out.contains(&id)
        {
            out.push(id);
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
    /// The database the trace ran on.
    pub database: &'a dyn Database,
    pub model: &'a Model,
    pub failed: &'a BTreeSet<usize>,
    /// The project root, for the stacks of transactions.
    pub root: &'a std::path::Path,
}

/// Field values the trace shows a row has after an event: `Some(None)` for
/// `null`, `None` for a value a write nobody can attribute may have changed
/// (`*` for every field, after raw SQL that writes).
type Fields = Vec<(String, Option<Option<String>>)>;

struct Fact {
    /// Event index when this fact becomes visible to its scope.
    at: usize,
    /// `Some(tx)` while uncommitted inside `tx` (visible only to `tx`);
    /// `None` once committed, or for autocommit queries and committed reads.
    only_tx: Option<u64>,
    /// Whether this fact came from a write (autocommit write, `Commit` flush,
    /// or uncommitted write in `tx`) rather than a read of committed state.
    from_write: bool,
    /// Whether `only_tx` held the row lock on `id` when this fact was recorded
    /// (so no concurrent committed write can modify `id` before `only_tx` ends).
    locked: bool,
    fields: Fields,
}

/// The tracked row: its id, and what the trace showed of its fields as it
/// went (a unique field such as a payment reference may be set later).
struct Tracked<'a> {
    id: &'a str,
    /// Per event, field values the trace shows the row had after it (`None`
    /// for `null`).
    facts: Vec<Fact>,
}

impl<'a> Tracked<'a> {
    fn new(
        events: &[Event],
        entity: &str,
        id: &'a str,
        ir: &Ir,
        database: &dyn Database,
        failed: &BTreeSet<usize>,
    ) -> Tracked<'a> {
        let mut facts = Vec::new();
        // Uncommitted facts per transaction, flushed at `Commit` and dropped
        // on `Rollback` (or if the transaction never settles).
        let mut tx_writes: BTreeMap<u64, Vec<Fields>> = BTreeMap::new();
        // Fields each open transaction may have modified on this row (`"*"`
        // for any field: raw SQL, nested writes, or deletes).
        let mut dirty_fields: BTreeMap<u64, BTreeSet<String>> = BTreeMap::new();
        // Transactions that ran a direct Prisma write on `id` (holding its row
        // lock until `Commit`/`Rollback`, so later reads of `id` in the same
        // transaction can safely be flushed at `Commit`).
        let mut locked_tx = BTreeSet::new();
        let is_tx_dirty = |dirty: &BTreeMap<u64, BTreeSet<String>>, t: u64| {
            dirty.get(&t).is_some_and(|s| !s.is_empty())
        };
        let is_field_dirty = |dirty: &BTreeMap<u64, BTreeSet<String>>, t: u64, k: &str| {
            dirty
                .get(&t)
                .is_some_and(|s| s.contains("*") || s.contains(k))
        };
        // What `data` sets, as far as a value says; a value it computes
        // (`{ increment }`) makes the field unknown.
        let known = |o: &Map<String, Value>| -> Fields {
            o.iter()
                .map(|(k, v)| {
                    let value = match v {
                        Value::Null => Some(None),
                        Value::Object(set) if set.len() == 1 && set.contains_key("set") => {
                            set.get("set").and_then(scalar).map(Some)
                        }
                        v => scalar(v).map(Some),
                    };
                    (k.clone(), value)
                })
                .collect()
        };
        let unknown =
            |o: &Map<String, Value>| -> Fields { o.keys().map(|k| (k.clone(), None)).collect() };
        let push_write = |facts: &mut Vec<Fact>,
                          tx_writes: &mut BTreeMap<u64, Vec<Fields>>,
                          dirty: &mut BTreeMap<u64, BTreeSet<String>>,
                          locked_tx: &BTreeSet<u64>,
                          e: usize,
                          tx: Option<u64>,
                          fs: Fields| {
            if let Some(t) = tx {
                let entry = dirty.entry(t).or_default();
                for (k, _) in &fs {
                    entry.insert(k.clone());
                }
                tx_writes.entry(t).or_default().push(fs.clone());
                facts.push(Fact {
                    at: e,
                    only_tx: Some(t),
                    from_write: true,
                    locked: locked_tx.contains(&t),
                    fields: fs,
                });
            } else {
                facts.push(Fact {
                    at: e,
                    only_tx: None,
                    from_write: true,
                    locked: false,
                    fields: fs,
                });
            }
        };
        let push_read = |facts: &mut Vec<Fact>,
                         tx_writes: &mut BTreeMap<u64, Vec<Fields>>,
                         dirty: &BTreeMap<u64, BTreeSet<String>>,
                         locked_tx: &BTreeSet<u64>,
                         e: usize,
                         tx: Option<u64>,
                         fs: Fields| {
            if let Some(t) = tx
                && is_tx_dirty(dirty, t)
            {
                let (dirty_part, clean_part): (Fields, Fields) = fs
                    .into_iter()
                    .partition(|(k, _)| is_field_dirty(dirty, t, k));
                if !clean_part.is_empty() {
                    facts.push(Fact {
                        at: e,
                        only_tx: None,
                        from_write: false,
                        locked: false,
                        fields: clean_part,
                    });
                }
                if !dirty_part.is_empty() {
                    if locked_tx.contains(&t) {
                        tx_writes.entry(t).or_default().push(dirty_part.clone());
                    }
                    facts.push(Fact {
                        at: e,
                        only_tx: Some(t),
                        from_write: false,
                        locked: locked_tx.contains(&t),
                        fields: dirty_part,
                    });
                }
            } else {
                facts.push(Fact {
                    at: e,
                    only_tx: None,
                    from_write: false,
                    locked: false,
                    fields: fs,
                });
            }
        };
        for (e, event) in events.iter().enumerate() {
            match &event.kind {
                EventKind::Commit { tx } => {
                    dirty_fields.remove(tx);
                    locked_tx.remove(tx);
                    if let Some(buffered) = tx_writes.remove(tx) {
                        for fields in buffered {
                            facts.push(Fact {
                                at: e,
                                only_tx: None,
                                from_write: true,
                                locked: false,
                                fields,
                            });
                        }
                    }
                    continue;
                }
                EventKind::Rollback { tx, .. } => {
                    dirty_fields.remove(tx);
                    locked_tx.remove(tx);
                    tx_writes.remove(tx);
                    continue;
                }
                EventKind::Query(_) => {}
            }
            let EventKind::Query(q) = &event.kind else {
                unreachable!()
            };
            if q.error.is_some() || failed.contains(&e) {
                continue;
            }
            if q.model.is_none() {
                // Raw SQL that writes may change any field of any row.
                if changes(q, ir, database) {
                    push_write(
                        &mut facts,
                        &mut tx_writes,
                        &mut dirty_fields,
                        &locked_tx,
                        e,
                        q.tx,
                        vec![("*".to_owned(), None)],
                    );
                }
                continue;
            }
            if q.model.as_deref() != Some(entity) {
                // A nested write on another model may change any field of any
                // row of `entity`.
                let has_nested = q.args.get("data").is_some_and(prisma::nested)
                    || (q.op == "upsert"
                        && (q.args.get("create").is_some_and(prisma::nested)
                            || q.args.get("update").is_some_and(prisma::nested)));
                if has_nested {
                    push_write(
                        &mut facts,
                        &mut tx_writes,
                        &mut dirty_fields,
                        &locked_tx,
                        e,
                        q.tx,
                        vec![("*".to_owned(), None)],
                    );
                }
                continue;
            }
            let is_read = prisma::is_read(&q.op);
            let is_create = matches!(q.op.as_str(), "create" | "createManyAndReturn");
            let is_update = prisma::is_update(&q.op);
            let rows: Vec<&Value> = match &q.result {
                Some(Value::Array(items)) => items.iter().collect(),
                Some(v) => vec![v],
                None => vec![],
            };
            let mut saw_id_in_result = false;
            for r in &rows {
                if id_of(r).as_deref() == Some(id)
                    && let Some(o) = r.as_object()
                {
                    saw_id_in_result = true;
                    if is_read {
                        push_read(
                            &mut facts,
                            &mut tx_writes,
                            &dirty_fields,
                            &locked_tx,
                            e,
                            q.tx,
                            known(o),
                        );
                    } else if let Some(t) = q.tx {
                        if is_create && !is_tx_dirty(&dirty_fields, t) {
                            // Primary-key uniqueness on `INSERT` proves `id`
                            // does not exist in the committed DB until `t`
                            // commits (so outside lookups cannot match it).
                            facts.push(Fact {
                                at: e,
                                only_tx: None,
                                from_write: false,
                                locked: false,
                                fields: vec![("*".to_owned(), Some(None))],
                            });
                        }
                        if is_update
                            && let Some(data) = q.args.get("data").and_then(Value::as_object)
                            && !q.args.get("data").is_some_and(prisma::nested)
                        {
                            // Fields of an existing row not in plain scalar
                            // `data` and not already dirtied by `t` still hold
                            // their committed values.
                            let (modified, unmodified): (Fields, Fields) =
                                known(o).into_iter().partition(|(k, _)| {
                                    data.contains_key(k) || is_field_dirty(&dirty_fields, t, k)
                                });
                            if !unmodified.is_empty() {
                                facts.push(Fact {
                                    at: e,
                                    only_tx: None,
                                    from_write: false,
                                    locked: false,
                                    fields: unmodified,
                                });
                            }
                            locked_tx.insert(t);
                            if !modified.is_empty() {
                                push_write(
                                    &mut facts,
                                    &mut tx_writes,
                                    &mut dirty_fields,
                                    &locked_tx,
                                    e,
                                    Some(t),
                                    modified,
                                );
                            }
                        } else {
                            locked_tx.insert(t);
                            push_write(
                                &mut facts,
                                &mut tx_writes,
                                &mut dirty_fields,
                                &locked_tx,
                                e,
                                Some(t),
                                known(o),
                            );
                        }
                    } else {
                        push_write(
                            &mut facts,
                            &mut tx_writes,
                            &mut dirty_fields,
                            &locked_tx,
                            e,
                            None,
                            known(o),
                        );
                    }
                }
            }
            // A write that changed a row says what it set: on this row when
            // its `where` or its result names it, on no row we can tell
            // otherwise, which makes those fields unknown on every row.
            let changed = match &q.result {
                Some(r) => count_of(r).map_or(!r.is_null(), |n| n > 0),
                None => false,
            };
            if !changed || is_read {
                continue;
            }
            let named = q
                .args
                .get("where")
                .and_then(|w| w.get("id"))
                .and_then(scalar)
                .or_else(|| q.result.as_ref().and_then(id_of));
            if let Some(data) = q.args.get("data").and_then(Value::as_object) {
                if q.args.get("data").is_some_and(prisma::nested)
                    && (!saw_id_in_result || named.as_deref() != Some(id))
                {
                    push_write(
                        &mut facts,
                        &mut tx_writes,
                        &mut dirty_fields,
                        &locked_tx,
                        e,
                        q.tx,
                        vec![("*".to_owned(), None)],
                    );
                }
                match named {
                    Some(n) if n == id => {
                        if let Some(t) = q.tx {
                            locked_tx.insert(t);
                        }
                        push_write(
                            &mut facts,
                            &mut tx_writes,
                            &mut dirty_fields,
                            &locked_tx,
                            e,
                            q.tx,
                            known(data),
                        );
                    }
                    Some(_) => {}
                    None => {
                        push_write(
                            &mut facts,
                            &mut tx_writes,
                            &mut dirty_fields,
                            &locked_tx,
                            e,
                            q.tx,
                            unknown(data),
                        );
                    }
                }
            } else if q.op == "upsert" {
                let has_nested = q.args.get("create").is_some_and(prisma::nested)
                    || q.args.get("update").is_some_and(prisma::nested);
                if has_nested && (!saw_id_in_result || named.as_deref() != Some(id)) {
                    push_write(
                        &mut facts,
                        &mut tx_writes,
                        &mut dirty_fields,
                        &locked_tx,
                        e,
                        q.tx,
                        vec![("*".to_owned(), None)],
                    );
                }
                let mut fields = Fields::new();
                for branch in ["create", "update"] {
                    if let Some(obj) = q.args.get(branch).and_then(Value::as_object) {
                        for k in obj.keys() {
                            if !fields.iter().any(|(f, _)| f == k) {
                                fields.push((k.clone(), None));
                            }
                        }
                    }
                }
                if !fields.is_empty() {
                    match named {
                        Some(n) if n == id => {
                            if let Some(t) = q.tx {
                                locked_tx.insert(t);
                            }
                            if !saw_id_in_result {
                                push_write(
                                    &mut facts,
                                    &mut tx_writes,
                                    &mut dirty_fields,
                                    &locked_tx,
                                    e,
                                    q.tx,
                                    fields,
                                );
                            }
                        }
                        Some(_) => {}
                        None => {
                            push_write(
                                &mut facts,
                                &mut tx_writes,
                                &mut dirty_fields,
                                &locked_tx,
                                e,
                                q.tx,
                                fields,
                            );
                        }
                    }
                }
            } else if !matches!(q.op.as_str(), "createMany" | "createManyAndReturn") {
                // `delete`, `deleteMany`, or another non-read op without a
                // plain `data` object: conservatively mark fields unknown and
                // dirty `q.tx` so a later `create` in the same tx cannot
                // assume `id` was absent from the committed DB.
                match named {
                    Some(n) if n == id => {
                        if let Some(t) = q.tx {
                            locked_tx.insert(t);
                        }
                        push_write(
                            &mut facts,
                            &mut tx_writes,
                            &mut dirty_fields,
                            &locked_tx,
                            e,
                            q.tx,
                            vec![("*".to_owned(), None)],
                        );
                    }
                    Some(_) => {}
                    None => {
                        push_write(
                            &mut facts,
                            &mut tx_writes,
                            &mut dirty_fields,
                            &locked_tx,
                            e,
                            q.tx,
                            vec![("*".to_owned(), None)],
                        );
                    }
                }
            }
        }
        Tracked { id, facts }
    }

    /// The value of `field` before event `e` as seen by transaction `tx`:
    /// `Some(None)` for `null` (or absent row), `None` when the trace never
    /// showed it or an unattributed write made it unknown.
    fn field(&self, field: &str, e: usize, tx: Option<u64>) -> Option<Option<String>> {
        if field == "id" {
            return Some(Some(self.id.to_owned()));
        }
        let latest = |only_tx: Option<u64>, writes_only: bool| {
            self.facts
                .iter()
                .rev()
                .filter(|f| f.at < e && f.only_tx == only_tx && (!writes_only || f.from_write))
                .find_map(|f| {
                    f.fields
                        .iter()
                        .find(|(k, _)| k == field || k == "*")
                        .map(|(_, v)| (f.at, f.locked, v.clone()))
                })
        };
        if let Some(t) = tx
            && let Some((own_at, own_locked, own_val)) = latest(Some(t), false)
        {
            // Under READ COMMITTED, when `t` does not hold the row lock on
            // `id`, a committed write newer than `t`'s own fact overrides it;
            // a concurrent committed read never overrides `t`'s own write, and
            // an unattributed commit never overrides a locked write by `t`.
            if !own_locked
                && let Some((gw_at, _, gw_val)) = latest(None, true)
                && gw_at > own_at
            {
                return gw_val;
            }
            return own_val;
        }
        latest(None, false).and_then(|(_, _, v)| v)
    }

    /// Whether the row query `e` names by `field` is this one: the row it
    /// returned, else the value its `where` gives the field.
    fn is(&self, q: &Query, e: usize, field: &str) -> Option<bool> {
        if let Some(id) = q.result.as_ref().and_then(id_of) {
            return Some(id == self.id);
        }
        let given = q
            .args
            .get("where")
            .and_then(|w| w.get(field))
            .and_then(scalar)?;
        Some(Some(given) == self.field(field, e, q.tx)?)
    }
}

pub fn project(cx: &Context<'_>, entity: &str, id: &str) -> Projection {
    let model = cx.model;
    let tracked = Tracked::new(cx.events, entity, id, cx.ir, cx.database, cx.failed);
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
        named: Vec::new(),
    };
    // Transactions whose code creates a row of the entity: the model pauses
    // at their commit on every path through them, whether the create ran
    // or not.
    let mut creating: BTreeMap<u64, (u64, usize)> = BTreeMap::new();
    for &(e, run, proc, _) in &queries {
        if cx.failed.contains(&e) {
            continue;
        }
        let EventKind::Query(q) = &cx.events[e].kind else {
            continue;
        };
        let (Some(tx), Some(stack)) = (q.tx, q.tx_site.as_ref()) else {
            continue;
        };
        if creating.contains_key(&tx) {
            continue;
        }
        let Some(p) = model
            .procs
            .iter()
            .find(|p| p.id == cx.ir.processes[proc].id)
        else {
            continue;
        };
        let frames = super::trace::frames(stack, cx.root);
        let creates = frames.iter().find_map(|f| {
            cx.index
                .transactions
                .iter()
                .find(|t| t.proc == proc && f.on(&t.at))
                .map(|t| t.creates.contains(entity))
        });
        let pauses = p
            .stmts
            .iter()
            .any(|s| matches!(s.kind, StmtKind::Commit { .. }));
        if creates == Some(true) && pauses {
            creating.insert(tx, (run, p.pid));
        }
    }
    let mut qi = 0;
    for (e, event) in cx.events.iter().enumerate() {
        if let EventKind::Commit { tx } = &event.kind {
            if let Some(&(run, pid)) = creating.get(tx) {
                {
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
        let EventKind::Query(q) = &event.kind else {
            unreachable!("mapped events are queries")
        };
        // A nested write files a `havoc` of the other entity at the same
        // place as the write itself: keep this entity's statements.
        let all = sites;
        let sites: Vec<usize> = sites
            .iter()
            .copied()
            .filter(|s| {
                cx.index.sites[*s]
                    .entity
                    .as_deref()
                    .is_none_or(|en| en == entity)
            })
            .collect();
        let Some(&first_site) = sites.first() else {
            // A write of another entity whose filter looks at a row of this
            // one (`queue: { status: ACTIVE }`): the model reads the row
            // there. The trace does not show what it saw, only that the look
            // happened, on this row when the query names it.
            let site = &cx.index.sites[all[0]];
            let key = site.key();
            let looks = model
                .procs
                .iter()
                .find(|p| p.id == cx.ir.processes[proc].id)
                .filter(|p| {
                    p.stmts
                        .iter()
                        .any(|s| s.key() == key && matches!(s.kind, StmtKind::Read { .. }))
                });
            if let Some(p) = looks
                && where_names(&q.args, id)
            {
                if !cx.failed.contains(&e) {
                    out.obs.push(Obs {
                        event: e,
                        run,
                        pid: p.pid,
                        k: 0,
                        site: Some(all[0]),
                        key: Some(key),
                        t: Some("read"),
                        o: None,
                        v: None,
                        n: None,
                    });
                }
                continue;
            }
            // Every statement there is of another entity: a write of this one
            // is one the IR does not have.
            if touches(q, model, entity, cx.ir, cx.database) {
                out.missing.push(NoStep {
                    event: e,
                    run,
                    site: all[0],
                });
            }
            continue;
        };
        let first: &Site = &cx.index.sites[first_site];
        let key = first.key();
        let pid_proc = model
            .procs
            .iter()
            .find(|p| p.id == cx.ir.processes[proc].id);
        let in_model = pid_proc.is_some_and(|p| p.stmts.iter().any(|s| s.key() == key));
        let Some(p) = pid_proc.filter(|_| in_model) else {
            if touches(q, model, entity, cx.ir, cx.database) {
                out.missing.push(NoStep {
                    event: e,
                    run,
                    site: first_site,
                });
            }
            continue;
        };
        if cx.failed.contains(&e) {
            continue;
        }
        let kinds: Vec<&SiteKind> = sites.iter().map(|s| &cx.index.sites[*s].kind).collect();
        let one_row = kinds.iter().any(|k| {
            matches!(
                k,
                SiteKind::Read {
                    row: Row::Unique { .. }
                } | SiteKind::Write {
                    row: Row::Unique { .. }
                } | SiteKind::LockRow {
                    row: Row::Unique { .. }
                }
            )
        }) && !kinds.contains(&&SiteKind::Create);
        if one_row && found_something(q) {
            out.named.push(e);
        }
        let Some(step) = step_of(q, e, &kinds, &tracked, status, model) else {
            continue;
        };
        let step = match step {
            Some(s) if !s.off_grid => s,
            _ => {
                out.untold.push(e);
                continue;
            }
        };
        let t = match kinds.as_slice() {
            [one] => Some(one.tag()),
            _ => None,
        };
        out.obs.push(Obs {
            event: e,
            run,
            pid: p.pid,
            k: 0,
            site: Some(first_site),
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
    /// A tracked number the trace shows is not a whole number of the
    /// model's units: the step cannot be told, never rounded.
    off_grid: bool,
}

/// What a statement saw or left of the row, as the model words it.
fn seen(
    row: &Value,
    status: bool,
    model: &Model,
) -> (Option<String>, Option<BTreeMap<String, i64>>, bool) {
    let v = if status {
        row.get("status").and_then(Value::as_str).map(str::to_owned)
    } else {
        Some(PRESENT.to_owned())
    };
    let mut off_grid = false;
    // A lease's time field holds a level no trace shows: not observed.
    let observed: Vec<&String> = model
        .nums
        .iter()
        .enumerate()
        .filter(|(i, _)| model.lease.as_ref().is_none_or(|l| l.field != *i))
        .map(|(_, f)| f)
        .collect();
    let n = if observed.is_empty() {
        None
    } else {
        observed
            .iter()
            .map(|f| {
                let v = row.get(f.as_str())?;
                // An enum field's value is its index, as in the model.
                if let Some(values) = model.enums.get(f.as_str()) {
                    let x = values.iter().position(|e| Some(e.as_str()) == v.as_str())? as i64;
                    return Some(((*f).clone(), x));
                }
                let units = match v {
                    // A nullable field holding null: no value observed.
                    Value::Null => return None,
                    Value::Number(x) => x.as_i64().and_then(|x| model.unit().int(x)),
                    // A decimal, written as text (`"10.5"`), or NaN.
                    Value::String(s) if s == "NaN" && model.decimal => {
                        Some(crate::check::model::NAN)
                    }
                    Value::String(s) => match crate::ir::parse_decimal(s) {
                        Some(crate::ir::Val::Int(x)) => model.unit().int(x),
                        Some(crate::ir::Val::Dec { dec }) => model.unit().dec(&dec),
                        _ => None,
                    },
                    _ => None,
                };
                if units.is_none() {
                    off_grid = true;
                }
                units.map(|x| ((*f).clone(), x))
            })
            .collect()
    };
    (v, n, off_grid)
}

fn hit(row: &Value, status: bool, model: &Model) -> Step {
    let (v, n, off_grid) = seen(row, status, model);
    Step {
        o: Some("hit"),
        v,
        n,
        off_grid,
    }
}

fn bare(o: Option<&'static str>) -> Step {
    Step {
        o,
        v: None,
        n: None,
        off_grid: false,
    }
}

/// The step a query is for the tracked row: `None` when it is not one,
/// `Some(None)` when the trace cannot tell which row it was on.
fn step_of(
    q: &Query,
    e: usize,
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
                // A read with no unique filter: the row it returned, which is
                // the tracked one or not (then the read leaves the run).
                return result
                    .filter(|r| mine(r))
                    .map(|r| Some(hit(r, status, model)));
            };
            match tracked.is(q, e, field) {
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
        } => match tracked.is(q, e, field) {
            Some(true) => Some(Some(match result {
                Some(r) if r.is_object() && r.get("count").is_none() => hit(r, status, model),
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
                            off_grid: false,
                        }
                    }
                    None => bare(None),
                },
                None => bare(Some("miss")),
            })),
            Some(false) => None,
            None => Some(None),
        },
        // An `update` that only locks its row (`data` changes nothing
        // tracked): locked when it found the row.
        SiteKind::LockRow {
            row: Row::Unique { field, .. },
        } if prisma::is_update(&q.op) => match tracked.is(q, e, field) {
            Some(true) => Some(Some(bare(Some(match result {
                Some(r) if r.is_object() && r.get("count").is_none() => "locked",
                Some(r) if count_of(r).is_some_and(|n| n > 0) => "locked",
                _ => "miss",
            })))),
            Some(false) => None,
            None => Some(None),
        },
        SiteKind::LockRow { .. } => {
            let rows = result.and_then(Value::as_array);
            let named = rows.is_some_and(|rs| rs.iter().any(mine))
                || values(&q.args).iter().any(|v| v == tracked.id);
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
            if !parts.iter().any(|p| matches!(p, KeyPart::Row { .. })) {
                return Some(Some(bare(Some("locked"))));
            }
            // A lock on this row's parent names it when a parameter is the
            // foreign key the trace last showed for this row.
            if let [KeyPart::Text(t), KeyPart::Row { .. }] = parts.as_slice()
                && let Some((_, fk)) = crate::ir::parse_parent_lock(t)
            {
                let Some(value) = tracked.field(fk, e, q.tx).flatten() else {
                    return Some(None);
                };
                return values(&q.args)
                    .contains(&value)
                    .then(|| Some(bare(Some("locked"))));
            }
            // The key names this row when a parameter is the key the parts
            // spell for it (concatenated in the code), or when each row part
            // is a parameter of its own (concatenated in SQL).
            let given = values(&q.args);
            let mut whole = String::new();
            let mut each = true;
            for part in parts {
                match part {
                    KeyPart::Text(t) => whole.push_str(t),
                    KeyPart::Row { field, .. } => {
                        let Some(value) = tracked.field(field, e, q.tx).flatten() else {
                            return Some(None);
                        };
                        each &= given.contains(&value);
                        whole.push_str(&value);
                    }
                }
            }
            (given.contains(&whole) || each).then(|| Some(bare(Some("locked"))))
        }
        SiteKind::Create | SiteKind::Havoc => unreachable!("handled above"),
    }
}

/// Whether a query found or changed some row.
fn found_something(q: &Query) -> bool {
    match &q.result {
        None | Some(Value::Null) => false,
        Some(Value::Array(items)) => !items.is_empty(),
        Some(r) => count_of(r).is_none_or(|n| n > 0),
    }
}

fn count_of(v: &Value) -> Option<u64> {
    v.as_u64()
        .or_else(|| v.get("count").and_then(Value::as_u64))
}

/// The parameters of a raw query, as text.
/// Whether a Prisma query's `where` gives `id` as the value of one of its
/// fields (a foreign key, plainly or as `equals`).
fn where_names(args: &Value, id: &str) -> bool {
    let Some(w) = args.get("where").and_then(Value::as_object) else {
        return false;
    };
    w.values().any(|v| {
        let v = v.get("equals").unwrap_or(v);
        v.as_str() == Some(id)
    })
}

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
fn touches(q: &Query, model: &Model, entity: &str, ir: &Ir, database: &dyn Database) -> bool {
    match q.model.as_deref() {
        None => changes(q, ir, database),
        Some(m) if m != entity => false,
        Some(_) => match q.op.as_str() {
            // A fenced lease's model has a step for every write of the row.
            op if prisma::is_update(op)
                && model
                    .lease
                    .as_ref()
                    .is_some_and(|l| l.kind == crate::ir::LeaseKind::Fenced) =>
            {
                true
            }
            op if prisma::is_update(op) => {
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
            op => changes(q, ir, database) && !op.starts_with("find"),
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
        .filter(|v| *v != crate::check::model::NAN)
        .collect();
    Some((*all.iter().min()?, *all.iter().max()?))
}
