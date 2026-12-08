//! Milestone M2: from the IR to a TLA+ model per entity, a model checker run
//! on it, and a verdict per promise with counterexamples in the code's words.
//! M3 checks an entity again only when its [`Slice`] changed.
//!
//! `docs/model.md` describes the model and why it keeps the contract.

mod guarded;
pub mod model;
pub mod refine;
mod related;
pub mod report;
pub(crate) mod run;
pub mod sarif;
mod scope;
pub(crate) mod tla;
mod value;

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};
use std::{env, fs};

use miette::{Report as Error, miette};

pub use report::{
    EntityReport, Finding, Promise, RefinementFinding, RefinementReport, RefinementViolationKind,
    Report, UserReport, Verdict,
};
pub use run::Checker;
pub use scope::{Pattern, Scope, TriggerKind, validate_scopes};

use crate::ir::{
    Entity, Ir, Key, KeyPart, Lock, Op, Process, Provider, Rule, Term, TransitionTable, UserPromise,
};
use model::Target;

/// Concurrent runs of each process when `anabasis.toml` does not say.
pub const DEFAULT_INSTANCES: u32 = 2;
/// The range of values when `anabasis.toml` does not say.
pub const DEFAULT_VALUES: (i64, i64) = (-2, 2);
/// Rows of the entity in the model of a promise over two rows, when
/// `anabasis.toml` does not say.
pub const DEFAULT_ROWS: u32 = 2;
/// Whether the checker treats runs and rows as interchangeable, when
/// `anabasis.toml` does not say.
pub const DEFAULT_SYMMETRY: bool = true;
/// How many times a user promise's model is refined before a violation that
/// depends on the range is reported as it is.
pub const MAX_REFINEMENTS: usize = 3;

/// How far each model may go, and what `check` exits with when one goes
/// further (`[check.budget]` in `anabasis.toml`). The defaults fit a CI job
/// of two minutes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Budget {
    /// Wall time of one model, every checker run and refinement in it.
    pub seconds: u64,
    /// Wall time of the whole check: a model that starts later than this
    /// has no time left and is too large.
    pub total: u64,
    /// Distinct states of one checker run.
    pub states: u64,
    /// The exit code of `check` when a model is too large and no promise
    /// fails.
    pub exit: u8,
}

impl Budget {
    /// An hour for each model and for the check: for tests of verdicts,
    /// which run many models at once and are not about speed.
    pub const HOUR: Budget = Budget {
        seconds: 3600,
        total: 3600,
        states: 5_000_000,
        exit: 3,
    };
}

impl Default for Budget {
    fn default() -> Budget {
        Budget {
            seconds: 60,
            total: 100,
            states: 5_000_000,
            exit: 3,
        }
    }
}

#[derive(Debug, Clone)]
pub struct Options {
    pub checker: Checker,
    pub instances: u32,
    /// The range numeric values and inputs take in user promises' models.
    pub values: (i64, i64),
    /// Rows of the entity in the model of a promise over two rows.
    pub rows: u32,
    /// Let the checker treat the runs of a process, and the rows, as
    /// interchangeable.
    pub symmetry: bool,
    pub budget: Budget,
    /// The entry points the check is about (`[scope]` in `anabasis.toml`).
    pub scope: Scope,
    /// Optional per-entity scopes (`[entities.<Name>] scope = ...`), each
    /// overriding `scope` for slices targeting that entity (#230).
    pub entity_scopes: BTreeMap<String, Scope>,
    /// Where to keep the generated `.tla` and `.cfg`; a temporary directory
    /// that is removed afterwards when `None`.
    pub out: Option<PathBuf>,
}

impl Options {
    /// Effective scope for slices targeting `entity`: the per-entity
    /// `[entities.<Name>] scope` when configured, else the global `[scope]`.
    pub fn scope_for(&self, entity: &str) -> &Scope {
        self.entity_scopes.get(entity).unwrap_or(&self.scope)
    }
}

impl Checker {
    /// everystate, built into anabasis (`crates/everystate`).
    pub fn everystate() -> Checker {
        Checker::Everystate
    }

    /// TLC from the `tla2tools.jar` in `ANABASIS_TLC_JAR`, run by
    /// `ANABASIS_JAVA`, else `$JAVA_HOME/bin/java`, else `java`.
    pub fn tlc() -> Result<Checker, Error> {
        let jar = env::var_os("ANABASIS_TLC_JAR")
            .map(PathBuf::from)
            .ok_or_else(|| miette!("set ANABASIS_TLC_JAR to the path of tla2tools.jar"))?;
        let java = env::var_os("ANABASIS_JAVA")
            .map(PathBuf::from)
            .or_else(|| env::var_os("JAVA_HOME").map(|h| Path::new(&h).join("bin/java")))
            .unwrap_or_else(|| "java".into());
        Ok(Checker::Tlc { java, jar })
    }
}

/// Checks every promise on every entity of `ir`.
pub fn check(ir: &Ir, opts: &Options) -> Result<Report, Error> {
    Ok(check_since(ir, opts, &Baseline::default())?.report)
}

/// Everything one check reads. For the built-in promises of an entity: the
/// entity, its transition tables, the processes its model keeps, the
/// processes with a statement on it, and the bound on concurrent runs. For a
/// user promise: the promise, its entity, the processes its model keeps, the
/// bound on concurrent runs and the range of values. The check runs on the
/// slice alone, so two equal slices get the same report from the same
/// checker: a slice that did not change needs no new check.
///
/// Kept processes are shared across slices built from the same IR via [`Arc`]
/// so large IRs are not cloned whole into every slice (#110); [`Slice::ir`]
/// and [`Slice::processes`] materialize an [`Ir`] only on demand for callers
/// outside `check`.
#[derive(Debug)]
pub struct Slice {
    ir_version: u32,
    entities: Vec<Entity>,
    processes: Vec<Arc<Process>>,
    transition_tables: Vec<TransitionTable>,
    promises: Vec<UserPromise>,
    providers: Vec<Provider>,
    instances: u32,
    /// For a user promise only.
    values: Option<(i64, i64)>,
    /// Rows of the entity, for a promise over two rows; 1 otherwise.
    rows: u32,
    symmetry: bool,
    /// The budget's limits (seconds, total, states): a model over one budget
    /// may fit another, or a pass under one may be over another.
    budget: (u64, u64, u64),
    /// With a declared scope: the processes it left out that this slice
    /// would otherwise keep, which the report names. `None` with no scope.
    excluded: Option<Vec<report::Excluded>>,
    /// Building the model that decides what the slice keeps went over the
    /// budget: the slice keeps every process with a statement on the
    /// entity, and its check is too large without building it again.
    over: Option<run::Over>,
    /// Lazily materialized [`Ir`] for [`Slice::ir`] and [`Slice::processes`].
    materialized: OnceLock<Ir>,
}

impl Clone for Slice {
    fn clone(&self) -> Self {
        Slice {
            ir_version: self.ir_version,
            entities: self.entities.clone(),
            processes: self.processes.clone(),
            transition_tables: self.transition_tables.clone(),
            promises: self.promises.clone(),
            providers: self.providers.clone(),
            instances: self.instances,
            values: self.values,
            rows: self.rows,
            symmetry: self.symmetry,
            budget: self.budget,
            excluded: self.excluded.clone(),
            over: self.over,
            materialized: OnceLock::new(),
        }
    }
}

