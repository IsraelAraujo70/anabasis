//! The declared scope (`[scope]` in `anabasis.toml`): which entry points a
//! check is about. A real backend has hundreds; a promise is often meant
//! for a few of them (a worker, a webhook) under the assumption that the
//! rest (an admin override, a data fix) is reviewed some other way.
//!
//! The IR keeps every process: the scope is an assumption of the check, not
//! a fact about the code. It is applied to the processes before slicing,
//! and each slice keeps the processes the scope left out that its model
//! would otherwise have kept, so the report names them (`docs/model.md`,
//! "Declared scope").

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::sync::Arc;

use serde::Deserialize;

use crate::ir::{
    Cond, CreateStatus, Entity, Ir, Isolation, Key, KeyPart, Lock, OnConflict, OnNoMatch, Op,
    Process, Row, Rule, To, Trigger, Update, Val, Where,
};

/// `include` and `exclude`, each a list of patterns. An entry point is in
/// scope when some `include` pattern matches it (or `include` is empty)
/// and no `exclude` pattern does. Both empty: every entry point, the same
/// check as with no scope at all.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Scope {
    #[serde(default)]
    pub include: Vec<Pattern>,
    #[serde(default)]
    pub exclude: Vec<Pattern>,
}

/// One pattern, a table of one key. `*` in its text matches any run of
/// characters.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Pattern {
    /// `{ class = "AdminController" }`: every method of the class.
    Class(String),
    /// `{ method = "OrdersController.ship" }`: the process id.
    Method(String),
    /// `{ route = "POST /webhooks/*" }`: a request's method and path, or
    /// its path alone when the pattern has no space (`"/admin/*"`).
    Route(String),
    /// `{ trigger = "cron" }`: every entry point of one kind.
    Trigger(TriggerKind),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TriggerKind {
    Http,
    Message,
    Cron,
    /// Found by generic mode.
    Exported,
}

impl fmt::Display for Pattern {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Pattern::Class(p) => write!(f, "{{ class = \"{p}\" }}"),
            Pattern::Method(p) => write!(f, "{{ method = \"{p}\" }}"),
            Pattern::Route(p) => write!(f, "{{ route = \"{p}\" }}"),
            Pattern::Trigger(k) => write!(
                f,
                "{{ trigger = \"{}\" }}",
                match k {
                    TriggerKind::Http => "http",
                    TriggerKind::Message => "message",
                    TriggerKind::Cron => "cron",
                    TriggerKind::Exported => "exported",
                }
            ),
        }
    }
}

impl Pattern {
    fn matches(&self, p: &Process) -> bool {
        match self {
            Pattern::Class(pat) => {
                let class = p.id.rsplit_once('.').map_or(p.id.as_str(), |(c, _)| c);
                glob(pat, class)
            }
            Pattern::Method(pat) => glob(pat, &p.id),
            Pattern::Route(pat) => match &p.trigger {
                Trigger::Http { route } if pat.contains(' ') => glob(pat, route),
                Trigger::Http { route } => glob(
                    pat,
                    route
                        .split_once(' ')
                        .map_or(route.as_str(), |(_, path)| path),
                ),
                _ => false,
            },
            Pattern::Trigger(kind) => matches!(
                (kind, &p.trigger),
                (TriggerKind::Http, Trigger::Http { .. })
                    | (TriggerKind::Message, Trigger::Message { .. })
                    | (TriggerKind::Cron, Trigger::Cron { .. })
                    | (TriggerKind::Exported, Trigger::Exported)
            ),
        }
    }
}

impl Scope {
    /// No pattern: every entry point is in scope.
    pub fn is_empty(&self) -> bool {
        self.include.is_empty() && self.exclude.is_empty()
    }

    /// Whether the check is about `p`.
    pub fn admits(&self, p: &Process) -> bool {
        (self.include.is_empty() || self.include.iter().any(|pat| pat.matches(p)))
            && !self.exclude.iter().any(|pat| pat.matches(p))
    }

    /// Every pattern matches some entry point of `ir`: a pattern that
    /// matches none is a typo, and an `include` typo would leave nothing
    /// in scope, so every promise would hold on nothing.
    pub fn validate(&self, ir: &Ir) -> Result<(), String> {
        self.validate_labeled(ir, "[scope]")
    }

    /// Like [`Self::validate`], naming `label` (e.g. `"[scope]"` or
    /// `"[entities.Order] scope"`) in any error message.
    pub fn validate_labeled(&self, ir: &Ir, label: &str) -> Result<(), String> {
        if self.is_empty() {
            return Ok(());
        }
        let lists = [("include", &self.include), ("exclude", &self.exclude)];
        for (list, patterns) in lists {
            for pat in patterns {
                if !ir.processes.iter().any(|p| pat.matches(p)) {
                    return Err(format!(
                        "anabasis.toml: {label} {list} {pat} matches no entry point"
                    ));
                }
            }
        }
        if !ir.processes.iter().any(|p| self.admits(p)) {
            return Err(format!(
                "anabasis.toml: {label} leaves no entry point in scope: every promise would hold on nothing"
            ));
        }
        // A consumer an outbox feeds runs only for the messages the code
        // wrote: leaving out an entry point that creates, writes or may
        // change its outbox rows could leave the consumer with no message,
        // and its promises would hold on no run of it. So it keeps every
        // one.
        for p in ir.processes.iter().filter(|p| self.admits(p)) {
            let Some(d) = &p.delivery else { continue };
            if let Some(q) = ir
                .processes
                .iter()
                .find(|q| !self.admits(q) && modifies(&q.body, &d.entity))
            {
                return Err(format!(
                    "anabasis.toml: {label} keeps {}, which runs only for the {} rows other entry points write, and leaves out {}, which writes them: the consumer could never run; keep {} in scope, or leave {} out too",
                    p.id, d.entity, q.id, q.id, p.id
                ));
            }
        }
        Ok(())
    }

    /// `ir`'s entities and admitted processes wrapped in [`Arc`], so every
    /// slice built under this scope shares the admitted processes instead of
    /// cloning them whole. When an excluded entry point writes an entity, each
    /// of its `set_later` fields stays only if no excluded entry point can set
    /// it and some admitted write sets it along a reachable path that needs no
    /// `set_later` field of the entity (#107). Any other field is dropped: a
    /// lookup by it may find a row at any time, which only adds behaviours.
    /// Only the processes in scope are copied: on a large project the
    /// others are most of the IR.
    pub(crate) fn apply_shared(&self, ir: &Ir) -> (Vec<Entity>, Vec<Arc<Process>>) {
        let mut entities = ir.entities.clone();
        for e in &mut entities {
            e.set_later = self.kept_set_later(ir, e);
        }
        let processes = ir
            .processes
            .iter()
            .filter(|p| self.admits(p))
            .map(|p| Arc::new(p.clone()))
            .collect();
        (entities, processes)
    }

    /// The `set_later` fields of `entity` that this scope drops, in schema
    /// order.
    pub(crate) fn dropped_set_later(&self, ir: &Ir, entity: &Entity) -> Vec<String> {
        if entity.set_later.is_empty() {
            return Vec::new();
        }
        let kept = self.kept_set_later(ir, entity);
        entity
            .set_later
            .iter()
            .filter(|f| !kept.contains(f))
            .cloned()
            .collect()
    }

