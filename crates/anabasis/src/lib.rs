//! anabasis reads a NestJS + Prisma backend, extracts what can affect each
//! status, and model-checks promises about it.
//!
//! [`extract`] is milestone M1: project in, [`ir::Ir`] out. [`check`] is M2:
//! IR in, a TLA+ model per entity, a model checker run on it, and a verdict
//! per promise out. M3 checks again only what changed: [`check_changed`]
//! against an earlier commit, [`watch`] on every save. M4 adds the promises
//! a user writes in `anabasis.promises.ts` ([`promises`]), each checked on a
//! model of its own slice. [`mutate`] asks the opposite question: which
//! small concurrency bugs, planted in the code, the promises would notice.

pub mod adapter;
pub mod baseline;
pub mod check;
mod config;
pub mod conform;
pub(crate) mod extract;
mod git;
pub mod ir;
pub mod mermaid;
pub mod mutate;
mod project;
pub mod promises;
pub mod tla;
pub mod watch;

use std::path::{Path, PathBuf};

use miette::{Report, miette};
use oxc_allocator::Allocator;

/// Extracts the IR of the project at `dir`: the directory holding
/// `prisma/schema.prisma` and (optionally) `anabasis.toml`.
pub fn extract(dir: &Path) -> Result<ir::Ir, Report> {
    load(dir).map(|loaded| loaded.ir)
}

/// Extracts the project at `dir` and checks every promise with `checker`,
/// keeping the generated models in `out` when given. Each finding is marked
/// known or new when the project has a baseline ([`baseline`]).
pub fn check_project(
    dir: &Path,
    checker: check::Checker,
    out: Option<PathBuf>,
) -> Result<check::Report, Report> {
    let known = baseline::read(dir)?;
    let mut report = check_all(dir, checker, out)?;
    if let Some(entries) = known {
        baseline::apply(&mut report, &entries);
    }
    Ok(report)
}

/// Every finding, each named by the function that holds it.
fn check_all(
    dir: &Path,
    checker: check::Checker,
    out: Option<PathBuf>,
) -> Result<check::Report, Report> {
    let Loaded {
        ir,
        calls,
        config,
        functions,
        ..
    } = load(dir)?;
    let mut report = check::check(&ir, &options(checker, &config, out)?)?;
    report.calls = calls;
    functions.annotate(&mut report);
    Ok(report)
}

/// Like [`check_project`], then rewrites the project's baseline so that it
/// accepts every finding, keeping the reason of each entry still matched.
/// The report is marked against the new baseline.
pub fn update_baseline(
    dir: &Path,
    checker: check::Checker,
    out: Option<PathBuf>,
) -> Result<check::Report, Report> {
    // A file this anabasis cannot read is replaced, its reasons lost: the
    // error it gives `check` sends the user here.
    let (old, lost) = match baseline::read(dir) {
        Ok(old) => (old.unwrap_or_default(), None),
        Err(e) => (Vec::new(), Some(e)),
    };
    let mut report = check_all(dir, checker, out)?;
    // Its findings are unknown: the new baseline would drop their entries.
    if report.too_large() {
        return Err(miette!(
            "cannot update {}: a model went over its budget, so its findings are unknown; raise `[check.budget]` in anabasis.toml or lower the model's bounds",
            baseline::FILE
        ));
    }
    if let Some(e) = lost {
        report.notes.push(format!(
            "the old {} could not be read, so its reasons are lost: {e}",
            baseline::FILE
        ));
    }
    let entries = baseline::entries(&report, &old);
    baseline::write(dir, entries.clone())?;
    baseline::apply(&mut report, &entries);
    Ok(report)
}

/// Like [`check_project`], but checks only the named entities (their
/// built-in promises and the user promises about them); the report lists
/// the other slices as not selected, and baseline entries about them are
/// not stale. A name that is not an entity with a status, nor the model of
/// a user promise, is an error.
pub fn check_entities(
    dir: &Path,
    checker: check::Checker,
    out: Option<PathBuf>,
    names: &[String],
) -> Result<check::Report, Report> {
    let known_findings = baseline::read(dir)?;
    let Loaded {
        ir,
        calls,
        config,
        functions,
        ..
    } = load(dir)?;
    let opts = options(checker, &config, out)?;
    let keys = validate_entities(&ir, names)?;
    // Only the selected entities' slices are built: on a large project the
    // others' models would take the memory and time of the whole check.
    let selected = |entity: &str| names.iter().any(|n| n == entity);
    let mut report =
        check::check_since_of(&ir, &opts, &check::Baseline::default(), &selected)?.report;
    report.not_selected = keys
        .into_iter()
        .filter(|(e, _)| !selected(e))
        .map(|(_, key)| key)
        .collect();
    report.calls = calls;
    functions.annotate(&mut report);
    if let Some(entries) = known_findings {
        baseline::apply(&mut report, &entries);
    }
    Ok(report)
}