impl PartialEq for Slice {
    fn eq(&self, other: &Self) -> bool {
        self.ir_version == other.ir_version
            && self.instances == other.instances
            && self.values == other.values
            && self.rows == other.rows
            && self.symmetry == other.symmetry
            && self.budget == other.budget
            && self.over == other.over
            && self.entities == other.entities
            && self.transition_tables == other.transition_tables
            && self.promises == other.promises
            && self.providers == other.providers
            && self.excluded == other.excluded
            && self.processes.len() == other.processes.len()
            && self
                .processes
                .iter()
                .zip(&other.processes)
                .all(|(a, b)| Arc::ptr_eq(a, b) || a == b)
    }
}

impl Slice {
    /// The slice checked under `budget`.
    pub fn budgeted(self, budget: &Budget) -> Slice {
        Slice {
            budget: (budget.seconds, budget.total, budget.states),
            materialized: OnceLock::new(),
            ..self
        }
    }

    pub fn entity(&self) -> &Entity {
        &self.entities[0]
    }

    /// The user promise the slice is for; `None` for the built-in ones.
    pub fn promise(&self) -> Option<&UserPromise> {
        self.promises.first()
    }

    /// What tells slices apart: the entity, or `Entity: promise`.
    pub fn key(&self) -> String {
        match self.promise() {
            None => self.entity().name.clone(),
            Some(p) => format!("{}: {}", self.entity().name, p.name),
        }
    }

    /// The IR the slice holds.
    pub fn ir(&self) -> &Ir {
        self.materialized.get_or_init(|| Ir {
            ir: self.ir_version,
            entities: self.entities.clone(),
            processes: self.processes.iter().map(|p| (**p).clone()).collect(),
            transition_tables: self.transition_tables.clone(),
            promises: self.promises.clone(),
            providers: self.providers.clone(),
            assumptions: Vec::new(),
            uncovered: Vec::new(),
        })
    }

    fn ir_ref(&self) -> model::IrRef<'_> {
        model::IrRef {
            ir: self.ir_version,
            entities: &self.entities,
            processes: model::Processes::Shared(&self.processes),
            transition_tables: &self.transition_tables,
            promises: &self.promises,
            providers: &self.providers,
        }
    }

    pub fn instances(&self) -> u32 {
        self.instances
    }

    /// The range of values, for a user promise.
    pub fn values(&self) -> Option<(i64, i64)> {
        self.values
    }

    /// The processes the model keeps.
    pub fn processes(&self) -> &[crate::ir::Process] {
        &self.ir().processes
    }

    /// Rows of the entity in the model: more than one for a promise over
    /// two rows.
    pub fn rows(&self) -> u32 {
        self.rows
    }

    /// With a declared scope: the processes out of it that the slice would
    /// otherwise keep. `None` with no scope.
    pub fn excluded(&self) -> Option<&[report::Excluded]> {
        self.excluded.as_deref()
    }
}

/// The slice of every entity with a status (in the IR's order), then of
/// every user promise (in the promises file's order), with the default
/// row bound and symmetry.
pub fn slices(ir: &Ir, instances: u32, values: (i64, i64)) -> Vec<Slice> {
    slices_with(
        ir,
        instances,
        values,
        DEFAULT_ROWS,
        DEFAULT_SYMMETRY,
        &Scope::default(),
    )
}

/// [`slices`] with a row bound, a choice of symmetry and a scope.
pub fn slices_with(
    ir: &Ir,
    instances: u32,
    values: (i64, i64),
    rows: u32,
    symmetry: bool,
    scope: &Scope,
) -> Vec<Slice> {
    slices_with_scopes(
        ir,
        instances,
        values,
        rows,
        symmetry,
        scope,
        &BTreeMap::new(),
    )
}

/// [`slices_with`] with optional per-entity scope overrides (#230).
pub fn slices_with_scopes(
    ir: &Ir,
    instances: u32,
    values: (i64, i64),
    rows: u32,
    symmetry: bool,
    scope: &Scope,
    entity_scopes: &BTreeMap<String, Scope>,
) -> Vec<Slice> {
    slices_of(
        ir,
        instances,
        values,
        rows,
        symmetry,
        scope,
        entity_scopes,
        &|_| true,
        None,
    )
}

/// [`slices_with`] under `budget`: building a model that would go over it
/// leaves a slice that is too large, never a hang (the base of
/// `check --changed`).
pub fn slices_budgeted(
    ir: &Ir,
    instances: u32,
    values: (i64, i64),
    rows: u32,
    symmetry: bool,
    scope: &Scope,
    budget: &Budget,
) -> Vec<Slice> {
    slices_budgeted_with_scopes(
        ir,
        instances,
        values,
        rows,
        symmetry,
        scope,
        &BTreeMap::new(),
        budget,
    )
}

/// [`slices_budgeted`] with optional per-entity scope overrides (#230).
#[allow(clippy::too_many_arguments)]
pub fn slices_budgeted_with_scopes(
    ir: &Ir,
    instances: u32,
    values: (i64, i64),
    rows: u32,
    symmetry: bool,
    scope: &Scope,
    entity_scopes: &BTreeMap<String, Scope>,
    budget: &Budget,
) -> Vec<Slice> {
    let end = Instant::now() + Duration::from_secs(budget.total);
    slices_of(
        ir,
        instances,
        values,
        rows,
        symmetry,
        scope,
        entity_scopes,
        &|_| true,
        Some((budget, end)),
    )
    .into_iter()
    .map(|s| s.budgeted(budget))
    .collect()
}

/// The entity and [`Slice::key`] of every slice of `ir`, in [`slices`]'
/// order, without building them.
pub(crate) fn slice_keys(ir: &Ir) -> Vec<(&str, String)> {
    let entities = ir
        .entities
        .iter()
        .filter(|e| e.status.is_some())
        .map(|e| (e.name.as_str(), e.name.clone()));
    let promises = ir
        .promises
        .iter()
        .filter(|p| ir.entities.iter().any(|e| e.name == p.entity))
        .map(|p| (p.entity.as_str(), format!("{}: {}", p.entity, p.name)));
    entities.chain(promises).collect()
}

