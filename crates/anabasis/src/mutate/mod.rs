//! Mutation testing of a project's promises (`anabasis mutate`, the
//! prototype of #147): plant one small concurrency bug at a time in the
//! code, check the promises on each mutant with the built-in checker, and
//! report the mutants no promise noticed. `docs/stryker.md` is the design:
//! the operators, how a mutant maps to the promises that cover it, the
//! statuses and the score.
//!
//! [`sites`] finds the mutants of a project, [`run`] checks them against
//! the original and gives each a status, [`report`] scores and renders.

mod report;
mod run;
mod sites;

use std::path::Path;

use miette::Report as Error;
use oxc_allocator::Allocator;
use serde::Serialize;

use crate::baseline::Entry;
use crate::ir::Loc;

pub use report::render;

/// The version of the JSON report: 0 while the format is the prototype's
/// and may change without a version.
pub const VERSION: u32 = 0;

/// What a mutant changes (`docs/stryker.md`, "Mutation operators").
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum Operator {
    /// The `status` condition of a conditional write.
    DropStatusGuard,
    /// Another condition of a conditional write: a number tested, a token,
    /// a filter on a related row.
    RelaxConditionalUpdate,
    /// A `FOR UPDATE` or advisory lock statement.
    DropRowLock,
    /// The transaction around a callback (direct `$transaction` or a
    /// configured/ambient wrapper), which then runs on the plain client.
    UnwrapTransaction,
    /// A status test in an `if` that throws or returns early.
    DropStatusCheck,
    /// A conditional-update or claim `count` check (`count === 0` or
    /// `count === 1` / `count > 0`).
    DropCountCheck,
    /// A `status: { in: [...] }` filter widened with another status.
    WidenStatusList,
    /// An advisory lock key changed so callers no longer share the key.
    ChangeLockKey,
    /// An idempotency marker (`createMany({ ..., skipDuplicates: true })`
    /// together with its count check) removed.
    DropIdempotencyMarker,
    /// A write inside an ambient transaction moved into its following
    /// `afterCommit` hook.
    MoveWriteAfterCommit,
}

impl Operator {
    pub const ALL: [Operator; 10] = [
        Operator::DropStatusGuard,
        Operator::RelaxConditionalUpdate,
        Operator::DropRowLock,
        Operator::UnwrapTransaction,
        Operator::DropStatusCheck,
        Operator::DropCountCheck,
        Operator::WidenStatusList,
        Operator::ChangeLockKey,
        Operator::DropIdempotencyMarker,
        Operator::MoveWriteAfterCommit,
    ];

    /// The name in the report and of `--operator`.
    pub fn name(self) -> &'static str {
        match self {
            Operator::DropStatusGuard => "drop-status-guard",
            Operator::RelaxConditionalUpdate => "relax-conditional-update",
            Operator::DropRowLock => "drop-row-lock",
            Operator::UnwrapTransaction => "unwrap-transaction",
            Operator::DropStatusCheck => "drop-status-check",
            Operator::DropCountCheck => "drop-count-check",
            Operator::WidenStatusList => "widen-status-list",
            Operator::ChangeLockKey => "change-lock-key",
            Operator::DropIdempotencyMarker => "drop-idempotency-marker",
            Operator::MoveWriteAfterCommit => "move-write-after-commit",
        }
    }

    pub fn named(name: &str) -> Option<Operator> {
        Operator::ALL.into_iter().find(|o| o.name() == name)
    }
}

/// One replacement in a file: the bytes `start..end` become `text`.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct Edit {
    pub start: usize,
    pub end: usize,
    pub text: String,
}

/// One mutant: the project with the edits applied to one file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Mutant {
    pub operator: Operator,
    /// Where the removed code starts. `at.file` is the mutated file,
    /// relative to the project root.
    pub at: Loc,
    /// What the mutant does, for a person: "removes `status: X` from the
    /// `where` of order.updateMany".
    pub what: String,
    /// In the file's order, not overlapping.
    #[serde(skip)]
    pub edits: Vec<Edit>,
}

impl Mutant {
    /// `operator@file:line:column`: one per mutant of a project.
    pub fn id(&self) -> String {
        format!("{}@{}", self.operator.name(), self.at)
    }

    /// The mutated text of the file whose text is `source`.
    pub fn apply(&self, source: &str) -> String {
        let mut out = String::with_capacity(source.len());
        let mut from = 0;
        for edit in &self.edits {
            out.push_str(&source[from..edit.start]);
            out.push_str(&edit.text);
            from = edit.end;
        }
        out.push_str(&source[from..]);
        out
    }
}

/// What the promises said of a mutant (`docs/stryker.md`, "Statuses and
/// the score").
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    /// A promise has a finding the original does not have.
    Killed,
    /// A model changed, every changed model was checked, no finding is new.
    Survived,
    /// No model changed: no promise reads the mutated code.
    NotCovered,
    /// The extractor does not follow the mutated code: no verdict.
    NotModeled,
    /// The mutant does not parse or does not extract: no verdict.
    Invalid,
    /// A model over its budget, or a checker error: no verdict.
    Unknown,
}