/// Like [`check_project`], but checks only the entities whose slice differs
/// from the one at the merge base of `rev` and `HEAD`, in the git repository
/// holding `dir`; the report lists the others as unchanged. The project is
/// read from the working tree, uncommitted changes included.
pub fn check_changed(
    dir: &Path,
    checker: check::Checker,
    out: Option<PathBuf>,
    rev: &str,
) -> Result<check::Report, Report> {
    let known = baseline::read(dir)?;
    let Loaded {
        ir,
        calls,
        config,
        functions,
        ..
    } = load(dir)?;
    let opts = options(checker, &config, out)?;
    let base = git::snapshot(dir, rev)?;
    let read = match &base.incomplete {
        Some(why) => Err(miette!("{why}")),
        None => load(&base.project).and_then(|Loaded { ir, config, .. }| {
            let opts = options(opts.checker.clone(), &config, None)?;
            // The base's budget: a slice under another budget is checked.
            let slices = check::slices_budgeted(
                &ir,
                opts.instances,
                opts.values,
                check::DEFAULT_ROWS,
                check::DEFAULT_SYMMETRY,
                &opts.scope,
                &opts.budget,
            );
            Ok(check::Baseline::unchecked(slices))
        }),
    };
    let mut notes = Vec::new();
    let baseline = read.unwrap_or_else(|e| {
        notes.push(format!(
            "the project at {} cannot be read, so every entity is checked: {e}",
            base.commit
        ));
        check::Baseline::default()
    });
    let mut report = check::check_since(&ir, &opts, &baseline)?.report;
    report.since = Some(base.commit.clone());
    report.notes.extend(notes);
    report.calls = calls;
    functions.annotate(&mut report);
    if let Some(entries) = known {
        baseline::apply(&mut report, &entries);
    }
    Ok(report)
}

/// Where the paths of `check --format sarif` start for the project at
/// `dir`: the root of the git repository holding it, so code scanning finds
/// the files, or the project itself outside a repository.
pub fn sarif_root(dir: &Path) -> Result<check::sarif::Root, Report> {
    let project = dir
        .canonicalize()
        .map_err(|e| miette!("cannot open project {}: {e}", dir.display()))?;
    Ok(match git::toplevel(&project)? {
        Some(root) => check::sarif::Root::new(&root, &project, None),
        None => check::sarif::Root::new(
            &project,
            &project,
            Some("the project is in no git repository: paths are relative to the project".into()),
        ),
    })
}

/// Checks the runs recorded in the trace at `trace` (written by
/// `anabasis.trace.ts`) against the models of the project at `dir`, with
/// everystate's `conform`; keeps the generated modules and observations in
/// `out` when given.
pub fn conform_project(
    dir: &Path,
    trace: &Path,
    out: Option<PathBuf>,
) -> Result<conform::Report, Report> {
    let Loaded {
        ir,
        config,
        database,
        ..
    } = load(dir)?;
    let root = dir
        .canonicalize()
        .map_err(|e| miette!("cannot open project {}: {e}", dir.display()))?;
    let text = std::fs::read_to_string(trace)
        .map_err(|e| miette!("cannot read {}: {e}", trace.display()))?;
    let events = conform::trace::parse(&text).map_err(|e| miette!("{}: {e}", trace.display()))?;
    conform::conform(
        &ir,
        &root,
        &events,
        &conform::Options {
            database,
            instances: instances(&config)?,
            values: values(&config)?,
            out,
        },
    )
}

/// Validates `--entity` names against the entities `ir` checks, returning
/// every `(entity, slice_key)` of `ir`. Empty `names` selects all entities.
pub(crate) fn validate_entities<'a>(
    ir: &'a ir::Ir,
    names: &[String],
) -> Result<Vec<(&'a str, String)>, Report> {
    let keys = check::slice_keys(ir);
    if !names.is_empty() {
        let known: std::collections::BTreeSet<&str> = keys.iter().map(|(e, _)| *e).collect();
        if let Some(unknown) = names.iter().find(|n| !known.contains(n.as_str())) {
            let list: Vec<&str> = known.into_iter().collect();
            return Err(miette!(
                "--entity {unknown}: not an entity anabasis checks in this project (it checks: {})",
                list.join(", ")
            ));
        }
    }
    Ok(keys)
}

/// The check options `anabasis.toml` asks for.
fn options(
    checker: check::Checker,
    config: &config::Config,
    out: Option<PathBuf>,
) -> Result<check::Options, Report> {
    Ok(check::Options {
        checker,
        instances: instances(config)?,
        values: values(config)?,
        rows: match config.check.rows.unwrap_or(check::DEFAULT_ROWS) {
            n @ 2..=4 => n,
            n => {
                return Err(miette!(
                    "anabasis.toml: [check] rows = {n}: the rows of a promise over two rows are 2 to 4"
                ));
            }
        },
        symmetry: config.check.symmetry.unwrap_or(check::DEFAULT_SYMMETRY),
        budget: budget(config)?,
        scope: config.scope.clone(),
        out,
    })
}

