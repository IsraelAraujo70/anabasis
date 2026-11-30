//! Milestone M2: from the IR to a TLA+ model per entity, a model checker run
//! on it, and a verdict per promise with counterexamples in the code's words.
//! M3 checks an entity again only when its [`Slice`] changed.
//!
//! `docs/model.md` describes the model and why it keeps the contract.

mod guarded;
pub mod model;
pub mod report;
mod run;
mod tla;
mod value;

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Instant;
use std::{env, fs};

use miette::{Report as Error, miette};

pub use report::{EntityReport, Finding, Promise, Report, Verdict};
pub use run::Checker;

use crate::ir::{Entity, Ir, Key, KeyPart, Lock, Op};

/// Concurrent runs of each process when `anabasis.toml` does not say.
pub const DEFAULT_INSTANCES: u32 = 2;

#[derive(Debug, Clone)]
pub struct Options {
    pub checker: Checker,
    pub instances: u32,
    /// Where to keep the generated `.tla` and `.cfg`; a temporary directory
    /// that is removed afterwards when `None`.
    pub out: Option<PathBuf>,
}

impl Checker {
    /// `everystate` from `ANABASIS_EVERYSTATE`, else from `PATH`.
    pub fn everystate() -> Checker {
        Checker::Everystate {
            bin: env::var_os("ANABASIS_EVERYSTATE")
                .map(PathBuf::from)
                .unwrap_or_else(|| "everystate".into()),
        }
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

/// Everything the check of one entity reads: the entity, its transition
/// tables, the processes its model keeps, the processes with a statement on
/// it, and the bound on concurrent runs. The check runs on the slice alone,
/// so two equal slices get the same report from the same checker: an entity
/// whose slice did not change needs no new check.
#[derive(Debug, Clone, PartialEq)]
pub struct Slice {
    ir: Ir,
    instances: u32,
}

impl Slice {
    pub fn entity(&self) -> &Entity {
        &self.ir.entities[0]
    }
}

/// The slice of every entity of `ir`, in the IR's order.
pub fn slices(ir: &Ir, instances: u32) -> Vec<Slice> {
    ir.entities
        .iter()
        .map(|entity| {
            // The model keeps a process for what it does to the row, and
            // also for a lock that may block those who do (a constant
            // advisory key); `transition-is-guarded` reads every process with
            // a statement on the entity. A process neither keeps can change
            // nothing in this entity's report.
            let kept: BTreeSet<usize> = model::compile(ir, entity, instances)
                .procs
                .iter()
                .map(|p| p.pid - 1)
                .collect();
            let processes = ir
                .processes
                .iter()
                .enumerate()
                .filter(|(i, p)| kept.contains(i) || names(&p.body, &entity.name))
                .map(|(_, p)| p.clone())
                .collect();
            Slice {
                ir: Ir {
                    ir: ir.ir,
                    entities: vec![entity.clone()],
                    processes,
                    transition_tables: ir
                        .transition_tables
                        .iter()
                        .filter(|t| t.entity == entity.name)
                        .cloned()
                        .collect(),
                    uncovered: Vec::new(),
                },
                instances,
            }
        })
        .collect()
}

/// Whether some statement in `ops` is on a row of `entity`.
fn names(ops: &[Op], entity: &str) -> bool {
    ops.iter().any(|op| match op {
        Op::Create { entity: e, .. }
        | Op::Read { entity: e, .. }
        | Op::ReadMany { entity: e, .. }
        | Op::Write { entity: e, .. }
        | Op::Havoc { entity: e, .. }
        | Op::Lock {
            lock: Lock::Row { entity: e, .. },
            ..
        } => e == entity,
        Op::Lock {
            lock: Lock::Advisory { key },
            ..
        } => match key {
            Key::Unknown => false,
            Key::Known { parts, .. } => parts
                .iter()
                .any(|p| matches!(p, KeyPart::Row { row, .. } if row == entity)),
        },
        Op::Transaction { body, .. } | Op::ForEach { body, .. } => names(body, entity),
        Op::If {
            then, otherwise, ..
        } => names(then, entity) || names(otherwise, entity),
        Op::Throw { .. } => false,
    })
}

/// What an earlier check knew about each entity: its slice, and its report
/// when that check ran it.
#[derive(Debug, Clone, Default)]
pub struct Baseline {
    entries: BTreeMap<String, (Slice, Option<EntityReport>)>,
}

impl Baseline {
    /// Slices with no report: what a project looked like at an earlier
    /// commit, for `check --changed`.
    pub fn unchecked(slices: Vec<Slice>) -> Baseline {
        Baseline {
            entries: slices
                .into_iter()
                .map(|s| (s.entity().name.clone(), (s, None)))
                .collect(),
        }
    }
}

/// The result of [`check_since`].
#[derive(Debug, Clone)]
pub struct Incremental {
    /// Reports of the entities checked now and of the unchanged ones whose
    /// earlier report the baseline had; `unchanged` lists the others.
    pub report: Report,
    /// The entities checked now, in the IR's order.
    pub checked: Vec<String>,
    /// The baseline for the next call: every entity of `ir`, with its report.
    pub baseline: Baseline,
}

/// Checks the entities of `ir` whose slice differs from the one in `since`
/// (or that `since` does not have). An unchanged entity keeps the report
/// `since` has for it, or is listed in [`Report::unchanged`] when it has none.
pub fn check_since(ir: &Ir, opts: &Options, since: &Baseline) -> Result<Incremental, Error> {
    let dir = WorkDir::new(opts.out.as_deref())?;
    let mut entities = Vec::new();
    let mut unchanged = Vec::new();
    let mut checked = Vec::new();
    let mut baseline = Baseline::default();
    for slice in slices(ir, opts.instances) {
        let name = slice.entity().name.clone();
        let report = match since.entries.get(&name) {
            Some((earlier, report)) if *earlier == slice => report.clone(),
            _ => {
                checked.push(name.clone());
                Some(check_slice(&slice, &opts.checker, &dir.path)?)
            }
        };
        match &report {
            Some(r) => entities.push(r.clone()),
            None => unchanged.push(name.clone()),
        }
        baseline.entries.insert(name, (slice, report));
    }
    Ok(Incremental {
        report: Report {
            checker: opts.checker.name().into(),
            entities,
            unchanged,
            since: None,
            notes: Vec::new(),
            uncovered: ir.uncovered.clone(),
        },
        checked,
        baseline,
    })
}

fn check_slice(slice: &Slice, checker: &Checker, dir: &Path) -> Result<EntityReport, Error> {
    let start = Instant::now();
    let entity = slice.entity();
    let model = model::compile(&slice.ir, entity, slice.instances);
    let exploration =
        run::explore(&model, dir, checker).map_err(|e| miette!("checking {}: {e}", entity.name))?;
    let unguarded = guarded::unguarded(&slice.ir.processes, entity);
    Ok(report::entity_report(
        entity,
        &model,
        &exploration,
        &unguarded,
        start.elapsed(),
    ))
}

/// The TLA+ module of each entity, as `check` writes it (before any run).
pub fn modules(ir: &Ir, instances: u32) -> Vec<(String, String)> {
    ir.entities
        .iter()
        .map(|entity| {
            let model = model::compile(ir, entity, instances);
            (tla::module_name(&model), tla::spec(&model))
        })
        .collect()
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