    /// The `set_later` fields of `entity` kept under this scope.
    ///
    /// When no excluded entry point writes `entity`, every `set_later` field
    /// stays (the same as an unscoped check). Otherwise a field `f` stays only
    /// when:
    /// 1. no excluded entry point can set `f` (no excluded `write` with `f`
    ///    in `sets`, and no excluded `havoc` on `entity` whose `fields` is
    ///    absent or contains `f`), and
    /// 2. some admitted entry point (not gated by an outbox `delivery` or a
    ///    provider `callback`) has a `write` on `entity` with `f` in `sets`
    ///    that is proven reachable within the in-scope status graph without
    ///    depending on any `set_later` field of `entity`, any tracked numeric
    ///    `match` filter, any `related` filter, or any unverified guard.
    fn kept_set_later(&self, ir: &Ir, entity: &Entity) -> Vec<String> {
        if entity.set_later.is_empty() || !self.leaves_out_a_writer_of(ir, &entity.name) {
            return entity.set_later.clone();
        }
        let admitted: Vec<&Process> = ir.processes.iter().filter(|p| self.admits(p)).collect();
        let grounded = grounded_set_later(ir, entity, &admitted);
        entity
            .set_later
            .iter()
            .filter(|f| {
                grounded.contains(f.as_str())
                    && !ir
                        .processes
                        .iter()
                        .any(|p| !self.admits(p) && may_set_field(&p.body, &entity.name, f))
            })
            .cloned()
            .collect()
    }

    /// Whether a process out of scope creates, writes or may change rows of
    /// `entity`.
    fn leaves_out_a_writer_of(&self, ir: &Ir, entity: &str) -> bool {
        ir.processes
            .iter()
            .any(|p| !self.admits(p) && modifies(&p.body, entity))
    }
}

/// Validates the global `[scope]` and every per-entity `[entities.<Name>] scope`
/// against `ir` (#230).
pub fn validate_scopes(
    ir: &Ir,
    default: &Scope,
    entity_scopes: &BTreeMap<String, Scope>,
) -> Result<(), String> {
    default.validate_labeled(ir, "[scope]")?;
    for (entity, scope) in entity_scopes {
        scope.validate_labeled(ir, &format!("[entities.{entity}] scope"))?;
    }
    Ok(())
}

/// Synthetic state name used when an entity has no status enum (`status: None`).
const PRESENT_STATE: &str = "";

/// Whether some statement in `ops` creates, writes or may change rows of
/// `entity`.
fn modifies(ops: &[Op], entity: &str) -> bool {
    ops.iter().any(|op| match op {
        Op::Create { entity: e, .. }
        | Op::Write { entity: e, .. }
        | Op::Havoc { entity: e, .. } => e == entity,
        Op::Transaction { body, .. } | Op::ForEach { body, .. } | Op::Block { body, .. } => {
            modifies(body, entity)
        }
        Op::If {
            then, otherwise, ..
        } => modifies(then, entity) || modifies(otherwise, entity),
        _ => false,
    })
}

/// Whether some statement in `ops` creates or havocs `entity` (making
/// `starts_absent` true in `compile.rs`).
fn creates_or_havocs(ops: &[Op], entity: &str) -> bool {
    ops.iter().any(|op| match op {
        Op::Create { entity: e, .. } | Op::Havoc { entity: e, .. } => e == entity,
        Op::Transaction { body, .. } | Op::ForEach { body, .. } | Op::Block { body, .. } => {
            creates_or_havocs(body, entity)
        }
        Op::If {
            then, otherwise, ..
        } => creates_or_havocs(then, entity) || creates_or_havocs(otherwise, entity),
        _ => false,
    })
}

/// Whether some statement in `ops` may give `field` of `entity` a value: a
/// `write` naming `field` in `sets`, or a `havoc` of `entity` whose `fields`
/// is absent (may touch anything) or contains `field`.
fn may_set_field(ops: &[Op], entity: &str, field: &str) -> bool {
    ops.iter().any(|op| match op {
        Op::Write {
            entity: e, sets, ..
        } => e == entity && sets.iter().any(|f| f == field),
        Op::Havoc {
            entity: e, fields, ..
        } => {
            e == entity
                && fields
                    .as_ref()
                    .is_none_or(|fs| fs.iter().any(|f| f == field))
        }
        Op::Transaction { body, .. } | Op::ForEach { body, .. } | Op::Block { body, .. } => {
            may_set_field(body, entity, field)
        }
        Op::If {
            then, otherwise, ..
        } => may_set_field(then, entity, field) || may_set_field(otherwise, entity, field),
        _ => false,
    })
}

/// What a bind is proven to hold along the current clean path.
#[derive(Debug, Clone, PartialEq, Eq)]
enum BindState {
    /// A clean `read` or `write` of `entity` (no `set_later`, no `matches`,
    /// no `related`). `hit_states` is the subset of `reachable_states` it is
    /// proven able to hold on a hit (or `{PRESENT_STATE}` when `entity` has no
    /// status enum). `same_as_fresh` is cleared after any status-changing write
    /// to `entity` on the same path.
    EntityRow {
        hit_states: BTreeSet<String>,
        can_hit: bool,
        can_miss: bool,
        same_as_fresh: bool,
    },
    /// A clean `read_many` of `entity` whose filter matches `reachable_states`
    /// and has empty `matches`.
    EntityList,
    /// A clean `read_many` of another entity with a satisfiable filter and
    /// empty `matches`.
    OtherList,
    /// The iteration variable of a runnable `for_each`.
    LoopElem,
    /// A clean non-`entity` bind (not trusted in `Cond::Status`/`Matched`).
    Other,
}

type PathBinds = BTreeMap<String, BindState>;

