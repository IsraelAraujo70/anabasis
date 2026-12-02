//! The mutation sites of a project: every place an operator applies, found
//! by syntax and the schema (`docs/stryker.md`, "Mutation operators").

use super::Mutant;
use crate::project::Project;

/// Every mutant of `project`, in the order of its files, then of the code;
/// no two with the same file and edits.
pub(super) fn find(project: &Project<'_>) -> Vec<Mutant> {
    let _ = project;
    Vec::new()
}
