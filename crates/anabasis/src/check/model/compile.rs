//! Compiling one entity or promise from the IR into a [`Model`], including
//! havoc-only process collapse and havoc subsumption.

use std::collections::{BTreeMap, BTreeSet};

use super::proc::{Mode, Outbox, ProcCompiler};
use super::reduce::{ReduceOpts, all_txs_single_step, reduce_proc};
use super::summaries::{
    any_op, exact_read_fields, mutated, promise_fields, refine_fields, resolve_summaries, waits,
};
use super::units::{Unit, in_units, off_grid, proc_ints, promise_ints, widen};
use super::{
    Action, Counter, FieldKind, HavocStep, Heard, IrRef, LeaseModel, Micro, Model, ModelProvider,
    Outcome, PRESENT, ParentModel, Place, Proc, PromiseModel, Stmt, StmtKind, Target,
};
use crate::check::run::{Budget, Over};
use crate::ir::{Entity, Loc, Op, PromiseKind, Provider, Rule, Term, UserPromise};

/// Canonical effect key of a statement inside a havoc-only process: two
/// statements with the same key produce identical TLA+ transitions (modulo
/// their source location), so they collapse into one stateless `idle -> idle`
/// action whose `places` collects every location.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
enum HavocKey {
    Row { parent: bool },
    Count { counter: usize, parent: bool },
    Msg { parent: bool },
}

fn havoc_key(stmt: &Stmt) -> Option<HavocKey> {
    if stmt.in_tx || stmt.atomic || stmt.needs_born || stmt.needs_set.is_some() {
        return None;
    }
    match stmt.kind {
        StmtKind::Havoc => Some(HavocKey::Row {
            parent: stmt.parent,
        }),
        StmtKind::CountHavoc { counter } => Some(HavocKey::Count {
            counter,
            parent: stmt.parent,
        }),
        StmtKind::MsgHavoc => Some(HavocKey::Msg {
            parent: stmt.parent,
        }),
        _ => None,
    }
}

/// Runs havoc-only processes with the same canonical set of havoc effects as
/// one stateless process, as the model's processes are built: the first stays
/// with one `idle -> idle` action per distinct `(StmtKind, parent)` effect,
/// and each canonical statement stands for every matching havoc statement
/// across all collapsed processes ([`Stmt::places`]). Why that keeps every
/// behaviour is in `docs/model.md` ("Havoc-only processes"). Not for a lease's
/// model, where a havoc may take the lease for the run it is in, nor for
/// `conform`, whose traces name every process.
#[derive(Default)]
struct Collapse {
    /// The canonical process standing for each havoc effect signature, by its
    /// index in the model.
    shapes: BTreeMap<Vec<HavocKey>, usize>,
    /// The processes that run as another one: pid and name.
    collapsed: Vec<(usize, String)>,
}

impl Collapse {
    fn push(&mut self, procs: &mut Vec<Proc>, proc: Proc) {
        let Some((shape, canon_stmts, canon_actions)) = canonicalize_havoc_only(&proc) else {
            procs.push(proc);
            return;
        };
        match self.shapes.get(&shape) {
            Some(&i) => {
                for (kept, s) in procs[i].stmts.iter_mut().zip(canon_stmts) {
                    kept.places.extend(s.places);
                }
                self.collapsed.push((proc.pid, proc.id));
            }
            None => {
                self.shapes.insert(shape, procs.len());
                procs.push(Proc {
                    pid: proc.pid,
                    id: proc.id,
                    stmts: canon_stmts,
                    fields: Vec::new(),
                    actions: canon_actions,
                });
            }
        }
    }

    /// A statement that stands for only one place stays as it was.
    fn finish(self, procs: &mut [Proc]) -> Vec<(usize, String)> {
        for proc in procs {
            for s in &mut proc.stmts {
                if s.places.len() < 2 {
                    s.places.clear();
                }
            }
        }
        self.collapsed
    }
}