/// [`slices_with`], only for the entities `keep` selects: the others are
/// never compiled. With a scope, the slices of the processes in it alone,
/// each with the processes out of it that it could keep ([`excluded`]).
/// With a budget (and the whole check's end), building the model that
/// decides what a slice keeps stays inside it.
#[allow(clippy::too_many_arguments)]
fn slices_of(
    ir: &Ir,
    instances: u32,
    values: (i64, i64),
    rows: u32,
    symmetry: bool,
    scope: &Scope,
    entity_scopes: &BTreeMap<String, Scope>,
    keep: &dyn Fn(&str) -> bool,
    budget: Option<(&Budget, Instant)>,
) -> Vec<Slice> {
    if entity_scopes.is_empty() {
        if scope.is_empty() {
            let mut pool = ProcessPool::from_slice(&ir.processes);
            return unscoped_slices(
                ir.ir,
                &ir.entities,
                &mut pool,
                &ir.transition_tables,
                &ir.promises,
                &ir.providers,
                instances,
                values,
                rows,
                symmetry,
                keep,
                true,
                budget,
            );
        }
        let (entities, shared) = scope.apply_shared(ir);
        let mut pool = ProcessPool::Shared(shared);
        return unscoped_slices(
            ir.ir,
            &entities,
            &mut pool,
            &ir.transition_tables,
            &ir.promises,
            &ir.providers,
            instances,
            values,
            rows,
            symmetry,
            keep,
            true,
            budget,
        )
        .into_iter()
        .map(|mut slice| {
            slice.excluded = Some(excluded(ir, &slice, scope));
            slice
        })
        .collect();
    }

    // Per-entity scopes (#230): cache each distinct scope's applied entities
    // and process pool, then build status slices in `ir.entities` order and
    // user-promise slices in `ir.promises` order.
    enum ScopedPool<'a> {
        Unscoped(ProcessPool<'a>),
        Scoped(Vec<Entity>, ProcessPool<'a>),
    }
    impl<'a> ScopedPool<'a> {
        fn build(ir: &'a Ir, s: &Scope) -> Self {
            if s.is_empty() {
                ScopedPool::Unscoped(ProcessPool::from_slice(&ir.processes))
            } else {
                let (entities, shared) = s.apply_shared(ir);
                ScopedPool::Scoped(entities, ProcessPool::Shared(shared))
            }
        }
        fn parts<'b>(
            &'b mut self,
            fallback: &'b [Entity],
        ) -> (&'b [Entity], &'b mut ProcessPool<'a>) {
            match self {
                ScopedPool::Unscoped(pool) => (fallback, pool),
                ScopedPool::Scoped(entities, pool) => (entities.as_slice(), pool),
            }
        }
    }

    let mut default_pool: Option<ScopedPool<'_>> = None;
    let mut per_entity_pools: BTreeMap<&str, ScopedPool<'_>> = BTreeMap::new();
    let mut out = Vec::new();

    for entity in ir
        .entities
        .iter()
        .filter(|e| e.status.is_some() && keep(&e.name))
    {
        let eff = entity_scopes.get(&entity.name).unwrap_or(scope);
        let scoped = if let Some(es) = entity_scopes.get(&entity.name) {
            per_entity_pools
                .entry(entity.name.as_str())
                .or_insert_with(|| ScopedPool::build(ir, es))
        } else {
            default_pool.get_or_insert_with(|| ScopedPool::build(ir, scope))
        };
        let (ir_entities, pool) = scoped.parts(&ir.entities);
        let mut built = unscoped_slices(
            ir.ir,
            ir_entities,
            pool,
            &ir.transition_tables,
            &[],
            &ir.providers,
            instances,
            values,
            rows,
            symmetry,
            &|name| name == entity.name,
            true,
            budget,
        );
        if !eff.is_empty() {
            for slice in &mut built {
                slice.excluded = Some(excluded(ir, slice, eff));
            }
        }
        out.extend(built);
    }

    for promise in ir.promises.iter().filter(|p| keep(&p.entity)) {
        let eff = entity_scopes.get(&promise.entity).unwrap_or(scope);
        let scoped = if let Some(es) = entity_scopes.get(&promise.entity) {
            per_entity_pools
                .entry(promise.entity.as_str())
                .or_insert_with(|| ScopedPool::build(ir, es))
        } else {
            default_pool.get_or_insert_with(|| ScopedPool::build(ir, scope))
        };
        let (ir_entities, pool) = scoped.parts(&ir.entities);
        let single_promise = [promise.clone()];
        let mut built = unscoped_slices(
            ir.ir,
            ir_entities,
            pool,
            &ir.transition_tables,
            &single_promise,
            &ir.providers,
            instances,
            values,
            rows,
            symmetry,
            &|name| name == promise.entity,
            false,
            budget,
        );
        if !eff.is_empty() {
            for slice in &mut built {
                slice.excluded = Some(excluded(ir, slice, eff));
            }
        }
        out.extend(built);
    }

    out
}

/// Cache of shared `Arc<Process>` handles built on demand while slicing an IR:
/// a process kept by several slices is cloned at most once.
enum ProcessPool<'a> {
    Lazy {
        source: &'a [Process],
        shared: Vec<Option<Arc<Process>>>,
    },
    Shared(Vec<Arc<Process>>),
}

impl<'a> ProcessPool<'a> {
    fn from_slice(source: &'a [Process]) -> Self {
        ProcessPool::Lazy {
            source,
            shared: vec![None; source.len()],
        }
    }

    fn as_processes(&self) -> model::Processes<'_> {
        match self {
            ProcessPool::Lazy { source, .. } => model::Processes::Plain(source),
            ProcessPool::Shared(shared) => model::Processes::Shared(shared),
        }
    }

    fn share(&mut self, i: usize) -> Arc<Process> {
        match self {
            ProcessPool::Lazy { source, shared } => shared[i]
                .get_or_insert_with(|| Arc::new(source[i].clone()))
                .clone(),
            ProcessPool::Shared(shared) => shared[i].clone(),
        }
    }
}

/// The processes out of `scope` that `slice` could keep were they in it:
/// those with a statement on an entity the slice holds or on an outbox
/// whose rows it counts (the scope may leave out its consumer), a write
/// whose filter reads a row of one, or a run fed by that outbox; a lock on a key
/// whose rows are all of those entities (a constant key included); and,
/// for a promise that counts calls, a call. Read off each process's own
/// statements, with no model built: it may list a process the model would
/// not keep, never leave out one it would.
fn excluded(ir: &Ir, slice: &Slice, scope: &Scope) -> Vec<report::Excluded> {
    let mut entities: Vec<&str> = slice.entities.iter().map(|e| e.name.as_str()).collect();
    let mut counts_calls = false;
    // A promise that reads a related row (`via`) already holds every entity
    // its relations reach ([`unscoped_slices`]).
    if let Some(UserPromise {
        rule: Rule::Holds(holds),
        ..
    }) = slice.promise()
    {
        let mut terms = Vec::new();
        holds.counts(&mut terms);
        counts_calls = terms.iter().any(|t| matches!(t, Term::Calls { .. }));
        if terms.iter().any(|t| matches!(t, Term::Count { .. })) {
            entities.extend(
                ir.processes
                    .iter()
                    .filter_map(|p| p.delivery.as_ref())
                    .map(|d| d.entity.as_str()),
            );
        }
    }
    let keeps = |ops: &[Op]| {
        entities.iter().any(|e| names(ops, e))
            || any_op(ops, &|op| match op {
                Op::Lock {
                    lock:
                        Lock::Key {
                            key: Key::Known { parts, .. },
                        },
                    ..
                } => parts.iter().all(|part| match part {
                    KeyPart::Row { row, .. } => entities.contains(&row.as_str()),
                    KeyPart::Text(_) => true,
                }),
                Op::Call { .. } => counts_calls,
                // A write of another entity whose filter reads a row of
                // these (`queue: { status: ACTIVE }`).
                Op::Write { related, .. } => related
                    .iter()
                    .any(|r| entities.contains(&r.entity.as_str())),
                _ => false,
            })
    };
    ir.processes
        .iter()
        // A consumer fed by an outbox the slice holds runs for its messages,
        // and may mark them (a claim on a table of its own).
        .filter(|p| {
            !scope.admits(p)
                && (keeps(&p.body)
                    || p.delivery
                        .as_ref()
                        .is_some_and(|d| entities.contains(&d.entity.as_str())))
        })
        .map(|p| report::Excluded {
            process: p.id.clone(),
            trigger: p.trigger.clone(),
            at: p.at.clone(),
            writes: entities.iter().any(|e| writes(&p.body, e)),
        })
        .collect()
}