/// Returns every `set_later` field of `entity` that some admitted process can
/// set along a zero-`set_later`-dependency path within the in-scope reachable
/// status graph of `entity`.
fn grounded_set_later<'a>(
    ir: &'a Ir,
    entity: &Entity,
    admitted: &[&'a Process],
) -> BTreeSet<&'a str> {
    let set_later: BTreeSet<&str> = entity.set_later.iter().map(String::as_str).collect();
    let all_states = entity_all_states(entity);
    let starts_absent = admitted
        .iter()
        .any(|p| creates_or_havocs(&p.body, &entity.name));

    // Parent entities read by any user promise on `entity` that themselves
    // start absent: `Create(entity)` requires every such parent to exist first.
    let absent_parents: BTreeSet<String> = ir
        .promises
        .iter()
        .filter(|p| p.entity == entity.name)
        .filter_map(|p| match &p.rule {
            Rule::Holds(holds) => holds.vias().into_iter().next(),
            _ => None,
        })
        .filter_map(|fk| entity.relations.iter().find(|r| r.field == fk))
        .map(|rel| rel.entity.clone())
        .filter(|parent| admitted.iter().any(|p| creates_or_havocs(&p.body, parent)))
        .collect();

    // Precompute per-process bind sets once.
    let proc_info: Vec<(&Process, BTreeSet<String>, BTreeSet<String>)> = admitted
        .iter()
        .filter(|p| p.delivery.is_none() && p.callback.is_none())
        .map(|p| {
            let mut all_binds = BTreeSet::new();
            collect_all_binds(&p.body, &mut all_binds);
            let tainted = tainted_binds_of(&p.body, &entity.name, &set_later);
            (*p, all_binds, tainted)
        })
        .collect();

    let mut reachable_states: BTreeSet<String> = if starts_absent {
        BTreeSet::new()
    } else {
        all_states.clone()
    };
    let mut created_parents: BTreeSet<String> = BTreeSet::new();
    let mut grounded: BTreeSet<&'a str> = BTreeSet::new();

    loop {
        let prev_states = reachable_states.len();
        let prev_parents = created_parents.len();
        let prev_grounded = grounded.len();
        let parents_ready = absent_parents.iter().all(|p| created_parents.contains(p));
        let mut next_states = reachable_states.clone();

        for (process, all_binds, tainted) in &proc_info {
            let mut ctx = WalkCtx {
                ir,
                entity,
                all_states: &all_states,
                set_later: &set_later,
                all_binds,
                tainted,
                reachable: &reachable_states,
                parents_ready,
                absent_parents: &absent_parents,
                next_states: &mut next_states,
                created_parents: &mut created_parents,
                grounded: &mut grounded,
            };
            let mut leaves = BTreeMap::new();
            let _ = walk_clean(&process.body, PathState::outside(), &mut leaves, &mut ctx);
        }

        reachable_states = next_states;
        if reachable_states.len() == prev_states
            && created_parents.len() == prev_parents
            && grounded.len() == prev_grounded
        {
            break;
        }
    }

    grounded
}

fn entity_all_states(entity: &Entity) -> BTreeSet<String> {
    if entity.status.is_none() {
        return [PRESENT_STATE.to_owned()].into_iter().collect();
    }
    entity.states.iter().map(|s| s.name.clone()).collect()
}

fn collect_all_binds(ops: &[Op], out: &mut BTreeSet<String>) {
    for op in ops {
        match op {
            Op::Read { bind, .. }
            | Op::ReadMany { bind, .. }
            | Op::Aggregate { bind, .. }
            | Op::Ask { bind, .. }
            | Op::Claim { bind, .. } => {
                out.insert(bind.clone());
            }
            Op::Write {
                bind: Some(bind), ..
            } => {
                out.insert(bind.clone());
            }
            Op::ForEach { bind, body, .. } => {
                out.insert(bind.clone());
                collect_all_binds(body, out);
            }
            Op::Transaction { body, .. } | Op::Block { body, .. } => {
                collect_all_binds(body, out);
            }
            Op::If {
                then, otherwise, ..
            } => {
                collect_all_binds(then, out);
                collect_all_binds(otherwise, out);
            }
            _ => {}
        }
    }
}

/// Every bind name in `ops` that comes from (directly or transitively) a
/// lookup of `entity` by any field in `set_later`.
fn tainted_binds_of(ops: &[Op], entity: &str, set_later: &BTreeSet<&str>) -> BTreeSet<String> {
    let mut tainted = BTreeSet::new();
    loop {
        let before = tainted.len();
        collect_tainted_binds(ops, entity, set_later, &mut tainted);
        if tainted.len() == before {
            return tainted;
        }
    }
}

fn collect_tainted_binds(
    ops: &[Op],
    entity: &str,
    set_later: &BTreeSet<&str>,
    tainted: &mut BTreeSet<String>,
) {
    for op in ops {
        match op {
            Op::Read {
                entity: e,
                row,
                filter,
                matches,
                bind,
                ..
            } => {
                if (e == entity && row_is_tainted(row, set_later, tainted))
                    || row_uses_tainted(row, tainted)
                    || where_uses_tainted(filter, tainted)
                    || matches.iter().any(|m| val_uses_tainted(&m.value, tainted))
                {
                    tainted.insert(bind.clone());
                }
            }
            Op::Write {
                entity: e,
                row,
                filter,
                matches,
                set,
                related,
                bind: Some(bind),
                ..
            } => {
                if (e == entity && row_is_tainted(row, set_later, tainted))
                    || row_uses_tainted(row, tainted)
                    || where_uses_tainted(filter, tainted)
                    || matches.iter().any(|m| val_uses_tainted(&m.value, tainted))
                    || set.values().any(|u| update_uses_tainted(u, tainted))
                    || related.iter().any(|r| {
                        (r.entity == entity && row_is_tainted(&r.row, set_later, tainted))
                            || row_uses_tainted(&r.row, tainted)
                            || where_uses_tainted(&r.filter, tainted)
                            || r.matches
                                .iter()
                                .any(|m| val_uses_tainted(&m.value, tainted))
                    })
                {
                    tainted.insert(bind.clone());
                }
            }
            Op::ReadMany {
                filter,
                matches,
                bind,
                ..
            }
            | Op::Aggregate {
                filter,
                matches,
                bind,
                ..
            } => {
                if where_uses_tainted(filter, tainted)
                    || matches.iter().any(|m| val_uses_tainted(&m.value, tainted))
                {
                    tainted.insert(bind.clone());
                }
            }
            Op::ForEach {
                source, bind, body, ..
            } => {
                if source.as_ref().is_some_and(|s| tainted.contains(s)) {
                    tainted.insert(bind.clone());
                }
                collect_tainted_binds(body, entity, set_later, tainted);
            }
            Op::Ask { row, bind, .. } => {
                if row_uses_tainted(row, tainted) {
                    tainted.insert(bind.clone());
                }
            }
            Op::Claim { key, bind, .. } => {
                if key.values().any(|v| name_uses_tainted(v, tainted)) {
                    tainted.insert(bind.clone());
                }
            }
            Op::Transaction { body, .. } | Op::Block { body, .. } => {
                collect_tainted_binds(body, entity, set_later, tainted);
            }
            Op::If {
                then, otherwise, ..
            } => {
                collect_tainted_binds(then, entity, set_later, tainted);
                collect_tainted_binds(otherwise, entity, set_later, tainted);
            }
            _ => {}
        }
    }
}