/// Canonicalizes a havoc-only process into one `idle -> idle` statement/action
/// per distinct `(StmtKind, parent)` effect it executes, collecting every
/// executed statement's [`Place`] into `Stmt::places`; returns `None` for any
/// non-havoc-only process.
///
/// A havoc-only process has only havocs outside a transaction (with no
/// `needs_born` or `needs_set`), its steps only run them and may end the run by
/// throwing (no test, transaction end, loop, input, or provider), and every
/// step it can take from anywhere it can also take from `idle` and end `idle`.
fn canonicalize_havoc_only(proc: &Proc) -> Option<(Vec<HavocKey>, Vec<Stmt>, Vec<Action>)> {
    if proc.actions.is_empty() {
        return None;
    }
    if !proc.stmts.iter().all(|s| havoc_key(s).is_some()) {
        return None;
    }
    let only_runs = |a: &Action| {
        a.micro
            .iter()
            .all(|m| matches!(m, Micro::Run { .. } | Micro::Throw))
    };
    let from_idle = |a: &Action| {
        proc.actions
            .iter()
            .any(|b| b.from.is_none() && b.to.is_none() && b.stmt == a.stmt && b.micro == a.micro)
    };
    if !proc.actions.iter().all(|a| only_runs(a) && from_idle(a)) {
        return None;
    }
    let ran: BTreeSet<usize> = proc.actions.iter().map(|a| a.stmt).collect();
    let mut grouped: BTreeMap<HavocKey, Vec<usize>> = BTreeMap::new();
    for i in ran {
        let key = havoc_key(&proc.stmts[i])?;
        grouped.entry(key).or_default().push(i);
    }
    let mut shape = Vec::with_capacity(grouped.len());
    let mut canon_stmts = Vec::with_capacity(grouped.len());
    let mut canon_actions = Vec::with_capacity(grouped.len());
    for (k, (key, indices)) in grouped.into_iter().enumerate() {
        let mut stmt = proc.stmts[indices[0]].clone();
        stmt.places = indices
            .iter()
            .map(|&idx| {
                let s = &proc.stmts[idx];
                Place {
                    process: proc.id.clone(),
                    at: s.at.clone(),
                    via: s.via.clone(),
                }
            })
            .collect();
        shape.push(key);
        canon_stmts.push(stmt);
        canon_actions.push(Action {
            id: k + 1,
            from: None,
            stmt: k,
            micro: vec![Micro::Run {
                stmt: k,
                outcome: Outcome::Changed,
            }],
            to: None,
            resets: Vec::new(),
        });
    }
    Some((shape, canon_stmts, canon_actions))
}