/// Whether `f` holds for some statement in `ops`, nested ones included.
/// Every operation is named, so one with a body that is not walked does
/// not compile.
fn any_op(ops: &[Op], f: &dyn Fn(&Op) -> bool) -> bool {
    ops.iter().any(|op| {
        f(op)
            || match op {
                Op::Transaction { body, .. }
                | Op::ForEach { body, .. }
                | Op::Block { body, .. } => any_op(body, f),
                Op::If {
                    then, otherwise, ..
                } => any_op(then, f) || any_op(otherwise, f),
                Op::Create { .. }
                | Op::Read { .. }
                | Op::ReadMany { .. }
                | Op::Write { .. }
                | Op::Aggregate { .. }
                | Op::Havoc { .. }
                | Op::Lock { .. }
                | Op::Claim { .. }
                | Op::Throw { .. }
                | Op::Leave { .. }
                | Op::Ask { .. }
                | Op::Call { .. } => false,
            }
    })
}

/// The slices of every process in `pool`, sharing kept processes via [`Arc`].
#[allow(clippy::too_many_arguments)]
fn unscoped_slices(
    ir_version: u32,
    ir_entities: &[Entity],
    pool: &mut ProcessPool<'_>,
    transition_tables: &[TransitionTable],
    ir_promises: &[UserPromise],
    ir_providers: &[Provider],
    instances: u32,
    values: (i64, i64),
    rows: u32,
    symmetry: bool,
    keep: &dyn Fn(&str) -> bool,
    include_status: bool,
    budget: Option<(&Budget, Instant)>,
) -> Vec<Slice> {
    // Each model's own time from when it starts, never past the end.
    let bound = || {
        budget.map(|(b, end)| run::Budget {
            states: b.states,
            deadline: end.min(Instant::now() + Duration::from_secs(b.seconds)),
        })
    };
    let mut out: Vec<Slice> = Vec::new();
    for entity in ir_entities
        .iter()
        .filter(|e| include_status && e.status.is_some() && keep(&e.name))
    {
        // The model keeps a process for what it does to the row, and
        // also for a lock that may block those who do (a constant
        // advisory key); `transition-is-guarded` reads every process with
        // a statement on the entity. A process neither keeps can change
        // nothing in this entity's report.
        let ir_ref = model::IrRef {
            ir: ir_version,
            entities: ir_entities,
            processes: pool.as_processes(),
            transition_tables,
            promises: ir_promises,
            providers: ir_providers,
        };
        let model = model::compile_collapsed(
            ir_ref,
            entity,
            instances,
            values,
            Target::Status,
            1,
            false,
            bound(),
        );
        let kept = model.as_ref().map(kept).unwrap_or_default();
        let indices: Vec<usize> = pool
            .as_processes()
            .iter()
            .enumerate()
            .filter(|(i, p)| kept.contains(i) || names(&p.body, &entity.name))
            .map(|(i, _)| i)
            .collect();
        let processes = indices.into_iter().map(|i| pool.share(i)).collect();
        out.push(Slice {
            ir_version,
            entities: vec![entity.clone()],
            processes,
            transition_tables: transition_tables
                .iter()
                .filter(|t| t.entity == entity.name)
                .cloned()
                .collect(),
            promises: Vec::new(),
            providers: providers_of(ir_providers, &entity.name),
            instances,
            values: None,
            rows: 1,
            symmetry,
            budget: (0, 0, 0),
            excluded: None,
            over: model.err(),
            materialized: OnceLock::new(),
        });
    }
    for promise in ir_promises.iter().filter(|p| keep(&p.entity)) {
        let Some(entity) = ir_entities.iter().find(|e| e.name == promise.entity) else {
            continue;
        };
        // The backward slice: the model keeps a process for what it does to
        // the fields the promise names (or for a lock that may block those
        // who do), and nothing else reads the IR.
        let ir_ref = model::IrRef {
            ir: ir_version,
            entities: ir_entities,
            processes: pool.as_processes(),
            transition_tables,
            promises: ir_promises,
            providers: ir_providers,
        };
        let model = model::compile_collapsed(
            ir_ref,
            entity,
            instances,
            values,
            Target::Promise(promise),
            rows,
            false,
            bound(),
        );
        // A model over the budget keeps every process with a statement on
        // the entity, and reads every entity it could.
        let kept = match &model {
            Ok(model) => {
                let mut indices = kept(model);
                if promise.rewrites_related() {
                    let children: BTreeSet<&str> = promise
                        .related()
                        .into_iter()
                        .map(|r| r.entity.as_str())
                        .collect();
                    let extra = pool.as_processes().iter().enumerate().filter(|(_, p)| {
                        any_op(&p.body, &|op| match op {
                            Op::Write {
                                entity: e,
                                set,
                                sets,
                                ..
                            } => {
                                (e == &entity.name || children.contains(e.as_str()))
                                    && (!set.is_empty() || !sets.is_empty())
                            }
                            _ => false,
                        })
                    });
                    for (i, _) in extra {
                        indices.insert(i);
                    }
                }
                indices
            }
            Err(_) => pool
                .as_processes()
                .iter()
                .enumerate()
                .filter(|(_, p)| names(&p.body, &entity.name))
                .map(|(i, _)| i)
                .collect(),
        };
        let (multi, msgs) = match &model {
            Ok(m) => (m.multi(), m.msgs > 0),
            Err(_) => (true, true),
        };
        let mut terms = Vec::new();
        if let Rule::Holds(holds) = &promise.rule {
            holds.counts(&mut terms);
        }
        // A promise over two rows also reads the entities its relations
        // reach (a lock on a parent row, a relation read through), and
        // whether anything writes those relations.
        let mut entities = vec![entity.clone()];
        // A promise over related rows reads their entities (their status,
        // enum fields and foreign keys) to rewrite the IR.
        for r in promise.related() {
            if let Some(e) = ir_entities.iter().find(|e| e.name == r.entity)
                && !entities.iter().any(|x| x.name == e.name)
            {
                entities.push(e.clone());
            }
        }
        let mut writers = BTreeSet::new();
        if multi {
            let mut todo: Vec<&str> = entity.relations.iter().map(|r| r.entity.as_str()).collect();
            while let Some(name) = todo.pop() {
                if entities.iter().any(|e| e.name == name) {
                    continue;
                }
                if let Some(e) = ir_entities.iter().find(|e| e.name == name) {
                    todo.extend(e.relations.iter().map(|r| r.entity.as_str()));
                    entities.push(e.clone());
                }
            }
            for (i, p) in pool.as_processes().iter().enumerate() {
                if entities[1..].iter().any(|e| changes(&p.body, &e.name)) {
                    writers.insert(i);
                }
            }
        }
        // Counts of related rows read the entities of those rows, and the
        // outbox whose messages the model holds.
        if terms.iter().any(|t| matches!(t, Term::Count { .. })) {
            let mut names: Vec<String> = terms
                .iter()
                .filter_map(|t| match t {
                    Term::Count { count } => Some(count.entity.clone()),
                    _ => None,
                })
                .collect();
            if msgs {
                names.extend(
                    pool.as_processes()
                        .iter()
                        .filter_map(|p| p.delivery.as_ref())
                        .map(|d| d.entity.clone()),
                );
            }
            for name in names {
                if !entities.iter().any(|e| e.name == name)
                    && let Some(e) = ir_entities.iter().find(|e| e.name == name)
                {
                    entities.push(e.clone());
                }
            }
        }
        let indices: Vec<usize> = (0..pool.as_processes().len())
            .filter(|i| kept.contains(i) || writers.contains(i))
            .collect();
        let processes = indices.into_iter().map(|i| pool.share(i)).collect();
        out.push(Slice {
            ir_version,
            entities,
            processes,
            transition_tables: Vec::new(),
            promises: vec![promise.clone()],
            providers: providers_of(ir_providers, &entity.name),
            instances,
            values: Some(values),
            rows: match &model {
                Ok(m) => m.rows,
                Err(_) if promise.rows.len() == 2 => rows.max(2),
                Err(_) => 1,
            },
            symmetry,
            budget: (0, 0, 0),
            excluded: None,
            over: model.err(),
            materialized: OnceLock::new(),
        });
    }
    out
}

