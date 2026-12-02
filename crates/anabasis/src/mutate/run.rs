//! Checks each mutant against the original and gives it a status
//! (`docs/stryker.md`, "Statuses and the score").

use std::path::Path;

use miette::{Report as Error, miette};

use super::{Mutant, Report};

/// The report of `mutants` on the project at `dir`, checking only the
/// models of `entities` (all when empty).
pub(super) fn run(dir: &Path, entities: &[String], mutants: Vec<Mutant>) -> Result<Report, Error> {
    let _ = (dir, entities, mutants);
    Err(miette!("anabasis mutate is not implemented yet"))
}