#[allow(clippy::too_many_arguments)]
pub(super) fn compile_with(
    ir: IrRef<'_>,
    entity: &Entity,
    instances: u32,
    values: (i64, i64),
    target: Target<'_>,
    rows: u32,
    step: i64,
    named_only: bool,
    collapse: bool,
    bound: Option<Budget>,
) -> Result<Model, Over> {
    // Write summaries: dropped where they set nothing the model reads.
    let resolved = resolve_summaries(ir, entity, target);
    let ir = resolved.as_ref().map_or(ir, IrRef::from);
    // A promise over related rows: its model is the one of the IR rewritten
    // so that the related rows are numbers on the promise's row.
    let lowered;
    let (ir, entity, target, rewritten) = match target {
        Target::Promise(p) if p.rewrites_related() => {
            lowered = super::related::lower(ir, entity, p);
            (
                IrRef::from(&lowered.ir),
                &lowered.entity,
                Target::Promise(&lowered.promise),
                &lowered.related,
            )
        }
        _ => (ir, entity, target, &EMPTY),
    };
    let status_field = entity.status.as_ref().map(|s| s.field.clone());
    // A project with a decimal field has Decimal.js values in its code,
    // which may be NaN whatever the promise names (an input tested with
    // `isFinite`, say). One with none has its Decimal.js tests opaque
    // (`extract::interp`).
    let decimal_project = ir
        .entities
        .iter()
        .any(|e| e.fields.iter().any(|f| f.scale.is_some()));
    let mut decimal = false;
    let mut sliced = Vec::new();
    let (promise, nums, lease, scale) = match target {
        Target::Status => (None, Vec::new(), None, 0),
        Target::Promise(UserPromise {
            name,
            kind,
            rows,
            rule: Rule::Holds(holds),
            ..
        }) => {
            let mut own = BTreeSet::new();
            holds.fields(&mut own);
            let named = if named_only {
                own.clone()
            } else {
                promise_fields(ir, entity, holds)
            };
            let tracked: Vec<_> = entity
                .fields
                .iter()
                .filter(|f| named.contains(&f.name))
                .collect();
            let scale = tracked
                .iter()
                .filter_map(|f| f.scale)
                .max()
                .map_or(0, crate::ir::unit_scale);
            decimal = decimal_project;
            sliced = tracked
                .iter()
                .filter(|f| !own.contains(&f.name))
                .map(|f| f.name.clone())
                .collect();
            let nums = tracked.iter().map(|f| f.name.clone()).collect();
            // The related rows' numbers move with writes the parent's status
            // decides (a reversal only when the payment left PENDING): such
            // a model keeps the status.
            let status_field = status_field
                .clone()
                .filter(|f| named.contains(f) || !rewritten.is_empty());
            // The `ever`s of the expression the model checks, in its unit.
            let holds = in_units(holds, Unit { scale, step });
            let mut evers = Vec::new();
            holds.evers(&mut evers);
            let promise = PromiseModel {
                name: name.clone(),
                kind: *kind,
                rows: rows.clone(),
                holds: Some(holds),
                evers,
                status_field,
            };
            (Some(promise), nums, None, scale)
        }
        // A lease's model keeps the status and every integer field, which
        // the filters that fence a takeover compare with, and the time
        // field last.
        Target::Promise(UserPromise {
            name,
            rule: Rule::Lease(l),
            ..
        }) => {
            let mut nums: Vec<String> = entity.fields.iter().map(|f| f.name.clone()).collect();
            nums.push(l.field.clone());
            let mut thresholds = vec![l.ms];
            for p in ir.processes.iter() {
                waits(&p.body, &l.field, &mut thresholds);
            }
            thresholds.sort_unstable();
            thresholds.dedup();
            let max = thresholds.len() as i64;
            let mut lease = LeaseModel {
                kind: l.kind,
                field: nums.len() - 1,
                now: thresholds.iter().filter(|t| **t <= 0).count() as i64,
                max,
                need: 0,
                thresholds,
            };
            lease.need = lease.level(l.ms);
            let promise = PromiseModel {
                name: name.clone(),
                kind: PromiseKind::Always,
                rows: Vec::new(),
                holds: None,
                evers: Vec::new(),
                status_field: status_field.clone(),
            };
            // The lease's time field holds a level, which NaN must not
            // reach: a lease's model has no NaN (`docs/model.md`, Limits).
            let scale = entity
                .fields
                .iter()
                .filter_map(|f| f.scale)
                .max()
                .map_or(0, crate::ir::unit_scale);
            (Some(promise), nums, Some(lease), scale)
        }
        Target::Refine { name, fields } => {
            let mut own: BTreeSet<String> = fields.iter().cloned().collect();
            if let Some(sf) = &status_field {
                own.insert(sf.clone());
            }
            let named = if named_only {
                own.clone()
            } else {
                refine_fields(ir, entity, fields)
            };
            let tracked: Vec<_> = entity
                .fields
                .iter()
                .filter(|f| named.contains(&f.name))
                .collect();
            let scale = tracked
                .iter()
                .filter_map(|f| f.scale)
                .max()
                .map_or(0, crate::ir::unit_scale);
            decimal = decimal_project;
            sliced = tracked
                .iter()
                .filter(|f| !own.contains(&f.name))
                .map(|f| f.name.clone())
                .collect();
            let nums = tracked.iter().map(|f| f.name.clone()).collect();
            let promise = PromiseModel {
                name: (*name).to_owned(),
                kind: PromiseKind::Always,
                rows: Vec::new(),
                holds: None,
                evers: Vec::new(),
                status_field: status_field.clone(),
            };
            (Some(promise), nums, None, scale)
        }
    };
    // The counts the promise reads, and the outbox whose messages about the
    // row a consumer is fed by: a promise over counts of related rows keeps
    // the messages of an outbox that names the row, and then the status,
    // which decides when a message is written.
    let mut counters: Vec<Counter> = Vec::new();
    if let Target::Promise(UserPromise {
        rule: Rule::Holds(holds),
        ..
    }) = target
    {
        let mut terms = Vec::new();
        holds.counts(&mut terms);
        counters = terms
            .into_iter()
            .map(|t| Counter {
                keyed: matches!(t, Term::Calls { calls } if !calls.matches.is_empty()),
                term: t.clone(),
            })
            .collect();
    }
    let children: Vec<(usize, String, String, String)> = counters
        .iter()
        .enumerate()
        .filter_map(|(i, c)| match &c.term {
            Term::Count { count } => {
                let references = ir
                    .entities
                    .iter()
                    .find(|e| e.name == count.entity)
                    .and_then(|e| e.relations.iter().find(|r| r.field == count.field))
                    .map_or_else(|| "id".to_owned(), |r| r.references.clone());
                Some((i, count.entity.clone(), count.field.clone(), references))
            }
            _ => None,
        })
        .collect();
    let outbox: Option<Outbox> = if children.is_empty() {
        None
    } else {
        ir.processes
            .iter()
            .filter_map(|p| p.delivery.as_ref())
            .find_map(|d| {
                let ob = ir.entities.iter().find(|e| e.name == d.entity)?;
                let rel = ob.relations.iter().find(|r| r.entity == entity.name)?;
                let filters = ir
                    .processes
                    .iter()
                    .filter_map(|p| p.delivery.as_ref())
                    .filter(|o| o.entity == d.entity)
                    .map(|o| o.filter.clone())
                    .collect();
                let mut unique = ob.generated.clone();
                if !unique.contains(&rel.references) {
                    unique.push("id".into());
                }
                Some(Outbox {
                    entity: d.entity.clone(),
                    fk: rel.field.clone(),
                    references: rel.references.clone(),
                    unique,
                    filters,
                })
            })
    };
    // A count changes on steps that write no field the promise names (a
    // create of another row, a call), so what decides them is not in the
    // slice of named fields: the status, which decides most of them, stays.
    let promise = promise.map(|mut p| {
        if !counters.is_empty() && p.status_field.is_none() {
            p.status_field = status_field.clone();
        }
        p
    });
    let status_tracked = match &promise {
        None => true,
        Some(p) => p.status_field.is_some(),
    };
    let states: Vec<String> = if status_tracked {
        entity.states.iter().map(|s| s.name.clone()).collect()
    } else {
        vec![PRESENT.into()]
    };
    let tables = ir
        .transition_tables
        .iter()
        .filter(|t| t.entity == entity.name && promise.is_none())
        .map(|t| {
            t.predecessors
                .iter()
                .map(|(to, from)| (to.clone(), from.iter().cloned().collect()))
                .collect()
        })
        .collect();
    let rows = match target {
        Target::Promise(p) if p.rows.len() == 2 => rows.max(2),
        _ => 1,
    };
    // The relations a model of several rows tracks: those the promise names,
    // and those an exact read of the entity filters on.
    let refs: Vec<String> = if rows > 1 {
        let mut named = BTreeSet::new();
        if let Target::Promise(p) = target {
            p.fields(&mut named);
        }
        for process in ir.processes.iter() {
            exact_read_fields(&process.body, &entity.name, &mut named);
        }
        entity
            .relations
            .iter()
            .filter(|r| named.contains(&r.field))
            .map(|r| r.field.clone())
            .collect()
    } else {
        Vec::new()
    };
    let mut mutable = BTreeSet::new();
    for process in ir.processes.iter() {
        mutated(&process.body, &mut mutable);
    }
    let mut keys = Vec::new();
    let mut shared = Shared::default();
    let mut procs = Vec::new();
    let enums: BTreeMap<String, Vec<String>> = entity
        .fields
        .iter()
        .filter(|f| !f.values.is_empty() && nums.contains(&f.name))
        .map(|f| (f.name.clone(), f.values.clone()))
        .collect();
    // Code the extractor cannot follow may give any field a value: then no
    // field waits for a write (the extractor leaves `set_later` empty there,
    // and a hand-written IR is held to the same rule).
    let havoc = ir.processes.iter().any(|p| {
        any_op(
            &p.body,
            &|op| matches!(op, Op::Havoc { entity: e, .. } if *e == entity.name),
        )
    });
    let set_later: Vec<String> = if havoc {
        Vec::new()
    } else {
        entity.set_later.clone()
    };
    // A provider acts once per row; the model of several rows holds no
    // phantom state per row, so there what it says is any value, as if
    // nothing were declared.
    let providers: Vec<&Provider> = ir
        .providers
        .iter()
        .filter(|p| p.entity == entity.name && rows == 1)
        .collect();
    let read = match target {
        Target::Promise(p) => {
            let mut read = BTreeSet::new();
            if let Rule::Holds(holds) = &p.rule {
                holds.providers(&mut read);
            }
            read
        }
        Target::Status | Target::Refine { .. } => BTreeSet::new(),
    };
    // The related row a promise reads (`j.queue.status`).
    let parent = match target {
        Target::Promise(UserPromise {
            rule: Rule::Holds(holds),
            ..
        }) => holds.vias().into_iter().next().and_then(|fk| {
            let rel = entity.relations.iter().find(|r| r.field == fk)?;
            let other = ir.entities.iter().find(|e| e.name == rel.entity)?;
            Some(ParentModel {
                entity: other.name.clone(),
                fk,
                states: other.states.iter().map(|s| s.name.clone()).collect(),
                starts_absent: ir.processes.iter().any(|p| {
                    any_op(&p.body, &|op| {
                        matches!(
                            op,
                            Op::Havoc { entity: e, .. } | Op::Create { entity: e, .. } if *e == other.name
                        )
                    })
                }),
                default: other.default.clone(),
            })
        }),
        Target::Status | Target::Refine { .. } => None,
        Target::Promise(_) => None,
    };
    let mode = Mode {
        promise: promise.is_some(),
        status: status_tracked,
        nums: &nums,
        unit: Unit { scale, step },
        refs: &refs,
        multi: rows > 1,
        enums: &enums,
        set_later: &set_later,
        lease: lease.as_ref(),
        providers: &providers,
        rewritten,
        parent: parent.as_ref(),
        counters: &counters,
        children: &children,
        outbox: outbox.as_ref(),
        bound,
    };
    // A havoc may take a lease for the run it is in: a lease's model
    // collapses nothing.
    let mut collapsing = (collapse && lease.is_none()).then(Collapse::default);
    for (i, process) in ir.processes.iter().enumerate() {
        let mut c = ProcCompiler::new(
            ir.entities,
            entity,
            &states,
            &mut keys,
            &mut shared,
            &mutable,
            mode,
        );
        c.delivery = process
            .delivery
            .as_ref()
            .filter(|d| outbox.as_ref().is_some_and(|o| o.entity == d.entity));
        c.index(&process.body, None);
        if let Some(proc) = c.finish(i + 1, process)? {
            match &mut collapsing {
                Some(collapse) => collapse.push(&mut procs, proc),
                None => procs.push(proc),
            }
        }
    }
    let mut collapsed = collapsing.map_or_else(Vec::new, |c| c.finish(&mut procs));
    // Like the collapse, only for `check` (a trace of `conform` names every
    // statement it ran).
    let havoc = (collapse
        && lease.is_none()
        && rows == 1
        && parent.is_none()
        && counters.is_empty()
        && subsumable(&procs))
    .then(|| subsume(&mut procs, &mut collapsed))
    .flatten();
    let has_rewritten = procs.iter().flat_map(|p| &p.stmts).any(|s| {
        matches!(
            s.kind,
            StmtKind::Write {
                rewritten: true,
                ..
            } | StmtKind::Read {
                rewritten: true,
                ..
            }
        )
    });
    if collapse {
        let opts = ReduceOpts {
            promise: promise.is_some(),
            has_lease: lease.is_some(),
            decimal,
            can_merge_locked: rows == 1
                && parent.is_none()
                && lease.is_none()
                && counters.is_empty()
                && providers.is_empty()
                && !has_rewritten,
        };
        for proc in &mut procs {
            reduce_proc(proc, &states, opts);
        }
    }
    // A provider is in the model when the promise reads what it did, or
    // when a step hears from it honestly about the tracked row. Otherwise
    // what it says is any value, which needs no state.
    let mut heard = BTreeSet::new();
    for proc in &procs {
        for action in &proc.actions {
            for m in &action.micro {
                if let Micro::Hear {
                    from: Heard::Callback { provider } | Heard::Answer { provider },
                    ..
                } = m
                {
                    heard.insert(provider.clone());
                }
            }
        }
    }
    let providers: Vec<ModelProvider> = providers
        .iter()
        .filter(|p| read.contains(&p.name) || heard.contains(&p.name))
        .map(|p| ModelProvider {
            name: p.name.clone(),
            outcomes: p.outcomes.clone(),
            at: p.at.clone(),
        })
        .collect();
    let all_stmts = || procs.iter().flat_map(|p| p.stmts.iter());
    let live_stmts = || {
        procs.iter().flat_map(move |p| {
            let live: Option<BTreeSet<usize>> = collapse.then(|| {
                let mut set = BTreeSet::new();
                for a in &p.actions {
                    set.insert(a.stmt);
                    for m in &a.micro {
                        if let Micro::Run { stmt, .. } = m {
                            set.insert(*stmt);
                        }
                    }
                }
                set
            });
            p.stmts
                .iter()
                .enumerate()
                .filter(move |(i, _)| live.as_ref().is_none_or(|s| s.contains(i)))
                .map(|(_, s)| s)
        })
    };
    // Whether some statement claims a delivered message's id, and whether
    // some statement writes or reads messages.
    let marks_or_msgs = (
        live_stmts().any(|s| matches!(s.kind, StmtKind::Claim { .. })),
        live_stmts().any(|s| {
            matches!(
                s.kind,
                StmtKind::Message | StmtKind::MsgHavoc | StmtKind::Claim { .. }
            )
        }) || procs.iter().any(|p| {
            p.actions.iter().any(|a| {
                a.micro.iter().any(|m| {
                    matches!(
                        m,
                        Micro::Hear {
                            from: Heard::Delivered,
                            ..
                        }
                    )
                })
            })
        }),
    );
    let has_tx = live_stmts().any(|s| s.in_tx) && !(collapse && all_txs_single_step(&procs));
    let has_atomic = has_tx && live_stmts().any(|s| s.atomic);
    let has_born = live_stmts().any(|s| s.needs_born);
    let has_inputs = procs
        .iter()
        .any(|p| p.fields.iter().any(|f| f.kind == FieldKind::Input));
    let starts_absent = havoc.is_some()
        || all_stmts()
            .any(|s| !s.parent && matches!(s.kind, StmtKind::Create { .. } | StmtKind::Havoc));
    let used: BTreeSet<usize> = live_stmts().filter_map(|s| s.needs_set).collect();
    // Only the fields some statement finds the row by are kept; renumber.
    let renumber: BTreeMap<usize, usize> = used.iter().enumerate().map(|(n, o)| (*o, n)).collect();
    let set_later: Vec<String> = used.iter().map(|i| set_later[*i].clone()).collect();
    let refine = matches!(target, Target::Refine { .. });
    let single_active_run = collapse
        && !refine
        && havoc.is_some()
        && providers.is_empty()
        && !has_rewritten
        && set_later.is_empty()
        && procs.iter().any(|p| !p.is_stateless(lease.is_some()));
    for proc in &mut procs {
        for stmt in &mut proc.stmts {
            stmt.needs_set = stmt.needs_set.and_then(|i| renumber.get(&i).copied());
            if let StmtKind::Write { sets, .. } = &mut stmt.kind {
                *sets = sets
                    .iter()
                    .filter_map(|i| renumber.get(i).copied())
                    .collect();
            }
        }
    }
    let terminal = if promise.is_none() {
        entity.terminal.iter().cloned().collect()
    } else {
        BTreeSet::new()
    };
    // Every literal a test, filter or value compares with, and one past it,
    // must be in the range, or a branch of the code (or the edge of the
    // promise) is never reached.
    let (values, beyond) = match &promise {
        None => (values, Vec::new()),
        Some(p) => {
            let mut lits = Vec::new();
            if let Some(holds) = &p.holds {
                promise_ints(holds, &mut lits);
            }
            // Every level of the lease's time field.
            if let Some(l) = &lease {
                lits.extend([0, l.max]);
            }
            for proc in &procs {
                proc_ints(proc, &mut lits);
            }
            // Every value of a tracked enum field.
            for values in enums.values() {
                lits.extend([0, values.len().saturating_sub(1) as i64]);
            }
            widen(values, &lits)
        }
    };
    let off_grid = if promise.is_some() {
        off_grid(ir, Unit { scale, step })
    } else {
        Vec::new()
    };
    Ok(Model {
        entity: entity.name.clone(),
        promise,
        off_grid,
        lease,
        nums,
        sliced,
        values,
        follow: values,
        beyond,
        scale,
        step,
        decimal,
        has_inputs,
        terminal,
        tables,
        starts_absent,
        has_tx,
        has_atomic,
        has_born,
        set_later,
        enums,
        keys: keys.into_iter().map(|(_, label)| label).collect(),
        instances,
        procs,
        states,
        rows,
        refs,
        ref_fns: shared.ref_fns,
        vlocks: shared.vlocks,
        slot_keys: shared.slot_keys,
        symmetry: false,
        providers,
        parent,
        cap: values.1.max(1) + 1,
        msgs: if outbox.is_some() && marks_or_msgs.1 {
            instances
        } else {
            0
        },
        marks: marks_or_msgs.0,
        counters,
        collapsed,
        havoc,
        single_active_run,
        refine,
    })
}