/// The indices in the IR of the processes `model` keeps, those it runs as
/// another one or leaves to its havoc step included.
fn kept(model: &model::Model) -> BTreeSet<usize> {
    let collapsed = model.collapsed.iter().map(|(pid, _)| *pid);
    let dropped = model
        .havoc
        .iter()
        .flat_map(|h| &h.dropped)
        .map(|(pid, _)| *pid);
    model
        .procs
        .iter()
        .map(|p| p.pid)
        .chain(collapsed)
        .chain(dropped)
        .map(|pid| pid - 1)
        .collect()
}

/// Whether some statement in `ops` writes or may change rows of `entity`.
fn changes(ops: &[Op], entity: &str) -> bool {
    ops.iter().any(|op| match op {
        Op::Write { entity: e, .. } | Op::Havoc { entity: e, .. } => e == entity,
        Op::Transaction { body, .. } | Op::ForEach { body, .. } | Op::Block { body, .. } => {
            changes(body, entity)
        }
        Op::If {
            then, otherwise, ..
        } => changes(then, entity) || changes(otherwise, entity),
        _ => false,
    })
}

/// Whether some statement in `ops` creates, writes, marks or may change rows
/// of `entity`, or makes a call a promise counts.
fn writes(ops: &[Op], entity: &str) -> bool {
    changes(ops, entity)
        || ops.iter().any(|op| match op {
            Op::Create { entity: e, .. } | Op::Claim { entity: e, .. } => e == entity,
            Op::Call { .. } => true,
            Op::Transaction { body, .. } | Op::ForEach { body, .. } | Op::Block { body, .. } => {
                writes(body, entity)
            }
            Op::If {
                then, otherwise, ..
            } => writes(then, entity) || writes(otherwise, entity),
            _ => false,
        })
}

/// The providers declared for `entity`: what a callback or an answer about
/// its rows may say depends on them.
fn providers_of(providers: &[Provider], entity: &str) -> Vec<Provider> {
    providers
        .iter()
        .filter(|p| p.entity == entity)
        .cloned()
        .collect()
}

/// Whether some statement in `ops` is on a row of `entity`.
fn names(ops: &[Op], entity: &str) -> bool {
    ops.iter().any(|op| match op {
        Op::Create { entity: e, .. }
        | Op::Read { entity: e, .. }
        | Op::ReadMany { entity: e, .. }
        | Op::Write { entity: e, .. }
        | Op::Aggregate { entity: e, .. }
        | Op::Havoc { entity: e, .. }
        | Op::Lock {
            lock: Lock::Row { entity: e, .. },
            ..
        } => e == entity,
        Op::Lock {
            lock: Lock::Key { key },
            ..
        } => match key {
            Key::Unknown => false,
            Key::Known { parts, .. } => parts
                .iter()
                .any(|p| matches!(p, KeyPart::Row { row, .. } if row == entity)),
        },
        Op::Transaction { body, .. } | Op::ForEach { body, .. } | Op::Block { body, .. } => {
            names(body, entity)
        }
        Op::If {
            then, otherwise, ..
        } => names(then, entity) || names(otherwise, entity),
        Op::Throw { .. } | Op::Leave { .. } | Op::Ask { .. } | Op::Call { .. } => false,
        Op::Claim { entity: e, .. } => e == entity,
    })
}

/// The report of one slice.
#[derive(Debug, Clone)]
enum SliceReport {
    Entity(EntityReport),
    Promise(UserReport),
}

impl SliceReport {
    fn too_large(&self) -> bool {
        match self {
            SliceReport::Entity(r) => r.promises.iter().any(|p| p.verdict == Verdict::TooLarge),
            SliceReport::Promise(r) => r.verdict == Verdict::TooLarge,
        }
    }
}

/// What an earlier check knew about each slice: the slice, and its report
/// when that check ran it.
#[derive(Debug, Clone, Default)]
pub struct Baseline {
    entries: BTreeMap<String, (Slice, Option<SliceReport>)>,
}

impl Baseline {
    /// Slices with no report: what a project looked like at an earlier
    /// commit, for `check --changed`.
    pub fn unchecked(slices: Vec<Slice>) -> Baseline {
        Baseline {
            entries: slices.into_iter().map(|s| (s.key(), (s, None))).collect(),
        }
    }
}

/// The result of [`check_since`].
#[derive(Debug, Clone)]
pub struct Incremental {
    /// Reports of the slices checked now and of the unchanged ones whose
    /// earlier report the baseline had; `unchanged` lists the others.
    pub report: Report,
    /// The slices checked now ([`Slice::key`]), in [`slices`]' order.
    pub checked: Vec<String>,
    /// The slices that differ from the one `since` has, or that it does not
    /// have, in [`slices`]' order: what changed, whatever was checked (a
    /// slice too large in `since` is checked again unchanged). A slice
    /// whose model could not be built counts as changed: it keeps only the
    /// processes on the entity, so it cannot tell.
    pub changed: Vec<String>,
    /// The baseline for the next call: every slice of `ir`, with its report.
    pub baseline: Baseline,
}

/// Checks the slices of `ir` that differ from the ones in `since` (or that
/// `since` does not have). An unchanged slice keeps the report `since` has
/// for it, or is listed in [`Report::unchanged`] when it has none.
pub fn check_since(ir: &Ir, opts: &Options, since: &Baseline) -> Result<Incremental, Error> {
    check_since_of(ir, opts, since, &|_| true)
}