fn budget(config: &config::Config) -> Result<check::Budget, Report> {
    let given = &config.check.budget;
    let default = check::Budget::default();
    let budget = check::Budget {
        seconds: given.seconds.unwrap_or(default.seconds),
        total: given.total.unwrap_or(default.total),
        states: given.states.unwrap_or(default.states),
        exit: given.exit.unwrap_or(default.exit),
    };
    if budget.seconds == 0 || budget.total == 0 || budget.states == 0 {
        return Err(miette!(
            "anabasis.toml: [check.budget] seconds, total and states must be at least 1"
        ));
    }
    // A model over its budget is never a pass: 0 would let it be one.
    if budget.exit == 0 {
        return Err(miette!(
            "anabasis.toml: [check.budget] exit must not be 0: a model over its budget is not covered, never a pass"
        ));
    }
    Ok(budget)
}

fn values(config: &config::Config) -> Result<(i64, i64), Report> {
    match config.check.values {
        None => Ok(check::DEFAULT_VALUES),
        Some([lo, hi]) if lo < hi && (hi - lo) <= 64 => Ok((lo, hi)),
        Some([lo, hi]) => Err(miette!(
            "anabasis.toml: [check] values = [{lo}, {hi}] must be a range with the first below the second, and at most 64 apart"
        )),
    }
}

fn instances(config: &config::Config) -> Result<u32, Report> {
    match config.check.instances.unwrap_or(check::DEFAULT_INSTANCES) {
        0 => Err(miette!(
            "anabasis.toml: [check] instances must be at least 1"
        )),
        n => Ok(n),
    }
}

/// A project read: its IR, its configuration, its database adapter, and
/// its named functions.
struct Loaded {
    ir: ir::Ir,
    calls: check::report::CallCounts,
    config: config::Config,
    database: &'static dyn adapter::Database,
    functions: baseline::Functions,
}

fn load(dir: &Path) -> Result<Loaded, Report> {
    load_with(dir, None)
}

/// [`load`], with one source file's text replaced in memory
/// ([`project::Project::load_with`]).
fn load_with(dir: &Path, replaced: Option<(&str, &str)>) -> Result<Loaded, Report> {
    let allocator = Allocator::default();
    let project = project::Project::load_with(&allocator, dir, replaced)?;
    check_config(&project)?;
    let promises = promises::read(&project)?;
    let (ir, calls) = extract::extract(&project, &promises)?;
    let functions = baseline::Functions::of(&project);
    Ok(Loaded {
        ir,
        calls,
        functions,
        database: project.database,
        config: project.config,
    })
}

/// Writes `anabasis.d.ts` (the declarations the promises file is checked
/// against) and `anabasis.trace.ts` (the instrumentation `conform` reads the
/// traces of) into the project at `dir`, and a starter `anabasis.promises.ts`
/// when there is none. Returns the files written.
pub fn init(dir: &Path) -> Result<Vec<PathBuf>, Report> {
    let root = dir
        .canonicalize()
        .map_err(|e| miette!("cannot open project {}: {e}", dir.display()))?;
    let mut written = Vec::new();
    let decl = root.join(promises::DECLARATIONS_FILE);
    std::fs::write(&decl, promises::DECLARATIONS)
        .map_err(|e| miette!("cannot write {}: {e}", decl.display()))?;
    written.push(decl);
    let trace = root.join(conform::trace::FILE);
    std::fs::write(&trace, conform::trace::SOURCE)
        .map_err(|e| miette!("cannot write {}: {e}", trace.display()))?;
    written.push(trace);
    let file = root.join(promises::FILE);
    if !file.exists() {
        std::fs::write(&file, promises::STARTER)
            .map_err(|e| miette!("cannot write {}: {e}", file.display()))?;
        written.push(file);
    }
    Ok(written)
}

/// `anabasis.toml` may only name entities and statuses that exist.
fn check_config(project: &project::Project<'_>) -> Result<(), Report> {
    for (name, entity) in &project.config.entities {
        let states = project
            .schema
            .model(name)
            .and_then(|m| m.field("status"))
            .and_then(|f| project.schema.enum_def(&f.ty));
        let Some(states) = states else {
            return Err(miette!(
                "anabasis.toml: `{name}` is not a model with a `status` enum in prisma/schema.prisma"
            ));
        };
        for terminal in &entity.terminal {
            if !states.values.iter().any(|(v, _)| v == terminal) {
                return Err(miette!(
                    "anabasis.toml: `{terminal}` is not a status of {name} (it has {})",
                    states
                        .values
                        .iter()
                        .map(|(v, _)| v.as_str())
                        .collect::<Vec<_>>()
                        .join(", ")
                ));
            }
        }
    }
    Ok(())
}