struct WalkCtx<'a, 'b> {
    ir: &'a Ir,
    entity: &'b Entity,
    all_states: &'b BTreeSet<String>,
    set_later: &'b BTreeSet<&'b str>,
    all_binds: &'b BTreeSet<String>,
    tainted: &'b BTreeSet<String>,
    reachable: &'b BTreeSet<String>,
    parents_ready: bool,
    absent_parents: &'b BTreeSet<String>,
    next_states: &'b mut BTreeSet<String>,
    created_parents: &'b mut BTreeSet<String>,
    grounded: &'b mut BTreeSet<&'a str>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TxMode {
    /// Non-serializable transaction before locking `entity`.
    Open,
    /// Non-serializable transaction after `Create`, `Write`, or `Lock::Row`
    /// on `entity`: only `Write` with `Where::Any` is allowed while locked
    /// (collapses row-lock state-change conflicts conservatively).
    Locked { has_row: bool },
    /// `Serializable` transaction before any statement on `entity`.
    SerializableOpen,
    /// `Serializable` transaction after one statement on `entity`: collapses
    /// multi-statement serializable sequences conservatively.
    SerializableUsed,
}

impl TxMode {
    fn join(self, other: Self) -> Self {
        use TxMode::*;
        match (self, other) {
            (SerializableUsed, _) | (_, SerializableUsed) => SerializableUsed,
            (SerializableOpen, x) | (x, SerializableOpen) => x,
            (Locked { has_row: a }, Locked { has_row: b }) => Locked { has_row: a && b },
            (Locked { .. }, Open) | (Open, Locked { .. }) => Locked { has_row: false },
            (Open, Open) => Open,
        }
    }
}

#[derive(Debug, Clone)]
enum TxState<'a> {
    Outside,
    InTx {
        mode: TxMode,
        next_states: BTreeSet<String>,
        created_parents: BTreeSet<String>,
        grounded: BTreeSet<&'a str>,
    },
}

impl<'a> TxState<'a> {
    fn enter(isolation: Isolation) -> Self {
        let mode = if isolation == Isolation::Serializable {
            TxMode::SerializableOpen
        } else {
            TxMode::Open
        };
        TxState::InTx {
            mode,
            next_states: BTreeSet::new(),
            created_parents: BTreeSet::new(),
            grounded: BTreeSet::new(),
        }
    }

    fn merge_effects(&mut self, other: &Self) {
        if let (
            TxState::InTx {
                next_states: a_st,
                created_parents: a_par,
                grounded: a_gr,
                ..
            },
            TxState::InTx {
                next_states: b_st,
                created_parents: b_par,
                grounded: b_gr,
                ..
            },
        ) = (self, other)
        {
            a_st.extend(b_st.iter().cloned());
            a_par.extend(b_par.iter().cloned());
            a_gr.extend(b_gr.iter().copied());
        }
    }

    fn join(self, other: Self) -> Self {
        match (self, other) {
            (
                TxState::InTx {
                    mode: ma,
                    mut next_states,
                    mut created_parents,
                    mut grounded,
                },
                TxState::InTx {
                    mode: mb,
                    next_states: ns_b,
                    created_parents: cp_b,
                    grounded: gr_b,
                },
            ) => {
                next_states.extend(ns_b);
                created_parents.extend(cp_b);
                grounded.extend(gr_b);
                TxState::InTx {
                    mode: ma.join(mb),
                    next_states,
                    created_parents,
                    grounded,
                }
            }
            (TxState::Outside, TxState::Outside) => TxState::Outside,
            (a, _) => a,
        }
    }

    fn record_states(
        &mut self,
        states: impl IntoIterator<Item = String>,
        ctx: &mut WalkCtx<'a, '_>,
    ) {
        match self {
            TxState::Outside => ctx.next_states.extend(states),
            TxState::InTx { next_states, .. } => next_states.extend(states),
        }
    }

    fn record_parent(&mut self, parent: String, ctx: &mut WalkCtx<'a, '_>) {
        match self {
            TxState::Outside => {
                ctx.created_parents.insert(parent);
            }
            TxState::InTx {
                created_parents, ..
            } => {
                created_parents.insert(parent);
            }
        }
    }

    fn record_grounded(&mut self, field: &'a str, ctx: &mut WalkCtx<'a, '_>) {
        match self {
            TxState::Outside => {
                ctx.grounded.insert(field);
            }
            TxState::InTx { grounded, .. } => {
                grounded.insert(field);
            }
        }
    }
}

#[derive(Debug, Clone)]
struct PathState<'a> {
    binds: PathBinds,
    tx: TxState<'a>,
}

impl<'a> PathState<'a> {
    fn outside() -> Self {
        PathState {
            binds: PathBinds::new(),
            tx: TxState::Outside,
        }
    }
}