/// [`check_since`] on the slices of the entities `keep` selects; the others
/// are neither compiled nor listed.
pub(crate) fn check_since_of(
    ir: &Ir,
    opts: &Options,
    since: &Baseline,
    keep: &dyn Fn(&str) -> bool,
) -> Result<Incremental, Error> {
    let dir = WorkDir::new(opts.out.as_deref())?;
    let end = Instant::now() + Duration::from_secs(opts.budget.total);
    let mut entities = Vec::new();
    let mut promises = Vec::new();
    let mut unchanged = Vec::new();
    let mut checked = Vec::new();
    let mut differing = Vec::new();
    let mut baseline = Baseline::default();
    scope::validate_scopes(ir, &opts.scope, &opts.entity_scopes).map_err(|e| miette!("{e}"))?;
    let mut notes = Vec::new();
    for e in &ir.entities {
        let eff = opts.scope_for(&e.name);
        if !eff.is_empty() {
            let dropped = eff.dropped_set_later(ir, e);
            if !dropped.is_empty() {
                notes.push(format!(
                    "the scope leaves out entry points that write {}: lookups by {} may find a row before any write in scope set it",
                    e.name,
                    dropped.join(", ")
                ));
            }
        }
    }
    let all: Vec<Slice> = slices_of(
        ir,
        opts.instances,
        opts.values,
        opts.rows,
        opts.symmetry,
        &opts.scope,
        &opts.entity_scopes,
        keep,
        Some((&opts.budget, end)),
    )
    .into_iter()
    .map(|slice| slice.budgeted(&opts.budget))
    .collect();
    let changed: Vec<&Slice> = all.iter().filter(|slice| !reusable(since, slice)).collect();
    let mut fresh =
        check_slices(&changed, &opts.checker, &dir.path, &opts.budget, end)?.into_iter();
    for slice in all {
        let key = slice.key();
        if slice.over.is_some()
            || since
                .entries
                .get(&key)
                .is_none_or(|(earlier, _)| earlier != &slice)
        {
            differing.push(key.clone());
        }
        let report = match since.entries.get(&key) {
            Some((_, report)) if reusable(since, &slice) => report.clone(),
            _ => {
                checked.push(key.clone());
                fresh.next()
            }
        };
        // The counts are not part of the slice: the effective scope over the
        // project as it is now.
        let eff_scope = opts.scope_for(&slice.entity().name);
        let scope = slice.excluded.as_ref().map(|excluded| {
            let in_scope = ir.processes.iter().filter(|p| eff_scope.admits(p)).count();
            report::ScopeReport {
                in_scope,
                out_of_scope: ir.processes.len() - in_scope,
                excluded: excluded.clone(),
            }
        });
        match &report {
            Some(SliceReport::Entity(r)) => {
                let mut r = r.clone();
                r.scope = scope;
                entities.push(r);
            }
            Some(SliceReport::Promise(r)) => {
                let mut r = r.clone();
                // Not part of the slice: what the slice left out of the
                // project as it is now.
                r.slice.left_out = ir.processes.len() - slice.processes.len();
                r.scope = scope;
                promises.push(r);
            }
            None => unchanged.push(key.clone()),
        }
        baseline.entries.insert(key, (slice, report));
    }
    Ok(Incremental {
        report: Report {
            check: report::VERSION,
            checker: opts.checker.name().into(),
            entities,
            promises,
            refinements: Vec::new(),
            unchanged,
            not_selected: Vec::new(),
            since: None,
            notes,
            assumptions: ir.assumptions.clone(),
            entry_points: ir
                .processes
                .iter()
                .map(|p| report::EntryPoint {
                    process: p.id.clone(),
                    trigger: p.trigger.clone(),
                    found_by: p.trigger.found_by(),
                    at: p.at.clone(),
                })
                .collect(),
            uncovered: ir.uncovered.clone(),
            calls: report::CallCounts::default(),
            baseline: None,
            over_budget_exit: opts.budget.exit,
        },
        checked,
        changed: differing,
        baseline,
    })
}

/// Whether `since` has `slice`'s report to keep. A model too large then may
/// fit now (a larger budget, or time the other models no longer take): never
/// reused. Nor is a slice whose model could not be built: it keeps only the
/// processes on the entity, so another one may have changed unseen (#116).
fn reusable(since: &Baseline, slice: &Slice) -> bool {
    slice.over.is_none()
        && matches!(
            since.entries.get(&slice.key()),
            Some((earlier, report))
                if earlier == slice && !report.as_ref().is_some_and(SliceReport::too_large)
        )
}

/// How many models are checked at once: `ANABASIS_JOBS`, else one per core
/// as long as each gets [`run::MEMORY_PER_CHECKER_MB`] of the memory
/// available now (Linux; elsewhere one per core).
fn jobs(cores: usize) -> usize {
    if let Some(n) = env::var("ANABASIS_JOBS")
        .ok()
        .and_then(|v| v.trim().parse::<usize>().ok())
        .filter(|n| *n > 0)
    {
        return n;
    }
    let available_mb = fs::read_to_string("/proc/meminfo").ok().and_then(|text| {
        text.lines()
            .find_map(|l| l.strip_prefix("MemAvailable:"))
            .and_then(|rest| {
                rest.trim()
                    .trim_end_matches("kB")
                    .trim()
                    .parse::<u64>()
                    .ok()
            })
            .map(|kb| kb / 1024)
    });
    match available_mb {
        Some(mb) => cores.min((mb / run::MEMORY_PER_CHECKER_MB).max(1) as usize),
        None => cores,
    }
}

/// Checks `slices` in parallel, [`jobs`] at a time. Each model's deadline
/// starts when it does, and none goes past `end`, the whole check's.
fn check_slices(
    slices: &[&Slice],
    checker: &Checker,
    dir: &Path,
    budget: &Budget,
    end: Instant,
) -> Result<Vec<SliceReport>, Error> {
    let cores = std::thread::available_parallelism().map_or(1, |n| n.get());
    // Two models whose names spell the same module would write the same
    // files: then one at a time.
    let mut modules = BTreeSet::new();
    let distinct = slices.iter().all(|slice| {
        // Lowercase: on a filesystem that ignores case, two names that
        // differ only in case are one file.
        modules.insert(
            tla::module_name_of(
                &slice.entity().name,
                slice.promise().map(|p| p.name.as_str()),
            )
            .to_ascii_lowercase(),
        )
    });
    let threads = if distinct { jobs(cores) } else { 1 }
        .min(slices.len())
        .max(1);
    let next = AtomicUsize::new(0);
    let failed = AtomicBool::new(false);
    let mut results: Vec<Option<Result<SliceReport, Error>>> =
        std::iter::repeat_with(|| None).take(slices.len()).collect();
    std::thread::scope(|s| {
        let handles: Vec<_> = (0..threads)
            .map(|_| {
                s.spawn(|| {
                    let mut done = Vec::new();
                    while !failed.load(Ordering::Relaxed) {
                        let i = next.fetch_add(1, Ordering::Relaxed);
                        let Some(slice) = slices.get(i) else { break };
                        let budget = run::Budget {
                            states: budget.states,
                            deadline: end.min(Instant::now() + Duration::from_secs(budget.seconds)),
                        };
                        let report = check_slice(slice, checker, dir, budget);
                        if report.is_err() {
                            failed.store(true, Ordering::Relaxed);
                        }
                        done.push((i, report));
                    }
                    done
                })
            })
            .collect();
        for handle in handles {
            for (i, report) in handle.join().expect("a check thread panicked") {
                results[i] = Some(report);
            }
        }
    });
    // The first error in the slices' order; slices after a failure may not
    // have run.
    let mut out = Vec::with_capacity(slices.len());
    for result in results {
        match result {
            Some(report) => out.push(report?),
            None => break,
        }
    }
    Ok(out)
}

