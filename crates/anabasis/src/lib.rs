//! anabasis reads a NestJS + Prisma backend, extracts what can affect each
//! status, and (from M2 on) model-checks promises about it.
//!
//! [`extract`] is milestone M1: project in, [`ir::Ir`] out.

mod config;
mod extract;
pub mod ir;
pub mod mermaid;
mod project;
mod schema;

use std::path::Path;

use miette::{Report, miette};
use oxc_allocator::Allocator;

/// Extracts the IR of the project at `dir`: the directory holding
/// `prisma/schema.prisma` and (optionally) `anabasis.toml`.
pub fn extract(dir: &Path) -> Result<ir::Ir, Report> {
    let allocator = Allocator::default();
    let project = project::Project::load(&allocator, dir)?;
    check_config(&project)?;
    Ok(extract::extract(&project))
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
