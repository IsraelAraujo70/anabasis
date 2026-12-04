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
mod typecheck;

use std::cmp::Ordering;
use std::path::Path;

use miette::{Report as Error, miette};
use oxc_allocator::Allocator;
use serde::Serialize;

use crate::adapter::prisma;
use crate::adapter::table::TableAccess;
use crate::baseline::Entry;
use crate::check::RefinementViolationKind;
use crate::ir::Loc;

pub use crate::config::TypecheckMode;
pub use report::render;

/// The version of the JSON report (`docs/formats.md`).
pub const VERSION: u32 = 2;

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

/// One new finding that killed a mutant: a built-in promise, a user promise
/// (`promise/<name>`), or a hand-written refinement spec (`refinement/<name>`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Kill {
    /// A built-in promise name, `promise/<name>`, or `refinement/<name>`.
    pub promise: String,
    pub entity: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub file: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub function: Option<String>,
    /// `FROM -> TO` (for built-in transition promises).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub transition: Option<String>,
    /// Status name (for `no-dead-state`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub state: Option<String>,
    /// `unreachable` or `dead-end` (for `no-dead-state`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dead: Option<String>,
    /// Refinement violation kind: `init`, `step`, `invariant`, or `property`
    /// (for `refinement/<name>`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub kind: Option<RefinementViolationKind>,
    /// Violated abstract property or obligation label (for `refinement/<name>`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub property: Option<String>,
    /// Whether the finding sits at code the extractor does not follow
    /// (internal to `mutate` so opaque findings become `not_modeled` and
    /// never appear in `killed_by`).
    #[serde(skip)]
    pub opaque: bool,
}

fn kind_rank(kind: Option<RefinementViolationKind>) -> Option<u8> {
    kind.map(|k| match k {
        RefinementViolationKind::Init => 0,
        RefinementViolationKind::Step => 1,
        RefinementViolationKind::Invariant => 2,
        RefinementViolationKind::Property => 3,
    })
}

impl Ord for Kill {
    fn cmp(&self, other: &Self) -> Ordering {
        self.promise
            .cmp(&other.promise)
            .then_with(|| self.entity.cmp(&other.entity))
            .then_with(|| self.file.cmp(&other.file))
            .then_with(|| self.function.cmp(&other.function))
            .then_with(|| self.transition.cmp(&other.transition))
            .then_with(|| self.state.cmp(&other.state))
            .then_with(|| self.dead.cmp(&other.dead))
            .then_with(|| kind_rank(self.kind).cmp(&kind_rank(other.kind)))
            .then_with(|| self.property.cmp(&other.property))
            .then_with(|| self.opaque.cmp(&other.opaque))
    }
}