fn check_slice(
    slice: &Slice,
    checker: &Checker,
    dir: &Path,
    budget: run::Budget,
) -> Result<SliceReport, Error> {
    let start = Instant::now();
    let entity = slice.entity();
    let bound = Some(budget);
    if let Some(over) = slice.over {
        return Ok(unbuilt(slice, over, start));
    }
    if let (Some(promise), Some(values)) = (slice.promise(), slice.values) {
        let built = model::compile_collapsed(
            slice.ir_ref(),
            entity,
            slice.instances,
            values,
            Target::Promise(promise),
            slice.rows,
            false,
            bound,
        );
        let mut model = match built {
            Ok(model) => model,
            Err(over) => return Ok(unbuilt(slice, over, start)),
        };
        model.symmetry = slice.symmetry;
        // With a field only a filter brought in, this model may be dropped
        // for a wider one (below): which one, and its refinement, read only
        // the events, so its traces wait until it is kept.
        let sliced = !model.sliced.is_empty();
        let (mut exploration, mut refinements, mut given_up) =
            explore_refined(&mut model, dir, checker, promise, budget, !sliced)?;
        // A field only a filter brought in (a version counter) may leave the
        // range, and a value out of the range is not followed: the steps
        // after it would be lost. Then the promise is checked again without
        // those fields, as if their filters were not there, which only adds
        // behaviours.
        let mut wider = None;
        let left_range = exploration
            .found
            .iter()
            .any(|f| f.event.kind == tla::EventKind::Bound);
        if left_range && !model.sliced.is_empty() && exploration.over.is_none() {
            wider = Some(model.sliced.clone());
            model = match model::compile_collapsed(
                slice.ir_ref(),
                entity,
                slice.instances,
                values,
                Target::Promise(promise),
                slice.rows,
                true,
                bound,
            ) {
                Ok(model) => model,
                Err(over) => return Ok(unbuilt(slice, over, start)),
            };
            model.symmetry = slice.symmetry;
            (exploration, refinements, given_up) =
                explore_refined(&mut model, dir, checker, promise, budget, true)?;
        } else if sliced && exploration.over.is_none() && !exploration.found.is_empty() {
            // Kept: its traces, from the model as refinement left it.
            let traced = run::explore(&model, dir, checker, budget, true)
                .map_err(|e| miette!("checking the promise {}: {e}", promise.name))?;
            exploration.runs += traced.runs;
            exploration.over = traced.over;
            exploration.found = traced.found;
        }
        if let Some(over) = exploration.over {
            let mut report =
                report::promise_report(promise, &model, &exploration, Vec::new(), start.elapsed());
            report::over_budget_promise(&mut report, over, exploration.found.len());
            return Ok(SliceReport::Promise(report));
        }
        // No state at all: no row in the range keeps the promise, so nothing
        // was checked. Never a pass.
        if exploration.distinct == 0 {
            return Err(miette!(
                "{}: no {} row with values in {}..{} keeps the promise `{}`, so nothing could be checked: fix the promise or widen `[check] values` in anabasis.toml",
                promise.at,
                entity.name,
                model.values.0,
                model.values.1,
                promise.name
            ));
        }
        let mut report =
            report::promise_report(promise, &model, &exploration, refinements, start.elapsed());
        report.notes.extend(given_up);
        if let Some(fields) = wider {
            report.notes.push(format!(
                "a value left the range {}..{} with {} in the model, which the promise does not name (a filter brought it in): checked again without it, as if the filters on it were not there",
                model.values.0,
                model.values.1,
                fields.join(", ")
            ));
        }
        return Ok(SliceReport::Promise(report));
    }
    let mut model = match model::compile_collapsed(
        slice.ir_ref(),
        entity,
        slice.instances,
        DEFAULT_VALUES,
        Target::Status,
        1,
        false,
        bound,
    ) {
        Ok(model) => model,
        Err(over) => return Ok(unbuilt(slice, over, start)),
    };
    model.symmetry = slice.symmetry;
    let exploration = run::explore(&model, dir, checker, budget, true)
        .map_err(|e| miette!("checking {}: {e}", entity.name))?;
    let unguarded = guarded::unguarded(slice.processes.iter().map(Arc::as_ref), entity);
    let mut report =
        report::entity_report(entity, &model, &exploration, &unguarded, start.elapsed());
    if let Some(over) = exploration.over {
        report::over_budget_entity(&mut report, over, exploration.found.len());
    }
    Ok(SliceReport::Entity(report))
}

/// The report of a slice whose model went over the budget before it was
/// built: too large, with the shape of a model of no process.
fn unbuilt(slice: &Slice, over: run::Over, start: Instant) -> SliceReport {
    let empty = Ir {
        ir: slice.ir_version,
        entities: slice.entities.clone(),
        processes: Vec::new(),
        transition_tables: slice.transition_tables.clone(),
        promises: slice.promises.clone(),
        providers: slice.providers.clone(),
        assumptions: Vec::new(),
        uncovered: Vec::new(),
    };
    let entity = slice.entity();
    let none = run::Exploration::default();
    match (slice.promise(), slice.values) {
        (Some(promise), Some(values)) => {
            let target = Target::Promise(promise);
            let model = model::compile(&empty, entity, slice.instances, values, target, slice.rows);
            let mut report =
                report::promise_report(promise, &model, &none, Vec::new(), start.elapsed());
            // The empty model's notes are about no process: not this one's.
            report.notes.clear();
            report.slice.processes = slice.processes.len();
            report::over_budget_promise(&mut report, over, 0);
            SliceReport::Promise(report)
        }
        _ => {
            let model = model::compile(
                &empty,
                entity,
                slice.instances,
                DEFAULT_VALUES,
                Target::Status,
                1,
            );
            let mut report = report::entity_report(entity, &model, &none, &[], start.elapsed());
            report.notes.clear();
            report.processes = slice.processes.len();
            report::over_budget_entity(&mut report, over, 0);
            SliceReport::Entity(report)
        }
    }
}

/// Explores `model`, refining it while a violation comes only from an
/// uncommitted value outside the followed range (`docs/model.md`): the
/// exploration kept, the refinements tried, and why refinement gave up.
fn explore_refined(
    model: &mut model::Model,
    dir: &Path,
    checker: &Checker,
    promise: &UserPromise,
    budget: run::Budget,
    traces: bool,
) -> Result<(run::Exploration, Vec<report::Refinement>, Option<String>), Error> {
    // Refinement (`docs/model.md`): a violation only an uncommitted value
    // outside the followed range raised may be a run the model stopped
    // too early. Follow computed values further and check again. A
    // refined verdict is kept only when the refined model stopped at no
    // value at all: a stop there could hide what the run does next, which
    // the unrefined model covered by its violation. Otherwise, after at
    // most `MAX_REFINEMENTS` rounds, the unrefined verdict stands.
    let mut first = run::explore(model, dir, checker, budget, traces)
        .map_err(|e| miette!("checking the promise {}: {e}", promise.name))?;
    if first.over.is_some() {
        return Ok((first, Vec::new(), None));
    }
    let mut runs = first.runs;
    let mut suspects = report::uncommitted_only(&first);
    let mut tried: Vec<report::Refinement> = Vec::new();
    let mut kept = None;
    let mut failed = None;
    while !suspects.is_empty() && tried.len() < MAX_REFINEMENTS {
        let (lo, hi) = model.follow;
        let width = hi.saturating_sub(lo).max(1);
        let to = (lo.saturating_sub(width), hi.saturating_add(width));
        tried.push(report::Refinement {
            from: model.follow,
            to,
            at: suspects.clone(),
        });
        model.follow = to;
        match run::explore(model, dir, checker, budget, traces) {
            Err(e) => {
                // The first line only: the rest is the checker's output.
                failed = Some(e.to_string().lines().next().unwrap_or("").to_owned());
                break;
            }
            // The unrefined verdict, which was explored to the end, stands.
            Ok(refined) if refined.over.is_some() => {
                failed = Some("it went over the budget".to_owned());
                break;
            }
            Ok(refined) => {
                runs += refined.runs;
                suspects = report::stopped_at(&refined);
                if suspects.is_empty() {
                    kept = Some(refined);
                    break;
                }
            }
        }
    }
    let (mut exploration, refinements, given_up) = match kept {
        Some(refined) => (refined, tried, None),
        None => {
            model.follow = model.values;
            let given_up = tried.last().map(|last| {
                let why = match &failed {
                    Some(e) => format!("its last round failed ({e})"),
                    None => format!(
                        "each round still stopped at a value it could not follow (last at {})",
                        suspects
                            .iter()
                            .map(ToString::to_string)
                            .collect::<Vec<_>>()
                            .join(", ")
                    ),
                };
                format!(
                    "the violation at {} comes from an uncommitted value outside {}..{}, which the run may still roll back; refinement tried {} round(s), up to {}..{}, and {why}, so this is the unrefined verdict",
                    tried[0]
                        .at
                        .iter()
                        .map(ToString::to_string)
                        .collect::<Vec<_>>()
                        .join(", "),
                    tried[0].from.0,
                    tried[0].from.1,
                    tried.len(),
                    last.to.0,
                    last.to.1
                )
            });
            (std::mem::take(&mut first), Vec::new(), given_up)
        }
    };
    exploration.runs = runs;
    Ok((exploration, refinements, given_up))
}