/// Walks `ops` starting from a clean path carrying must-have-executed `binds`
/// and transaction state `tx`. Returns `Some(out)` if a clean path can fall
/// through past `ops`, or `None` if every clean path aborts, leaves, or hits
/// a `set_later`/unverified dependency.
fn walk_clean<'a>(
    ops: &'a [Op],
    mut state: PathState<'a>,
    leaves: &mut BTreeMap<u32, PathState<'a>>,
    ctx: &mut WalkCtx<'a, '_>,
) -> Option<PathState<'a>> {
    for op in ops {
        match op {
            Op::Throw { .. } => return None,
            Op::Leave { label, .. } => {
                let merged = match leaves.remove(label) {
                    Some(prev) => intersect_states(prev, state, ctx.entity.status.is_some()),
                    None => state,
                };
                leaves.insert(*label, merged);
                return None;
            }
            Op::Block { label, body, .. } => {
                let prev = leaves.remove(label);
                let fall = walk_clean(body, state, leaves, ctx);
                let left = leaves.remove(label);
                if let Some(p) = prev {
                    leaves.insert(*label, p);
                }
                state = join_states(fall, left, ctx.entity.status.is_some())?;
            }
            Op::Transaction {
                isolation, body, ..
            } => {
                // `Leave` never crosses a `Transaction` (`ir::Op::Block`).
                // Buffer transaction effects locally and flush only if the
                // transaction can commit cleanly (never leak rolled-back writes).
                let outer_tx = state.tx;
                let tx_in = PathState {
                    binds: state.binds,
                    tx: match outer_tx {
                        TxState::Outside => TxState::enter(*isolation),
                        TxState::InTx { .. } => return None,
                    },
                };
                let mut inner_leaves = BTreeMap::new();
                let committed = walk_clean(body, tx_in, &mut inner_leaves, ctx)?;
                if let TxState::InTx {
                    next_states,
                    created_parents,
                    grounded,
                    ..
                } = committed.tx
                {
                    ctx.next_states.extend(next_states);
                    ctx.created_parents.extend(created_parents);
                    ctx.grounded.extend(grounded);
                }
                state = PathState {
                    binds: committed.binds,
                    tx: TxState::Outside,
                };
            }
            Op::ForEach {
                source, bind, body, ..
            } => {
                let runnable = match source.as_deref() {
                    None => true,
                    Some(src) => matches!(
                        state.binds.get(src),
                        Some(BindState::EntityList | BindState::OtherList)
                    ),
                };
                if runnable {
                    let mut body_state = state.clone();
                    body_state.binds.insert(bind.clone(), BindState::LoopElem);
                    let mut inner_leaves = BTreeMap::new();
                    if let Some(done) = walk_clean(body, body_state, &mut inner_leaves, ctx) {
                        state.tx.merge_effects(&done.tx);
                    }
                }
                // A `for_each` may run 0 iterations, so `state.binds` before the
                // loop stay valid after it (binds created inside do not leak out).
            }
            Op::If {
                cond,
                then,
                otherwise,
                ..
            } => {
                let (then_binds, else_binds) =
                    eval_if_cond(cond, ctx.entity, &state.binds, ctx.tainted);
                let t = then_binds.and_then(|b| {
                    walk_clean(
                        then,
                        PathState {
                            binds: b,
                            tx: state.tx.clone(),
                        },
                        leaves,
                        ctx,
                    )
                });
                let e = else_binds.and_then(|b| {
                    walk_clean(
                        otherwise,
                        PathState {
                            binds: b,
                            tx: state.tx.clone(),
                        },
                        leaves,
                        ctx,
                    )
                });
                state = join_states(t, e, ctx.entity.status.is_some())?;
            }
            Op::Create {
                entity: e,
                status,
                set,
                on_conflict,
                ..
            } => {
                if set.values().any(|v| val_uses_tainted(v, ctx.tainted)) {
                    return None;
                }
                if e == &ctx.entity.name {
                    match &mut state.tx {
                        TxState::InTx { mode, .. } => match *mode {
                            TxMode::SerializableUsed | TxMode::Locked { .. } => return None,
                            TxMode::SerializableOpen => *mode = TxMode::SerializableUsed,
                            TxMode::Open => *mode = TxMode::Locked { has_row: true },
                        },
                        TxState::Outside => {}
                    }
                    if ctx.parents_ready {
                        let mut added = BTreeSet::new();
                        add_create_states(status, ctx.entity, ctx.all_states, &mut added);
                        state.tx.record_states(added, ctx);
                    }
                } else {
                    // For `rows<Child>` promises, `related::lower` rewrites a
                    // throwing `Create(Child)` with a unique key into a
                    // throwing count-guarded write on the parent entity.
                    if *on_conflict == OnConflict::Throw
                        && ctx
                            .ir
                            .entities
                            .iter()
                            .any(|other| other.name == *e && !other.keys.is_empty())
                    {
                        return None;
                    }
                    if ctx.absent_parents.contains(e) {
                        state.tx.record_parent(e.clone(), ctx);
                    }
                }
            }
            Op::Read {
                entity: e,
                row,
                filter,
                matches,
                exact,
                bind,
                on_no_match,
                ..
            } => {
                if (e == &ctx.entity.name && row_is_tainted(row, ctx.set_later, ctx.tainted))
                    || row_uses_tainted(row, ctx.tainted)
                    || where_uses_tainted(filter, ctx.tainted)
                    || matches
                        .iter()
                        .any(|m| val_uses_tainted(&m.value, ctx.tainted))
                {
                    return None;
                }
                if e == &ctx.entity.name {
                    match &mut state.tx {
                        TxState::InTx { mode, .. } => match *mode {
                            TxMode::SerializableUsed | TxMode::Locked { .. } => return None,
                            TxMode::SerializableOpen => *mode = TxMode::SerializableUsed,
                            TxMode::Open => {}
                        },
                        TxState::Outside => {}
                    }
                    let row_ok = row_root_usable(row, ctx.all_binds, &state.binds);
                    let hit_states = if row_ok && matches.is_empty() {
                        filter_intersect(filter, ctx.entity, ctx.reachable, &state.binds)
                    } else {
                        BTreeSet::new()
                    };
                    let can_hit = !hit_states.is_empty();
                    if *on_no_match == OnNoMatch::Throw {
                        if !can_hit {
                            return None;
                        }
                        state.binds.insert(
                            bind.clone(),
                            BindState::EntityRow {
                                hit_states,
                                can_hit: true,
                                can_miss: false,
                                same_as_fresh: true,
                            },
                        );
                    } else {
                        state.binds.insert(
                            bind.clone(),
                            BindState::EntityRow {
                                hit_states,
                                can_hit,
                                // Conservative: an `exact` read on a generated id
                                // may be unable to miss on the tracked row.
                                can_miss: !*exact,
                                same_as_fresh: true,
                            },
                        );
                    }
                } else {
                    state.binds.insert(bind.clone(), BindState::Other);
                }
            }
            Op::ReadMany {
                entity: e,
                filter,
                matches,
                bind,
                ..
            } => {
                if where_uses_tainted(filter, ctx.tainted)
                    || matches
                        .iter()
                        .any(|m| val_uses_tainted(&m.value, ctx.tainted))
                {
                    return None;
                }
                if e == &ctx.entity.name {
                    match &mut state.tx {
                        TxState::InTx { mode, .. } => match *mode {
                            TxMode::SerializableUsed | TxMode::Locked { .. } => return None,
                            TxMode::SerializableOpen => *mode = TxMode::SerializableUsed,
                            TxMode::Open => {}
                        },
                        TxState::Outside => {}
                    }
                    if matches.is_empty()
                        && !filter_intersect(filter, ctx.entity, ctx.reachable, &state.binds)
                            .is_empty()
                    {
                        state.binds.insert(bind.clone(), BindState::EntityList);
                    } else {
                        state.binds.remove(bind);
                    }
                } else if matches.is_empty() && other_where_can_match(ctx.ir, e, filter) {
                    state.binds.insert(bind.clone(), BindState::OtherList);
                } else {
                    state.binds.remove(bind);
                }
            }
            Op::Lock {
                lock: Lock::Row { entity: e, row },
                throws,
                ..
            } => {
                if (e == &ctx.entity.name && row_is_tainted(row, ctx.set_later, ctx.tainted))
                    || row_uses_tainted(row, ctx.tainted)
                {
                    return None;
                }
                if e == &ctx.entity.name {
                    let exists = !ctx.reachable.is_empty()
                        && row_root_usable(row, ctx.all_binds, &state.binds);
                    if *throws && !exists {
                        return None;
                    }
                    match &mut state.tx {
                        TxState::InTx { mode, .. } => match *mode {
                            TxMode::SerializableUsed | TxMode::Locked { .. } => return None,
                            TxMode::SerializableOpen => *mode = TxMode::SerializableUsed,
                            TxMode::Open => {
                                *mode = TxMode::Locked {
                                    has_row: *throws && exists,
                                }
                            }
                        },
                        TxState::Outside => {}
                    }
                }
            }
            Op::Lock {
                lock: Lock::Key { key },
                ..
            } => {
                if key_uses_tainted(key, &ctx.entity.name, ctx.set_later, ctx.tainted) {
                    return None;
                }
            }
            Op::Write {
                entity: e,
                row,
                filter,
                matches,
                to,
                set,
                sets,
                related,
                on_no_match,
                bind,
                ..
            } => {
                let related_tainted = related.iter().any(|r| {
                    (r.entity == ctx.entity.name
                        && row_is_tainted(&r.row, ctx.set_later, ctx.tainted))
                        || row_uses_tainted(&r.row, ctx.tainted)
                        || where_uses_tainted(&r.filter, ctx.tainted)
                        || r.matches
                            .iter()
                            .any(|m| val_uses_tainted(&m.value, ctx.tainted))
                });
                let own_tainted = (e == &ctx.entity.name
                    && row_is_tainted(row, ctx.set_later, ctx.tainted))
                    || row_uses_tainted(row, ctx.tainted)
                    || where_uses_tainted(filter, ctx.tainted)
                    || matches
                        .iter()
                        .any(|m| val_uses_tainted(&m.value, ctx.tainted))
                    || set.values().any(|u| update_uses_tainted(u, ctx.tainted));
                if related_tainted || own_tainted {
                    return None;
                }
                if e == &ctx.entity.name {
                    let row_ok = row_root_usable(row, ctx.all_binds, &state.binds);
                    let tx_filter_ok = match &state.tx {
                        TxState::Outside => true,
                        TxState::InTx { mode, .. } => match *mode {
                            TxMode::Open | TxMode::SerializableOpen => true,
                            TxMode::SerializableUsed => return None,
                            TxMode::Locked { has_row } => {
                                if has_row && *filter == Where::Any {
                                    true
                                } else {
                                    return None;
                                }
                            }
                        },
                    };
                    let matched =
                        if tx_filter_ok && row_ok && matches.is_empty() && related.is_empty() {
                            filter_intersect(filter, ctx.entity, ctx.reachable, &state.binds)
                        } else {
                            BTreeSet::new()
                        };
                    let can_hit = !matched.is_empty();
                    let post_states = if can_hit {
                        // Only unique-row writes ground `set_later`: in multi-row
                        // models (`rows > 1`), `tla.rs::bulk_write` does not update
                        // `given`.
                        if matches!(row, Row::Unique { .. }) {
                            for f in sets {
                                state.tx.record_grounded(f.as_str(), ctx);
                            }
                        }
                        let post = write_post_states(to, ctx.entity, ctx.all_states, &matched);
                        if to.is_some() {
                            state.tx.record_states(post.iter().cloned(), ctx);
                            for b in state.binds.values_mut() {
                                if let BindState::EntityRow { same_as_fresh, .. } = b {
                                    *same_as_fresh = false;
                                }
                            }
                        }
                        post
                    } else {
                        BTreeSet::new()
                    };
                    if let TxState::InTx { mode, .. } = &mut state.tx {
                        match *mode {
                            TxMode::SerializableOpen => *mode = TxMode::SerializableUsed,
                            TxMode::Open => {
                                *mode = TxMode::Locked {
                                    has_row: can_hit && !post_states.is_empty(),
                                }
                            }
                            TxMode::Locked { has_row } => {
                                *mode = TxMode::Locked {
                                    has_row: has_row && can_hit && !post_states.is_empty(),
                                }
                            }
                            TxMode::SerializableUsed => {}
                        }
                    }
                    if *on_no_match == OnNoMatch::Throw {
                        if !can_hit {
                            return None;
                        }
                        if let Some(b) = bind {
                            state.binds.insert(
                                b.clone(),
                                BindState::EntityRow {
                                    hit_states: post_states,
                                    can_hit: true,
                                    can_miss: false,
                                    same_as_fresh: true,
                                },
                            );
                        }
                    } else if let Some(b) = bind {
                        state.binds.insert(
                            b.clone(),
                            BindState::EntityRow {
                                hit_states: post_states,
                                can_hit,
                                can_miss: true,
                                same_as_fresh: true,
                            },
                        );
                    }
                } else {
                    // Write to another entity: if a `related` filter touches
                    // `entity` and cannot match, a throwing write aborts.
                    let related_unsat = related.iter().any(|r| {
                        r.entity == ctx.entity.name
                            && (!r.matches.is_empty()
                                || filter_intersect(
                                    &r.filter,
                                    ctx.entity,
                                    ctx.reachable,
                                    &state.binds,
                                )
                                .is_empty())
                    });
                    if related_unsat && *on_no_match == OnNoMatch::Throw {
                        return None;
                    }
                    if let Some(b) = bind {
                        state.binds.insert(b.clone(), BindState::Other);
                    }
                }
            }
            Op::Aggregate {
                filter,
                matches,
                bind,
                ..
            } => {
                if where_uses_tainted(filter, ctx.tainted)
                    || matches
                        .iter()
                        .any(|m| val_uses_tainted(&m.value, ctx.tainted))
                {
                    return None;
                }
                state.binds.insert(bind.clone(), BindState::Other);
            }
            Op::Ask { row, bind, .. } => {
                if row_uses_tainted(row, ctx.tainted) {
                    return None;
                }
                state.binds.insert(bind.clone(), BindState::Other);
            }
            Op::Claim { key, bind, .. } => {
                if key.values().any(|v| name_uses_tainted(v, ctx.tainted)) {
                    return None;
                }
                state.binds.insert(bind.clone(), BindState::Other);
            }
            Op::Call { args, .. } => {
                if args.values().any(|v| val_uses_tainted(v, ctx.tainted)) {
                    return None;
                }
            }
            Op::Havoc { entity: e, .. } => {
                if ctx.absent_parents.contains(e) {
                    state.tx.record_parent(e.clone(), ctx);
                }
            }
        }
    }
    Some(state)
}