/// Whether every havoc of the row in `procs` can run as one step of the
/// model ([`HavocStep`]), the model already being of one row, with no lease,
/// related row or counts. Each havoc then makes one choice, the row's new
/// status and tracked values: no row among several, no lease holder, no
/// count, and no connection to write through, since none is in a
/// transaction. None is in a loop: the walk past a havoc there may come back
/// to the loop's head, where it stops, so a run would lose the iteration
/// the havoc was in. The rest of a havoc's step reads nothing shared (no
/// provider's word, no transaction end after it), so the run may take that
/// rest earlier, in the step that goes past the havoc. A havoc outside a
/// transaction meets only what a run holds that the havoc step meets too:
/// it waits for the row lock to be free and runs in no other run's atomic
/// step.
fn subsumable(procs: &[Proc]) -> bool {
    let plain = procs.iter().flat_map(|p| &p.stmts).all(|s| match s.kind {
        StmtKind::Havoc => !s.in_tx && !s.parent && !s.in_loop,
        StmtKind::CountHavoc { .. } | StmtKind::MsgHavoc => false,
        _ => true,
    });
    let shared_after = |p: &Proc, a: &Action| {
        a.micro
            .iter()
            .skip_while(|m| {
                !matches!(m, Micro::Run { stmt, .. } if matches!(p.stmts[*stmt].kind, StmtKind::Havoc))
            })
            .any(|m| match m {
                Micro::Hear { from, .. } => !matches!(from, Heard::Any { .. }),
                Micro::TxEnd { .. } | Micro::Pause => true,
                _ => false,
            })
    };
    plain
        && procs
            .iter()
            .all(|p| !p.actions.iter().any(|a| shared_after(p, a)))
}

