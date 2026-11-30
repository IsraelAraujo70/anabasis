//! anabasis reads a NestJS + Prisma backend, extracts what can affect each
//! status, and model-checks promises about it.
//!
//! [`extract`] is milestone M1: project in, [`ir::Ir`] out. [`check`] is M2:
//! IR in, a TLA+ model per entity, a model checker run on it, and a verdict
//! per promise out. M3 checks again only what changed: [`check_changed`]
//! against an earlier commit, [`watch`] on every save.

pub mod check;
mod config;
mod extract;
mod git;
pub mod ir;
pub mod mermaid;
mod project;
mod schema;
pub mod watch;

use std::path::{Path, PathBuf};

use miette::{Report, miette};
use oxc_allocator::Allocator;

/// Extracts the IR of the project at `dir`: the directory holding
/// `prisma/schema.prisma` and (optionally) `anabasis.toml`.
pub fn extract(dir: &Path) -> Result<ir::Ir, Report> {
    load(dir).map(|(ir, _)| ir)
}

/// Extracts the project at `dir` and checks every promise with `checker`,
/// keeping the generated models in `out` when given.
pub fn check_project(
    dir: &Path,
    checker: check::Checker,
    out: Option<PathBuf>,
) -> Result<check::Report, Report> {
    let (ir, config) = load(dir)?;
    check::check(
        &ir,
        &check::Options {
            checker,
            instances: instances(&config)?,
            out,
        },
    )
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
    let (ir, config) = load(dir)?;
    let opts = check::Options {
        checker,
        instances: instances(&config)?,
        out,
    };
    let base = git::snapshot(dir, rev)?;
    let read = match &base.incomplete {
        Some(why) => Err(miette!("{why}")),
        None => load(&base.project).and_then(|(ir, config)| {
            let slices = check::slices(&ir, instances(&config)?);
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
    report.notes = notes;
    Ok(report)
}

fn instances(config: &config::Config) -> Result<u32, Report> {
    match config.check.instances.unwrap_or(check::DEFAULT_INSTANCES) {
        0 => Err(miette!(
            "anabasis.toml: [check] instances must be at least 1"
        )),
        n => Ok(n),
    }
}

fn load(dir: &Path) -> Result<(ir::Ir, config::Config), Report> {
    let allocator = Allocator::default();
    let project = project::Project::load(&allocator, dir)?;
    check_config(&project)?;
    let ir = extract::extract(&project);
    Ok((ir, project.config))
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