fn add_create_states(
    status: &CreateStatus,
    entity: &Entity,
    all_states: &BTreeSet<String>,
    out: &mut BTreeSet<String>,
) {
    if entity.status.is_none() {
        out.insert(PRESENT_STATE.to_owned());
        return;
    }
    match status {
        CreateStatus::Default => match &entity.default {
            Some(d) if all_states.contains(d) => {
                out.insert(d.clone());
            }
            _ => out.extend(all_states.iter().cloned()),
        },
        CreateStatus::State(s) => {
            if all_states.contains(s) {
                out.insert(s.clone());
            }
        }
        CreateStatus::Unknown => out.extend(all_states.iter().cloned()),
    }
}

fn write_post_states(
    to: &Option<To>,
    entity: &Entity,
    all_states: &BTreeSet<String>,
    matched: &BTreeSet<String>,
) -> BTreeSet<String> {
    if entity.status.is_none() {
        return [PRESENT_STATE.to_owned()].into_iter().collect();
    }
    match to {
        None => matched.clone(),
        Some(To::State(s)) => {
            if all_states.contains(s) {
                [s.clone()].into_iter().collect()
            } else {
                BTreeSet::new()
            }
        }
        Some(To::Unknown) => all_states.clone(),
    }
}

/// Subset of `reachable` that `filter` can match on `entity`.
fn filter_intersect(
    filter: &Where,
    entity: &Entity,
    reachable: &BTreeSet<String>,
    binds: &PathBinds,
) -> BTreeSet<String> {
    if reachable.is_empty() {
        return BTreeSet::new();
    }
    if entity.status.is_none() {
        if let Where::SameAs(b) = filter {
            return match binds.get(b) {
                Some(BindState::EntityRow {
                    can_hit: true,
                    same_as_fresh: true,
                    ..
                }) => reachable.clone(),
                _ => BTreeSet::new(),
            };
        }
        return reachable.clone();
    }
    match filter {
        Where::Any => reachable.clone(),
        Where::In(states) => reachable
            .iter()
            .filter(|s| states.iter().any(|f| f == *s))
            .cloned()
            .collect(),
        Where::NotIn(states) => reachable
            .iter()
            .filter(|s| !states.iter().any(|f| f == *s))
            .cloned()
            .collect(),
        Where::SameAs(b) => match binds.get(b) {
            Some(BindState::EntityRow {
                hit_states,
                can_hit: true,
                same_as_fresh: true,
                ..
            }) => reachable
                .iter()
                .filter(|s| hit_states.contains(*s))
                .cloned()
                .collect(),
            _ => BTreeSet::new(),
        },
    }
}