impl PartialOrd for Kill {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl From<Entry> for Kill {
    fn from(e: Entry) -> Self {
        Kill {
            promise: e.promise,
            entity: e.entity,
            file: e.file,
            function: e.function,
            transition: e.transition,
            state: e.state,
            dead: e.dead,
            kind: None,
            property: None,
            opaque: e.opaque,
        }
    }
}

impl From<&Entry> for Kill {
    fn from(e: &Entry) -> Self {
        Kill::from(e.clone())
    }
}

/// A mutant and its status.
#[derive(Debug, Clone, Serialize)]
pub struct Outcome {
    pub id: String,
    #[serde(flatten)]
    pub mutant: Mutant,
    pub status: Status,
    /// The slices whose model the mutant changed (`check::Slice::key` or
    /// `check::refine::RefinementSlice::key`).
    pub covered_by: Vec<String>,
    /// The findings the original does not have (built-in promises, user
    /// promises, and hand-written refinement specs).
    pub killed_by: Vec<Kill>,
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

/// The configured minimum overall score threshold and whether the run met it.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Threshold {
    /// Minimum overall mutation score as a ratio in `[0.0, 1.0]` (the same
    /// scale as [`Score::score`]; `--min-score 80` is `0.8`).
    pub min_score: f64,
    /// Whether `score.score` met `min_score`; `None` (`null` in JSON) when
    /// there are no scored mutants (`score.score` is `None`).
    pub met: Option<bool>,
}

impl Threshold {
    /// Evaluates a validated percentage threshold (`0.0..=100.0`) against `score`.
    ///
    /// Uses exact decimal rational comparison on `min_score_pct`'s shortest
    /// decimal representation (`killed * 100 * den >= num * scored` in `u128`)
    /// so exact decimal boundaries (such as `161/250` at `64.4%` or `33/375`
    /// at `8.8%`) never suffer binary floating-point rounding drift or
    /// contradict `score.score >= threshold.min_score`.
    pub(crate) fn evaluate(min_score_pct: f64, score: &Score) -> Self {
        let pct = if min_score_pct == 0.0 {
            0.0
        } else {
            min_score_pct
        };
        let scored = score.killed + score.survived + score.not_covered;
        let met = (scored > 0).then(|| meets_percent(score.killed, scored, pct));
        Threshold {
            min_score: pct / 100.0,
            met,
        }
    }
}

/// Exact comparison of `killed / scored >= pct / 100` using the shortest
/// decimal representation of `pct` in `u128` arithmetic (falling back to `f64`
/// only if `pct` has more fractional digits than fit in `u128`).
fn meets_percent(killed: usize, scored: usize, pct: f64) -> bool {
    if let Some((num, den)) = parse_decimal_rational(&pct.to_string())
        && let Some(lhs) = (killed as u128)
            .checked_mul(100)
            .and_then(|v| v.checked_mul(den))
        && let Some(rhs) = num.checked_mul(scored as u128)
    {
        return lhs >= rhs;
    }
    (killed as f64 / scored as f64) >= (pct / 100.0)
}

/// Parses a non-negative plain decimal string (`"64.4"`, `"0"`, `"100"`) into
/// `(numerator, denominator)` with `denominator = 10^frac_digits`.
fn parse_decimal_rational(s: &str) -> Option<(u128, u128)> {
    let (int_part, frac_part) = match s.split_once('.') {
        Some((i, f)) => (i, f),
        None => (s, ""),
    };
    if int_part.is_empty()
        || !int_part.bytes().all(|b| b.is_ascii_digit())
        || !frac_part.bytes().all(|b| b.is_ascii_digit())
    {
        return None;
    }
    let frac_trimmed = frac_part.trim_end_matches('0');
    let mut digits = String::with_capacity(int_part.len() + frac_trimmed.len());
    digits.push_str(int_part);
    digits.push_str(frac_trimmed);
    let num: u128 = digits.parse().ok()?;
    let den: u128 = 10_u128.checked_pow(u32::try_from(frac_trimmed.len()).ok()?)?;
    Some((num, den))
}

/// Validates a mutation score threshold percentage (`0.0..=100.0`, finite).
pub fn validate_min_score(value: f64, source: &str) -> Result<f64, Error> {
    if !value.is_finite() || !(0.0..=100.0).contains(&value) {
        return Err(miette!(
            "{source}: must be a finite percentage between 0 and 100 (got {value})"
        ));
    }
    Ok(if value == 0.0 { 0.0 } else { value })
}

/// The report of `anabasis mutate`.
#[derive(Debug, Clone, Serialize)]
pub struct Report {
    pub mutate: u32,
    pub checker: String,
    pub score: Score,
    /// Present when a minimum score threshold is configured via `--min-score`
    /// or `[mutate] min_score` in `anabasis.toml`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub threshold: Option<Threshold>,
    pub original: Original,
    /// In the order of the files, then of the code.
    pub mutants: Vec<Outcome>,
    pub notes: Vec<String>,
    /// The exit status when a mutant has no verdict (`[check.budget] exit`).
    #[serde(skip)]
    pub no_verdict_exit: u8,
}

impl Report {
    /// Without a threshold: 0 when every mutant was killed (or no mutant was
    /// checked), 1 when one survived or is not covered, otherwise
    /// `no_verdict_exit` when one has no verdict.
    ///
    /// With a threshold: 1 when there are scored mutants and `score` is below
    /// the threshold (`not_covered` counts in `score`'s denominator); otherwise
    /// `no_verdict_exit` when any mutant has no verdict (`not_modeled`,
    /// `invalid`, or `unknown`); otherwise 0.
    pub fn exit_code(&self) -> u8 {
        let s = &self.score;
        let failed = match &self.threshold {
            Some(t) => t.met == Some(false),
            None => s.survived + s.not_covered > 0,
        };
        if failed {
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
    /// Minimum overall mutation score percentage (`0..=100`, `--min-score`).
    /// Overrides `[mutate] min_score` in `anabasis.toml`.
    pub min_score: Option<f64>,
    /// Whether to typecheck each mutant with the project's `tsc`
    /// (`--typecheck`). Overrides `[mutate] typecheck` in `anabasis.toml`.
    pub typecheck: Option<TypecheckMode>,
}

/// Every mutant of the project at `dir`, in the order of its files, then
/// of the code.
pub fn generate(dir: &Path) -> Result<Vec<Mutant>, Error> {
    generate_with_data(dir, &prisma::PRISMA)
}

/// [`generate`], interpreting data-access calls with `data` instead of the
/// default Prisma table.
pub fn generate_with_data(dir: &Path, data: &'static TableAccess) -> Result<Vec<Mutant>, Error> {
    let allocator = Allocator::default();
    let mut project = crate::project::Project::load(&allocator, dir)?;
    project.data = data;
    Ok(sites::find(&project))
}

/// Mutates the project at `dir` and checks its promises on every mutant,
/// on the built-in checker.
pub fn mutate_project(dir: &Path, options: &Options) -> Result<Report, Error> {
    mutate_project_with_data(dir, options, &prisma::PRISMA)
}

/// [`mutate_project`], interpreting data-access calls with `data` instead of
/// the default Prisma table.
pub fn mutate_project_with_data(
    dir: &Path,
    options: &Options,
    data: &'static TableAccess,
) -> Result<Report, Error> {
    let mut mutants = generate_with_data(dir, data)?;
    let sites = mutants.len();
    if !options.operators.is_empty() {
        mutants.retain(|m| options.operators.contains(&m.operator));
    }
    let left_out = sites - mutants.len();
    let mut report = check_mutants_with_data(dir, options, mutants, data)?;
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
    check_mutants_with_data(dir, options, mutants, &prisma::PRISMA)
}

/// [`check_mutants`], interpreting data-access calls with `data` instead of
/// the default Prisma table.
pub fn check_mutants_with_data(
    dir: &Path,
    options: &Options,
    mutants: Vec<Mutant>,
    data: &'static TableAccess,
) -> Result<Report, Error> {
    if let Some(min_score) = options.min_score {
        validate_min_score(min_score, "--min-score")?;
    }
    run::run(dir, options, mutants, data)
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

    fn report_with_counts(
        killed: usize,
        survived: usize,
        not_covered: usize,
        not_modeled: usize,
        invalid: usize,
        unknown: usize,
        min_score_pct: Option<f64>,
    ) -> Report {
        let scored = killed + survived + not_covered;
        let covered = killed + survived;
        let score = Score {
            mutants: killed + survived + not_covered + not_modeled + invalid + unknown,
            killed,
            survived,
            not_covered,
            not_modeled,
            invalid,
            unknown,
            score: (scored > 0).then(|| killed as f64 / scored as f64),
            covered_score: (covered > 0).then(|| killed as f64 / covered as f64),
        };
        let threshold = min_score_pct.map(|pct| Threshold::evaluate(pct, &score));
        Report {
            mutate: VERSION,
            checker: "everystate".into(),
            score,
            threshold,
            original: Original {
                findings: 0,
                too_large: Vec::new(),
            },
            mutants: Vec::new(),
            notes: Vec::new(),
            no_verdict_exit: 3,
        }
    }

    #[test]
    fn validate_min_score_accepts_bounds_and_rejects_invalid() {
        assert_eq!(validate_min_score(0.0, "test").unwrap(), 0.0);
        assert_eq!(
            validate_min_score(-0.0, "test").unwrap().to_bits(),
            0.0_f64.to_bits()
        );
        assert_eq!(validate_min_score(50.5, "test").unwrap(), 50.5);
        assert_eq!(validate_min_score(100.0, "test").unwrap(), 100.0);
        for bad in [
            -0.001,
            -1.0,
            100.001,
            101.0,
            f64::NAN,
            f64::INFINITY,
            f64::NEG_INFINITY,
        ] {
            assert!(
                validate_min_score(bad, "test").is_err(),
                "expected invalid min_score {bad:?} to be rejected"
            );
        }
    }

    #[test]
    fn threshold_exit_code_covers_all_boundaries() {
        // Empty mutants: met is None, exit 0 (no no-verdict mutants).
        let empty = report_with_counts(0, 0, 0, 0, 0, 0, Some(80.0));
        assert_eq!(empty.threshold.as_ref().unwrap().met, None);
        assert_eq!(empty.exit_code(), 0);

        // Only no-verdict mutants: met is None, exit 3 (never a false pass).
        let all_unknown = report_with_counts(0, 0, 0, 0, 0, 2, Some(80.0));
        assert_eq!(all_unknown.threshold.as_ref().unwrap().met, None);
        assert_eq!(all_unknown.exit_code(), 3);
        let all_invalid = report_with_counts(0, 0, 0, 0, 1, 0, Some(0.0));
        assert_eq!(all_invalid.threshold.as_ref().unwrap().met, None);
        assert_eq!(all_invalid.exit_code(), 3);

        // 0% threshold passes 0% score when no no-verdict mutants exist.
        let zero_pass = report_with_counts(0, 2, 1, 0, 0, 0, Some(0.0));
        assert_eq!(zero_pass.threshold.as_ref().unwrap().met, Some(true));
        assert_eq!(zero_pass.exit_code(), 0);

        // Exact boundary: 4 of 5 = 80%, 29 of 100 = 29%, plus decimal cases
        // where binary f64 rounds upward (161/250 = 64.4%, 33/375 = 8.8%).
        let exact_80 = report_with_counts(4, 1, 0, 0, 0, 0, Some(80.0));
        assert_eq!(exact_80.threshold.as_ref().unwrap().met, Some(true));
        assert_eq!(exact_80.exit_code(), 0);
        let exact_29 = report_with_counts(29, 71, 0, 0, 0, 0, Some(29.0));
        assert_eq!(exact_29.threshold.as_ref().unwrap().met, Some(true));
        assert_eq!(exact_29.exit_code(), 0);
        let exact_64_4 = report_with_counts(161, 89, 0, 0, 0, 0, Some(64.4));
        assert_eq!(exact_64_4.score.score, Some(0.644));
        assert_eq!(exact_64_4.threshold.as_ref().unwrap().min_score, 0.644);
        assert_eq!(exact_64_4.threshold.as_ref().unwrap().met, Some(true));
        assert_eq!(exact_64_4.exit_code(), 0);
        let below_64_4 = report_with_counts(160, 90, 0, 0, 0, 0, Some(64.4));
        assert_eq!(below_64_4.threshold.as_ref().unwrap().met, Some(false));
        assert_eq!(below_64_4.exit_code(), 1);
        let exact_8_8 = report_with_counts(33, 342, 0, 0, 0, 0, Some(8.8));
        assert_eq!(exact_8_8.threshold.as_ref().unwrap().met, Some(true));
        assert_eq!(exact_8_8.exit_code(), 0);

        // Above and below boundary.
        let below = report_with_counts(4, 1, 0, 0, 0, 0, Some(80.01));
        assert_eq!(below.threshold.as_ref().unwrap().met, Some(false));
        assert_eq!(below.exit_code(), 1);
        let above = report_with_counts(4, 1, 0, 0, 0, 0, Some(79.99));
        assert_eq!(above.threshold.as_ref().unwrap().met, Some(true));
        assert_eq!(above.exit_code(), 0);

        // `not_covered` counts in `score`'s denominator (50% overall vs 100% covered).
        let uncovered_fails = report_with_counts(1, 0, 1, 0, 0, 0, Some(80.0));
        assert_eq!(uncovered_fails.score.covered_score, Some(1.0));
        assert_eq!(uncovered_fails.score.score, Some(0.5));
        assert_eq!(uncovered_fails.threshold.as_ref().unwrap().met, Some(false));
        assert_eq!(uncovered_fails.exit_code(), 1);

        // Threshold met with `unknown` still exits `no_verdict_exit` (3), never 0.
        let met_with_unknown = report_with_counts(4, 1, 0, 0, 0, 1, Some(80.0));
        assert_eq!(met_with_unknown.threshold.as_ref().unwrap().met, Some(true));
        assert_eq!(met_with_unknown.exit_code(), 3);

        // Threshold failed with `unknown` exits 1 (failure takes precedence over no-verdict).
        let fail_with_unknown = report_with_counts(3, 2, 0, 0, 0, 1, Some(80.0));
        assert_eq!(
            fail_with_unknown.threshold.as_ref().unwrap().met,
            Some(false)
        );
        assert_eq!(fail_with_unknown.exit_code(), 1);

        // No threshold preserves default behavior: any survivor/not_covered exits 1.
        let default_surv = report_with_counts(4, 1, 0, 0, 0, 0, None);
        assert_eq!(default_surv.exit_code(), 1);
        let default_ok = report_with_counts(4, 0, 0, 0, 0, 0, None);
        assert_eq!(default_ok.exit_code(), 0);
        let default_no_verdict = report_with_counts(4, 0, 0, 0, 0, 1, None);
        assert_eq!(default_no_verdict.exit_code(), 3);
    }
}
