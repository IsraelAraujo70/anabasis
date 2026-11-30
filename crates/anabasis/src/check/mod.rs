//! Milestone M2: from the IR to a TLA+ model per entity, a model checker run
//! on it, and a verdict per promise with counterexamples in the code's words.
//!
//! `docs/model.md` describes the model and why it keeps the contract.

mod guarded;
pub mod model;
pub mod report;
mod run;
mod tla;
mod value;

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::{env, fs};

use miette::{Report as Error, miette};

pub use report::{Finding, Promise, Report, Verdict};
pub use run::Checker;

use crate::ir::Ir;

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
    let dir = WorkDir::new(opts.out.as_deref())?;
    let mut entities = Vec::new();
    for entity in &ir.entities {
        let model = model::compile(ir, entity, opts.instances);
        let exploration = run::explore(&model, &dir.path, &opts.checker)
            .map_err(|e| miette!("checking {}: {e}", entity.name))?;
        let unguarded = guarded::unguarded(&ir.processes, entity);
        entities.push(report::entity_report(
            entity,
            &model,
            &exploration,
            &unguarded,
        ));
    }
    Ok(Report {
        checker: opts.checker.name().into(),
        entities,
        uncovered: ir.uncovered.clone(),
    })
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