/// Whether `filter` can match some state of `other_entity` (when listed in `ir`).
fn other_where_can_match(ir: &Ir, other_entity: &str, filter: &Where) -> bool {
    let Some(e) = ir.entities.iter().find(|e| e.name == other_entity) else {
        return true;
    };
    if e.status.is_none() {
        return true;
    }
    match filter {
        Where::Any | Where::SameAs(_) => !e.states.is_empty(),
        Where::In(states) => e.states.iter().any(|s| states.iter().any(|f| f == &s.name)),
        Where::NotIn(states) => e
            .states
            .iter()
            .any(|s| !states.iter().any(|f| f == &s.name)),
    }
}

/// Checks that if `row` references a bind defined in the process, that bind
/// ran cleanly on this path and can refer to an existing row.
fn row_root_usable(row: &Row, all_binds: &BTreeSet<String>, binds: &PathBinds) -> bool {
    let Row::Unique { value, .. } = row else {
        return true;
    };
    if value == "?" {
        return true;
    }
    let Some(root) = all_binds
        .iter()
        .filter(|b| {
            value == *b
                || value
                    .strip_prefix(b.as_str())
                    .is_some_and(|rest| rest.starts_with('.'))
        })
        .max_by_key(|b| b.len())
    else {
        // Process input parameter (not a local bind).
        return true;
    };
    matches!(
        binds.get(root),
        Some(BindState::EntityRow { can_hit: true, .. })
            | Some(BindState::LoopElem)
            | Some(BindState::Other)
    )
}

fn join_states<'a>(
    a: Option<PathState<'a>>,
    b: Option<PathState<'a>>,
    has_status: bool,
) -> Option<PathState<'a>> {
    match (a, b) {
        (None, None) => None,
        (Some(x), None) | (None, Some(x)) => Some(x),
        (Some(x), Some(y)) => Some(intersect_states(x, y, has_status)),
    }
}

fn intersect_states<'a>(a: PathState<'a>, b: PathState<'a>, has_status: bool) -> PathState<'a> {
    PathState {
        binds: intersect_binds(a.binds, b.binds, has_status),
        tx: a.tx.join(b.tx),
    }
}

fn intersect_binds(a: PathBinds, b: PathBinds, has_status: bool) -> PathBinds {
    let mut out = PathBinds::new();
    for (k, va) in a {
        let Some(vb) = b.get(&k) else { continue };
        let merged = match (va, vb) {
            (
                BindState::EntityRow {
                    hit_states: sa,
                    can_hit: ha,
                    can_miss: ma,
                    same_as_fresh: fa,
                },
                BindState::EntityRow {
                    hit_states: sb,
                    can_hit: hb,
                    can_miss: mb,
                    same_as_fresh: fb,
                },
            ) => {
                let hit_states: BTreeSet<String> = sa.intersection(sb).cloned().collect();
                let can_hit = ha && *hb && (!has_status || !hit_states.is_empty());
                BindState::EntityRow {
                    hit_states,
                    can_hit,
                    can_miss: ma && *mb,
                    same_as_fresh: fa && *fb,
                }
            }
            (BindState::EntityList, BindState::EntityList) => BindState::EntityList,
            (BindState::OtherList, BindState::OtherList) => BindState::OtherList,
            (BindState::LoopElem, BindState::LoopElem) => BindState::LoopElem,
            (BindState::Other, BindState::Other) => BindState::Other,
            _ => continue,
        };
        out.insert(k, merged);
    }
    out
}

/// Evaluates `cond` over the finite domains of `EntityRow` binds in `binds`,
/// returning narrowed `PathBinds` for the `then` branch and the `else` branch.
/// Returns `None` for a branch unless `cond` is proven satisfiable for it
/// without relying on tainted, missing, or unmodeled conditions (`Cmp`,
/// `Elapsed`, `Outcome`, `Some`).
fn eval_if_cond(
    cond: &Cond,
    entity: &Entity,
    binds: &PathBinds,
    tainted: &BTreeSet<String>,
) -> (Option<PathBinds>, Option<PathBinds>) {
    if cond_uses_tainted(cond, tainted) {
        return (None, None);
    }
    let mut names = BTreeSet::new();
    cond_entity_binds(cond, binds, &mut names);
    // At most one `EntityRow` bind per `If`: preserves exact per-bind domain
    // without losing cross-bind correlations across nested `If`s.
    if names.len() > 1 {
        return (None, None);
    }
    let names: Vec<String> = names.into_iter().collect();
    let domains: Vec<Vec<Option<String>>> = names
        .iter()
        .map(|name| {
            let mut dom = Vec::new();
            if let Some(BindState::EntityRow {
                hit_states,
                can_hit,
                can_miss,
                ..
            }) = binds.get(name)
            {
                if *can_hit {
                    if entity.status.is_none() {
                        dom.push(Some(PRESENT_STATE.to_owned()));
                    } else {
                        for s in hit_states {
                            dom.push(Some(s.clone()));
                        }
                    }
                }
                if *can_miss {
                    dom.push(None);
                }
            }
            dom
        })
        .collect();
    if domains.iter().any(Vec::is_empty) {
        return (None, None);
    }
    let total: usize = domains
        .iter()
        .try_fold(1usize, |acc, d| acc.checked_mul(d.len()))
        .unwrap_or(usize::MAX);
    if total > 256 {
        return (None, None);
    }

    let mut any_true = false;
    let mut any_false = false;
    let mut true_vals: Vec<BTreeSet<Option<String>>> = vec![BTreeSet::new(); names.len()];
    let mut false_vals: Vec<BTreeSet<Option<String>>> = vec![BTreeSet::new(); names.len()];
    let mut assign: Vec<Option<String>> = vec![None; names.len()];

    for mut idx in 0..total {
        for i in 0..names.len() {
            let d = &domains[i];
            assign[i] = d[idx % d.len()].clone();
            idx /= d.len();
        }
        let (can_true, can_false) = eval_cond_at(cond, entity, &names, &assign);
        if can_true {
            any_true = true;
            for i in 0..names.len() {
                true_vals[i].insert(assign[i].clone());
            }
        }
        if can_false {
            any_false = true;
            for i in 0..names.len() {
                false_vals[i].insert(assign[i].clone());
            }
        }
    }

    let narrow = |vals: &[BTreeSet<Option<String>>]| -> PathBinds {
        let mut narrowed = binds.clone();
        for (i, name) in names.iter().enumerate() {
            if let Some(BindState::EntityRow {
                hit_states,
                can_hit,
                can_miss,
                ..
            }) = narrowed.get_mut(name)
            {
                let mut next_hit = BTreeSet::new();
                let mut next_miss = false;
                for v in &vals[i] {
                    match v {
                        Some(s) => {
                            next_hit.insert(s.clone());
                        }
                        None => next_miss = true,
                    }
                }
                *can_hit = !next_hit.is_empty();
                *hit_states = next_hit;
                *can_miss = next_miss;
            }
        }
        narrowed
    };

    (
        any_true.then(|| narrow(&true_vals)),
        any_false.then(|| narrow(&false_vals)),
    )
}