/// A mutant and its status.
#[derive(Debug, Clone, Serialize)]
pub struct Outcome {
    pub id: String,
    #[serde(flatten)]
    pub mutant: Mutant,
    pub status: Status,
    /// The slices whose model the mutant changed (`check::Slice::key`).
    pub covered_by: Vec<String>,
    /// The findings the original does not have, named as the baseline
    /// names them.
    pub killed_by: Vec<Entry>,
    /// For a mutant with no verdict: why.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub why: Option<String>,
}

/// The counts and the two scores. A score is `None` with nothing to divide
/// by.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Score {
    pub mutants: usize,
    pub killed: usize,
    pub survived: usize,
    pub not_covered: usize,
    pub not_modeled: usize,
    pub invalid: usize,
    pub unknown: usize,
    /// killed / (killed + survived + not covered).
    pub score: Option<f64>,
    /// killed / (killed + survived).
    pub covered_score: Option<f64>,
}

/// What the mutants are compared with.
#[derive(Debug, Clone, Serialize)]
pub struct Original {
    /// How many findings the unmutated project has.
    pub findings: usize,
    /// The slices over their budget on the unmutated project: a mutant
    /// that may be in one of them has no verdict.
    pub too_large: Vec<String>,
}

/// The report of `anabasis mutate`.
#[derive(Debug, Clone, Serialize)]
pub struct Report {
    pub mutate: u32,
    pub checker: String,
    pub score: Score,
    pub original: Original,
    /// In the order of the files, then of the code.
    pub mutants: Vec<Outcome>,
    pub notes: Vec<String>,
    /// The exit status when a mutant has no verdict (`[check.budget] exit`).
    #[serde(skip)]
    pub no_verdict_exit: u8,
}

impl Report {
    /// 0 only when every mutant was killed; 1 when one survived or is not
    /// covered; otherwise the budget's exit status when one has no verdict.
    pub fn exit_code(&self) -> u8 {
        let s = &self.score;
        if s.survived + s.not_covered > 0 {
            1
        } else if s.not_modeled + s.invalid + s.unknown > 0 {
            self.no_verdict_exit
        } else {
            0
        }
    }
}

/// What `anabasis mutate` was asked for.
#[derive(Debug, Clone, Default)]
pub struct Options {
    /// Only these operators; empty for all.
    pub operators: Vec<Operator>,
    /// Only the models of these entities (as `check --entity`); empty for
    /// all.
    pub entities: Vec<String>,
}

/// Every mutant of the project at `dir`, in the order of its files, then
/// of the code.
pub fn generate(dir: &Path) -> Result<Vec<Mutant>, Error> {
    let allocator = Allocator::default();
    let project = crate::project::Project::load(&allocator, dir)?;
    Ok(sites::find(&project))
}

/// Mutates the project at `dir` and checks its promises on every mutant,
/// on the built-in checker.
pub fn mutate_project(dir: &Path, options: &Options) -> Result<Report, Error> {
    let mut mutants = generate(dir)?;
    let sites = mutants.len();
    if !options.operators.is_empty() {
        mutants.retain(|m| options.operators.contains(&m.operator));
    }
    let left_out = sites - mutants.len();
    let mut report = check_mutants(dir, options, mutants)?;
    if left_out > 0 {
        report.notes.push(format!(
            "only the selected operators ran (--operator): {left_out} mutant(s) of the others were not made, and the score is of these operators alone"
        ));
    }
    Ok(report)
}

/// Checks the promises of the project at `dir` on each of `mutants`
/// (whatever `options.operators` says), on the built-in checker.
pub fn check_mutants(dir: &Path, options: &Options, mutants: Vec<Mutant>) -> Result<Report, Error> {
    run::run(dir, &options.entities, mutants)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mutant(edits: Vec<Edit>) -> Mutant {
        Mutant {
            operator: Operator::DropStatusGuard,
            at: Loc {
                file: "src/a.ts".into(),
                line: 3,
                column: 7,
            },
            what: String::new(),
            edits,
        }
    }

    #[test]
    fn edits_replace_their_bytes_and_nothing_else() {
        let m = mutant(vec![
            Edit {
                start: 2,
                end: 4,
                text: "  ".into(),
            },
            Edit {
                start: 6,
                end: 7,
                text: ")(c)".into(),
            },
        ]);
        assert_eq!(m.apply("abCDef)g"), "ab  ef)(c)g");
        assert_eq!(m.id(), "drop-status-guard@src/a.ts:3:7");
    }

    #[test]
    fn every_operator_has_its_own_name() {
        for op in Operator::ALL {
            assert_eq!(Operator::named(op.name()), Some(op));
            assert_eq!(
                serde_json::to_value(op).unwrap(),
                serde_json::Value::String(op.name().into())
            );
        }
        assert_eq!(Operator::named("drop"), None);
    }
}