struct WorkDir {
    path: PathBuf,
    remove: bool,
}

impl WorkDir {
    fn new(out: Option<&Path>) -> Result<WorkDir, Error> {
        static COUNTER: AtomicUsize = AtomicUsize::new(0);
        let (path, remove) = match out {
            Some(p) => (p.to_path_buf(), false),
            None => (
                env::temp_dir().join(format!(
                    "anabasis-{}-{}",
                    std::process::id(),
                    COUNTER.fetch_add(1, Ordering::Relaxed)
                )),
                true,
            ),
        };
        fs::create_dir_all(&path).map_err(|e| miette!("{}: {e}", path.display()))?;
        Ok(WorkDir { path, remove })
    }
}

impl Drop for WorkDir {
    fn drop(&mut self) {
        if self.remove {
            let _ = fs::remove_dir_all(&self.path);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::sync::Arc;

    use serde_json::json;

    use super::{
        Baseline, Budget, Checker, DEFAULT_INSTANCES, DEFAULT_ROWS, DEFAULT_SYMMETRY,
        DEFAULT_VALUES, Options, Pattern, Scope, check_since, slices, slices_with,
    };
    use crate::ir::Ir;

    fn shared_ir() -> Ir {
        serde_json::from_value(json!({
            "ir": 17,
            "entities": [
                {
                    "name": "Doc",
                    "status": {"field": "status", "enum": "DocStatus", "at": "prisma/schema.prisma:1:3"},
                    "default": "OPEN",
                    "terminal": ["DONE"],
                    "generated": ["id"],
                    "states": [
                        {"name": "OPEN", "at": "prisma/schema.prisma:2:3"},
                        {"name": "DONE", "at": "prisma/schema.prisma:3:3"},
                    ],
                    "fields": [{"name": "amount", "at": "prisma/schema.prisma:4:3"}],
                },
                {
                    "name": "Tag",
                    "status": {"field": "status", "enum": "TagStatus", "at": "prisma/schema.prisma:10:3"},
                    "default": "OPEN",
                    "terminal": ["DONE"],
                    "generated": ["id"],
                    "states": [
                        {"name": "OPEN", "at": "prisma/schema.prisma:11:3"},
                        {"name": "DONE", "at": "prisma/schema.prisma:12:3"},
                    ],
                },
            ],
            "processes": [
                {
                    "id": "Doc.create",
                    "trigger": {"kind": "http", "route": "POST /docs"},
                    "at": "src/doc.ts:1:1",
                    "body": [
                        {"op": "create", "entity": "Doc", "status": {"default": true}, "set": {"amount": 0}, "at": "src/doc.ts:2:1"},
                    ],
                },
                {
                    "id": "Legacy.batch",
                    "trigger": {"kind": "http", "route": "POST /legacy"},
                    "at": "src/legacy.ts:1:1",
                    "body": [
                        {"op": "havoc", "entity": "Doc", "at": "src/legacy.ts:2:1"},
                        {"op": "havoc", "entity": "Tag", "at": "src/legacy.ts:2:1"},
                    ],
                },
            ],
            "transition_tables": [],
            "promises": [{
                "name": "amount-floor",
                "entity": "Doc",
                "at": "anabasis.promises.ts:1:1",
                "holds": {"cmp": [{"field": "amount"}, ">=", 0]},
            }],
            "uncovered": [],
        }))
        .unwrap()
    }

    #[test]
    fn slices_share_kept_processes_without_materializing_ir() {
        let ir = shared_ir();
        let all = slices(&ir, DEFAULT_INSTANCES, DEFAULT_VALUES);
        assert_eq!(all.len(), 3);
        fn legacy(s: &super::Slice) -> &Arc<crate::ir::Process> {
            s.processes
                .iter()
                .find(|p| p.id == "Legacy.batch")
                .expect("Legacy.batch in slice")
        }
        assert!(Arc::ptr_eq(legacy(&all[0]), legacy(&all[1])));
        assert!(Arc::ptr_eq(legacy(&all[0]), legacy(&all[2])));
        assert!(all.iter().all(|s| s.materialized.get().is_none()));

        // Scoped slices also share admitted processes via Arc.
        let scope = Scope {
            include: vec![Pattern::Class("Legacy".into())],
            exclude: Vec::new(),
        };
        let scoped = slices_with(
            &ir,
            DEFAULT_INSTANCES,
            DEFAULT_VALUES,
            DEFAULT_ROWS,
            DEFAULT_SYMMETRY,
            &scope,
        );
        assert_eq!(scoped.len(), 3);
        assert!(Arc::ptr_eq(legacy(&scoped[0]), legacy(&scoped[1])));
        assert!(Arc::ptr_eq(legacy(&scoped[0]), legacy(&scoped[2])));
        assert!(scoped.iter().all(|s| s.materialized.get().is_none()));

        // Running `check_since` never materializes a full `Ir` copy on any slice.
        let opts = Options {
            checker: Checker::everystate(),
            instances: DEFAULT_INSTANCES,
            values: DEFAULT_VALUES,
            rows: DEFAULT_ROWS,
            symmetry: DEFAULT_SYMMETRY,
            budget: Budget::HOUR,
            scope: Scope::default(),
            entity_scopes: BTreeMap::new(),
            out: None,
        };
        let inc = check_since(&ir, &opts, &Baseline::default()).unwrap();
        assert!(
            inc.baseline
                .entries
                .values()
                .all(|(s, _)| s.materialized.get().is_none())
        );

        // Re-checking against the baseline (reusable + PartialEq across distinct Arcs)
        // and checking under a non-empty Scope (excluded) never materialize `Ir`.
        let inc2 = check_since(&ir, &opts, &inc.baseline).unwrap();
        assert!(inc2.checked.is_empty());
        assert!(
            inc2.baseline
                .entries
                .values()
                .all(|(s, _)| s.materialized.get().is_none())
        );
        let scoped_opts = Options {
            scope: scope.clone(),
            entity_scopes: BTreeMap::new(),
            ..opts
        };
        let scoped_inc = check_since(&ir, &scoped_opts, &Baseline::default()).unwrap();
        assert!(
            scoped_inc
                .baseline
                .entries
                .values()
                .all(|(s, _)| s.materialized.get().is_none())
        );

        // Materializing `ir()` / `processes()` preserves slice equality and clone semantics.
        let before_clone = all[0].clone();
        assert_eq!(all[0].processes().len(), all[0].processes.len());
        assert_eq!(all[0], before_clone);
        assert_eq!(all[0].ir().processes.len(), all[0].processes.len());
    }
}