fn cond_entity_binds(cond: &Cond, binds: &PathBinds, out: &mut BTreeSet<String>) {
    match cond {
        Cond::Status { bind, .. } | Cond::Matched(bind) => {
            if matches!(binds.get(bind), Some(BindState::EntityRow { .. })) {
                out.insert(bind.clone());
            }
        }
        Cond::Not(c) => cond_entity_binds(c, binds, out),
        Cond::And(cs) | Cond::Or(cs) => {
            for c in cs {
                cond_entity_binds(c, binds, out);
            }
        }
        Cond::Opaque
        | Cond::Cmp { .. }
        | Cond::Elapsed { .. }
        | Cond::Outcome { .. }
        | Cond::Some { .. } => {}
    }
}

/// Returns `(can_be_true, can_be_false)` for `cond` under a fixed assignment
/// to its `EntityRow` binds. Unsupported atoms (`Cmp`, `Elapsed`, `Outcome`,
/// `Some`, or binds not proven as `EntityRow`) return `(false, false)`.
fn eval_cond_at(
    cond: &Cond,
    entity: &Entity,
    names: &[String],
    assign: &[Option<String>],
) -> (bool, bool) {
    match cond {
        Cond::Opaque => (true, true),
        Cond::Matched(bind) => match names.iter().position(|n| n == bind) {
            Some(i) => match assign[i] {
                Some(_) => (true, false),
                None => (false, true),
            },
            None => (false, false),
        },
        Cond::Status {
            bind,
            negated,
            states,
        } => {
            if entity.status.is_none() {
                return (true, true);
            }
            match names.iter().position(|n| n == bind) {
                Some(i) => {
                    let in_set = assign[i]
                        .as_ref()
                        .is_some_and(|s| states.iter().any(|f| f == s));
                    let val = if *negated { !in_set } else { in_set };
                    (val, !val)
                }
                None => (false, false),
            }
        }
        Cond::Not(c) => {
            let (t, f) = eval_cond_at(c, entity, names, assign);
            (f, t)
        }
        Cond::And(cs) => {
            let mut all_true = true;
            let mut any_false = false;
            for c in cs {
                let (t, f) = eval_cond_at(c, entity, names, assign);
                all_true &= t;
                any_false |= f;
            }
            (all_true, any_false)
        }
        Cond::Or(cs) => {
            let mut any_true = false;
            let mut all_false = true;
            for c in cs {
                let (t, f) = eval_cond_at(c, entity, names, assign);
                any_true |= t;
                all_false &= f;
            }
            (any_true, all_false)
        }
        Cond::Cmp { .. } | Cond::Elapsed { .. } | Cond::Outcome { .. } | Cond::Some { .. } => {
            (false, false)
        }
    }
}

fn name_uses_tainted(name: &str, tainted: &BTreeSet<String>) -> bool {
    tainted.iter().any(|b| {
        name == b
            || name
                .strip_prefix(b.as_str())
                .is_some_and(|rest| rest.starts_with('.'))
    })
}

fn row_uses_tainted(row: &Row, tainted: &BTreeSet<String>) -> bool {
    match row {
        Row::All => false,
        Row::Unique { value, .. } => value != "?" && name_uses_tainted(value, tainted),
    }
}

fn row_is_tainted(row: &Row, set_later: &BTreeSet<&str>, tainted: &BTreeSet<String>) -> bool {
    match row {
        Row::All => false,
        Row::Unique { field, value } => {
            set_later.contains(field.as_str())
                || (value != "?" && name_uses_tainted(value, tainted))
        }
    }
}

fn where_uses_tainted(filter: &Where, tainted: &BTreeSet<String>) -> bool {
    matches!(filter, Where::SameAs(bind) if tainted.contains(bind))
}

fn val_uses_tainted(val: &Val, tainted: &BTreeSet<String>) -> bool {
    match val {
        Val::Name(n) => n != "?" && name_uses_tainted(n, tainted),
        Val::Plus { plus } => {
            val_uses_tainted(&plus[0], tainted) || val_uses_tainted(&plus[1], tainted)
        }
        Val::Minus { minus } => {
            val_uses_tainted(&minus[0], tainted) || val_uses_tainted(&minus[1], tainted)
        }
        Val::Int(_) | Val::Dec { .. } | Val::Label { .. } | Val::Now(_) | Val::Null => false,
    }
}

fn update_uses_tainted(update: &Update, tainted: &BTreeSet<String>) -> bool {
    match update {
        Update::Set(v) | Update::Add(v) | Update::Sub(v) => val_uses_tainted(v, tainted),
    }
}

fn key_uses_tainted(
    key: &Key,
    entity: &str,
    set_later: &BTreeSet<&str>,
    tainted: &BTreeSet<String>,
) -> bool {
    let Key::Known { parts, .. } = key else {
        return false;
    };
    parts.iter().any(|part| match part {
        KeyPart::Text(_) => false,
        KeyPart::Row { row, field, value } => {
            (row == entity && set_later.contains(field.as_str()))
                || (value != "?" && name_uses_tainted(value, tainted))
        }
    })
}

fn cond_uses_tainted(cond: &Cond, tainted: &BTreeSet<String>) -> bool {
    match cond {
        Cond::Opaque => false,
        Cond::Status { bind, .. } | Cond::Matched(bind) => tainted.contains(bind),
        Cond::Cmp { left, right, .. } => {
            val_uses_tainted(left, tainted) || val_uses_tainted(right, tainted)
        }
        Cond::Elapsed { stamp, .. } => name_uses_tainted(stamp, tainted),
        Cond::Outcome { value, .. } => name_uses_tainted(value, tainted),
        Cond::Some { list, .. } => tainted.contains(list),
        Cond::Not(c) => cond_uses_tainted(c, tainted),
        Cond::And(cs) | Cond::Or(cs) => cs.iter().any(|c| cond_uses_tainted(c, tainted)),
    }
}

/// Whether `text` matches `pat`, where `*` is any run of characters.
fn glob(pat: &str, text: &str) -> bool {
    let Some((first, rest)) = pat.split_once('*') else {
        return pat == text;
    };
    let Some(mut left) = text.strip_prefix(first) else {
        return false;
    };
    let parts: Vec<&str> = rest.split('*').collect();
    let (last, middle) = parts.split_last().expect("split gives one part at least");
    for part in middle {
        match left.find(part) {
            Some(i) => left = &left[i + part.len()..],
            None => return false,
        }
    }
    left.len() >= last.len() && left.ends_with(last)
}

#[cfg(test)]
mod tests {
    use super::glob;

    #[test]
    fn a_star_matches_any_run_of_characters() {
        assert!(glob("Admin*", "AdminPaymentsController"));
        assert!(glob("*Controller", "AdminPaymentsController"));
        assert!(glob("Admin*Controller", "AdminController"));
        assert!(glob("POST /webhooks/*", "POST /webhooks/provider/v2"));
        assert!(glob("/a/*/b", "/a/x/y/b"));
        assert!(glob("*", ""));
        assert!(!glob("Admin*", "PaymentsController"));
        assert!(!glob("a*b*c", "abxc b"));
        assert!(!glob("ab*ba", "aba"));
        assert!(!glob("Orders", "OrdersController"));
    }
}