/// Takes every havoc of the row out of the runs ([`HavocStep`]): the steps
/// that run one, and the steps that stop before one. What is left of each
/// run are the paths that go past its havocs, which every run already had
/// (a havoc may do nothing: `ProcCompiler::walk`). A process left with only
/// reads, none in an atomic step, changes nothing and is dropped, with the
/// havoc-only processes it ran for. `None` when no run took a step at a havoc.
fn subsume(procs: &mut Vec<Proc>, collapsed: &mut Vec<(usize, String)>) -> Option<HavocStep> {
    let is_havoc = |s: &Stmt| matches!(s.kind, StmtKind::Havoc);
    let mut places = Vec::new();
    let mut dropped = Vec::new();
    procs.retain_mut(|proc| {
        let ran: BTreeSet<usize> = proc
            .actions
            .iter()
            .map(|a| a.stmt)
            .filter(|i| is_havoc(&proc.stmts[*i]))
            .collect();
        if ran.is_empty() {
            return true;
        }
        for &i in &ran {
            let s = &proc.stmts[i];
            if s.places.is_empty() {
                places.push(Place {
                    process: proc.id.clone(),
                    at: s.at.clone(),
                    via: s.via.clone(),
                });
            } else {
                places.extend(s.places.iter().cloned());
            }
        }
        // A step from a node runs that node's statement: the nodes before
        // a havoc are the `from` of the steps that run one.
        let before: BTreeSet<usize> = proc
            .actions
            .iter()
            .filter(|a| ran.contains(&a.stmt))
            .filter_map(|a| a.from)
            .collect();
        let stmts = &proc.stmts;
        proc.actions
            .retain(|a| !is_havoc(&stmts[a.stmt]) && a.to.is_none_or(|t| !before.contains(&t)));
        // A read holds no lock; one in a `Serializable` transaction stops
        // every other run.
        let changes = proc.actions.iter().any(|a| {
            let s = &stmts[a.stmt];
            s.atomic || !matches!(s.kind, StmtKind::Read { .. } | StmtKind::ReadMany { .. })
        });
        if !changes {
            dropped.push((proc.pid, proc.id.clone()));
        }
        changes
    });
    if places.is_empty() {
        return None;
    }
    // A havoc-only process ran for others; all of them are dropped with it.
    dropped.append(collapsed);
    dropped.sort();
    Some(HavocStep { places, dropped })
}

static EMPTY: BTreeSet<Loc> = BTreeSet::new();

/// What the processes of one model share besides advisory keys.
#[derive(Default)]
pub(super) struct Shared {
    pub(super) ref_fns: Vec<(String, String)>,
    pub(super) vlocks: Vec<String>,
    pub(super) slot_keys: BTreeSet<usize>,
}
