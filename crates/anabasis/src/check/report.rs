//! What `anabasis check` reports: a verdict per promise and entity, where
//! each violation happens, and a counterexample in the code's words.

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::{self, Write as _};
use std::time::Duration;

use serde::Serialize;

use super::model::{HAVOC_AT, Micro, Model, Outcome, StmtKind};
use super::run::{Exploration, Found, Over, TraceState};
use super::tla::EventKind;
use super::value::Value;
use crate::ir::{Assumption, Entity, FoundBy, Loc, Trigger, Uncovered, UserPromise};

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum Promise {
    TerminalIsFinal,
    TransitionIsGuarded,
    NoStaleTransition,
    NoDeadState,
    FollowsTransitionTable,
}

impl Promise {
    pub const ALL: [Promise; 5] = [
        Promise::TerminalIsFinal,
        Promise::TransitionIsGuarded,
        Promise::NoStaleTransition,
        Promise::NoDeadState,
        Promise::FollowsTransitionTable,
    ];

    pub fn name(self) -> &'static str {
        match self {
            Promise::TerminalIsFinal => "terminal-is-final",
            Promise::TransitionIsGuarded => "transition-is-guarded",
            Promise::NoStaleTransition => "no-stale-transition",
            Promise::NoDeadState => "no-dead-state",
            Promise::FollowsTransitionTable => "follows-transition-table",
        }
    }
}

impl fmt::Display for Promise {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub enum Verdict {
    #[serde(rename = "holds")]
    Holds,
    #[serde(rename = "violated")]
    Violated,
    #[serde(rename = "n/a")]
    NotApplicable,
    /// The model went over its budget before the checker explored all of
    /// it: nothing is known, so it is not covered. Never a pass.
    #[serde(rename = "too-large")]
    TooLarge,
}

impl fmt::Display for Verdict {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Verdict::Holds => "holds",
            Verdict::Violated => "violated",
            Verdict::NotApplicable => "n/a",
            Verdict::TooLarge => "too large, not covered",
        })
    }
}

/// The version of the JSON report (`check --format json`), in its `check`
/// field. `docs/formats.md` says when it goes up.
pub const VERSION: u32 = 13;

#[derive(Debug, Clone, Serialize)]
pub struct Report {
    /// [`VERSION`].
    pub check: u32,
    pub checker: String,
    pub entities: Vec<EntityReport>,
    /// User promises, in the promises file's order.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub promises: Vec<UserReport>,
    /// Hand-written TLA+ refinement checks, in `anabasis.toml` order (#25).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub refinements: Vec<RefinementReport>,
    /// Slices ([`super::Slice::key`]) not checked because nothing they
    /// depend on changed since `since` (`check --changed`).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub unchanged: Vec<String>,
    /// Slices not checked because `check --entity` left their entity out.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub not_selected: Vec<String>,
    /// The commit `unchanged` is relative to.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub since: Option<String>,
    /// About the run as a whole.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub notes: Vec<String>,
    /// Declared trust assumptions (`[trust]` in `anabasis.toml`) relied upon
    /// while extracting this project. Verdicts hold conditional on these.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub assumptions: Vec<Assumption>,
    /// Every entry point of the project, and what found it.
    pub entry_points: Vec<EntryPoint>,
    pub uncovered: Vec<Uncovered>,
    /// How the call sites the extractor went through were resolved.
    pub calls: CallCounts,
    /// What the project's baseline of known findings (`anabasis.baseline.toml`)
    /// says about the findings; absent when it has none.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub baseline: Option<BaselineSummary>,
    /// The exit code of `check` when a model is too large and no promise
    /// fails ([`Report::exit_code`]).
    #[serde(skip)]
    pub over_budget_exit: u8,
}

/// Call sites by what they ran (#66): one project function, one of several
/// chosen at run time (each followed as an alternative), or havoc (a callee
/// the extractor cannot follow, given database access; each one is listed in
/// `uncovered`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
pub struct CallCounts {
    pub one: usize,
    pub several: usize,
    pub havoc: usize,
}

/// An entry point of the project: a process of the IR.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct EntryPoint {
    pub process: String,
    pub trigger: Trigger,
    /// The framework adapter recognized it, or generic mode took it as an
    /// exported function or method that reaches the database.
    pub found_by: FoundBy,
    pub at: Loc,
}

/// How the findings compare with the baseline.
#[derive(Debug, Clone, Serialize)]
pub struct BaselineSummary {
    /// The baseline's file, relative to the project.
    pub file: String,
    /// Findings an entry accepts: one per offending transition, per
    /// unguarded write, per dead status, per step breaking a user promise.
    pub known: usize,
    /// Findings no entry accepts.
    pub new: usize,
    /// Entries no finding matched, as in the file.
    pub stale: Vec<crate::baseline::Entry>,
}

/// Whether the baseline accepts a finding.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Mark {
    Known,
    New,
}

impl fmt::Display for Mark {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Mark::Known => "known",
            Mark::New => "new",
        })
    }
}

impl Report {
    /// Whether `check` fails: with a baseline, when a finding is new (or a
    /// promise is violated with no finding to accept); without one, when a
    /// promise is violated.
    pub fn failed(&self) -> bool {
        let Some(baseline) = &self.baseline else {
            return self.violated();
        };
        let bare = |v: Verdict, findings: usize| v == Verdict::Violated && findings == 0;
        baseline.new > 0
            || self
                .entities
                .iter()
                .flat_map(|e| &e.promises)
                .any(|p| bare(p.verdict, p.findings.len()))
            || self
                .promises
                .iter()
                .any(|p| bare(p.verdict, p.findings.len()))
            || self
                .refinements
                .iter()
                .any(|r| r.verdict == Verdict::Violated)
    }

    /// Whether the budget stopped the model of any entity, user promise, or refinement.
    pub fn too_large(&self) -> bool {
        self.entities
            .iter()
            .flat_map(|e| &e.promises)
            .any(|p| p.verdict == Verdict::TooLarge)
            || self.promises.iter().any(|p| p.verdict == Verdict::TooLarge)
            || self
                .refinements
                .iter()
                .any(|r| r.verdict == Verdict::TooLarge)
    }

    /// The exit code of `check`: 1 when it [fails](Report::failed), else
    /// the configured one when a model is [too large](Report::too_large),
    /// else 0.
    pub fn exit_code(&self) -> u8 {
        if self.failed() {
            1
        } else if self.too_large() {
            self.over_budget_exit
        } else {
            0
        }
    }

    /// Whether any promise or refinement is violated on any entity.
    pub fn violated(&self) -> bool {
        self.entities
            .iter()
            .flat_map(|e| &e.promises)
            .any(|p| p.verdict == Verdict::Violated)
            || self.promises.iter().any(|p| p.verdict == Verdict::Violated)
            || self
                .refinements
                .iter()
                .any(|r| r.verdict == Verdict::Violated)
    }

    /// The verdict of `promise` over the whole project: violated on any
    /// entity, else too large on any, else holds on any, else n/a.
    pub fn verdict(&self, promise: Promise) -> Verdict {
        let verdicts: Vec<Verdict> = self
            .entities
            .iter()
            .flat_map(|e| &e.promises)
            .filter(|p| p.promise == promise)
            .map(|p| p.verdict)
            .collect();
        if verdicts.contains(&Verdict::Violated) {
            Verdict::Violated
        } else if verdicts.contains(&Verdict::TooLarge) {
            Verdict::TooLarge
        } else if verdicts.contains(&Verdict::Holds) {
            Verdict::Holds
        } else {
            Verdict::NotApplicable
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct EntityReport {
    pub entity: String,
    /// The entity's status field in the data model.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub at: Option<Loc>,
    pub processes: usize,
    pub instances: u32,
    /// Distinct states of the model, from the last (complete) run.
    pub states: u64,
    pub runs: usize,
    /// Wall time of the check, from the IR to the report.
    pub seconds: f64,
    pub notes: Vec<String>,
    pub promises: Vec<PromiseReport>,
    pub growth: Growth,
    /// With a declared scope: what its verdicts are about.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub scope: Option<ScopeReport>,
}

/// What the verdicts of a model are about under a declared scope.
#[derive(Debug, Clone, Serialize)]
pub struct ScopeReport {
    /// Entry points of the project in scope.
    pub in_scope: usize,
    /// Entry points of the project out of it.
    pub out_of_scope: usize,
    /// The ones out of it that this model would otherwise keep: each may
    /// break what the verdicts say holds.
    pub excluded: Vec<Excluded>,
}

/// An entry point the scope left out of a model that would keep it.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Excluded {
    pub process: String,
    pub trigger: Trigger,
    pub at: Loc,
    /// It creates, writes or may change rows the model holds, or makes a
    /// call a promise counts; otherwise it only reads or locks them.
    pub writes: bool,
}

/// Where a model's state space comes from: its bounds, whether the checker
/// used symmetry, and the local states one run of each process can be in
/// (largest first), the factor each process's runs multiply the states by.
#[derive(Debug, Clone, Serialize)]
pub struct Growth {
    pub rows: u32,
    pub symmetry: bool,
    pub by_process: Vec<(String, u64)>,
}

/// The [`Growth`] of a model, from its shape alone.
pub fn growth(model: &Model) -> Growth {
    let width = |(lo, hi): (i64, i64)| u64::try_from(hi - lo + 1).unwrap_or(1).max(1);
    let states = model.states.len() as u64;
    let mut by_process: Vec<(String, u64)> = model
        .procs
        .iter()
        .map(|p| {
            let pcs: BTreeSet<Option<usize>> =
                p.actions.iter().flat_map(|a| [a.from, a.to]).collect();
            let mut n = pcs.len().max(1) as u64;
            for f in &p.fields {
                let d = match f.kind {
                    super::model::FieldKind::Bind => states + 3,
                    super::model::FieldKind::Listed => states + 1,
                    super::model::FieldKind::Known => 1u64 << states.min(20),
                    super::model::FieldKind::Num
                    | super::model::FieldKind::Input
                    | super::model::FieldKind::Delta => width(model.values),
                    super::model::FieldKind::Id => u64::from(model.rows),
                    super::model::FieldKind::Slot => u64::from(model.rows) + 1,
                    super::model::FieldKind::Took => 2,
                    super::model::FieldKind::Msg => u64::from(model.msgs) + 1,
                    super::model::FieldKind::Pend => u64::try_from(model.cap).unwrap_or(1) + 1,
                    // An outcome, `nothing` or another one.
                    super::model::FieldKind::Outcome => {
                        model
                            .providers
                            .iter()
                            .map(|p| p.outcomes.len())
                            .max()
                            .unwrap_or(0) as u64
                            + 2
                    }
                };
                n = n.saturating_mul(d);
            }
            (p.id.clone(), n)
        })
        .collect();
    by_process.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    Growth {
        rows: model.rows,
        symmetry: model.symmetry,
        by_process,
    }
}

fn growth_line(g: &Growth, instances: u32) -> String {
    let top: Vec<String> = g
        .by_process
        .iter()
        .take(3)
        .map(|(id, n)| format!("{id} ({n})"))
        .collect();
    format!(
        "  states: {} row(s), {} runs each, symmetry {}; local states per run, largest first: {}",
        g.rows,
        instances,
        if g.symmetry { "on" } else { "off" },
        if top.is_empty() {
            "-".into()
        } else {
            top.join(", ")
        }
    )
}

#[derive(Debug, Clone, Serialize)]
pub struct PromiseReport {
    pub promise: Promise,
    pub verdict: Verdict,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub why: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub findings: Vec<Finding>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Finding {
    /// Transitions a write can make that break the promise.
    Write {
        at: Loc,
        /// The named function holding the write (`Class.method`), from the
        /// source; absent when checked from an IR alone.
        #[serde(skip_serializing_if = "Option::is_none")]
        function: Option<String>,
        transitions: Vec<TransitionFinding>,
    },
    /// Transitions the model's single havoc step can make, shared across
    /// every havoc place that has no event of its own for this promise.
    Havoc {
        places: Vec<HavocPlace>,
        transitions: Vec<HavocTransition>,
    },
    /// A write that enforces nothing about the status it starts from.
    Unguarded {
        at: Loc,
        #[serde(skip_serializing_if = "Option::is_none")]
        function: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        baseline: Option<Mark>,
    },
    /// A status no run reaches, or one with no way out.
    State {
        state: String,
        at: Loc,
        unreachable: bool,
        #[serde(skip_serializing_if = "Option::is_none")]
        baseline: Option<Mark>,
    },
}

/// One havoc place that shares the havoc step's transitions in
/// [`Finding::Havoc`].
#[derive(Debug, Clone, Serialize)]
pub struct HavocPlace {
    pub process: String,
    pub at: Loc,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub via: Vec<Loc>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub function: Option<String>,
    /// With a baseline: one mark per transition of the group, in their
    /// order. Empty without one.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub baseline: Vec<Option<Mark>>,
}

/// One transition of the model's havoc step in [`Finding::Havoc`], with its
/// counterexample shown at the group's first place.
#[derive(Debug, Clone, Serialize)]
pub struct HavocTransition {
    pub from: String,
    pub to: String,
    pub trace: Vec<Step>,
}

#[derive(Debug, Clone, Serialize)]
pub struct TransitionFinding {
    pub from: String,
    pub to: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub baseline: Option<Mark>,
    pub trace: Vec<Step>,
}

/// What `check` says about one user promise.
#[derive(Debug, Clone, Serialize)]
pub struct UserReport {
    pub promise: String,
    pub entity: String,
    /// Where the promise is written.
    pub at: Loc,
    pub verdict: Verdict,
    /// Each step that can leave the row breaking the promise.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub findings: Vec<UserFinding>,
    pub slice: SliceSize,
    pub instances: u32,
    /// The range numeric values take.
    pub values: (i64, i64),
    /// How the model was refined before this verdict, in order; empty when
    /// the verdict is the unrefined one (a note says when refinement was
    /// tried and not kept).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub refinements: Vec<Refinement>,
    pub states: u64,
    pub runs: usize,
    pub seconds: f64,
    pub notes: Vec<String>,
    pub growth: Growth,
    /// With a declared scope: what the verdict is about.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub scope: Option<ScopeReport>,
}

/// One round of refinement: the range computed values are followed in went
/// from `from` to `to`, because of `at`: the statements whose violation
/// came only from an uncommitted value outside `from` (the first round), or
/// where the previous round still stopped at a value outside it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Refinement {
    pub from: (i64, i64),
    pub to: (i64, i64),
    pub at: Vec<Loc>,
}

/// Why a model has no verdict: the budget stopped its exploration.
fn over_note(over: Over, found: usize) -> String {
    let limit = match over {
        Over::States(n) => format!("a run of the checker reached {n} distinct states"),
        Over::Time => "the time ran out".to_owned(),
        Over::Building => "the time ran out while the model was being built".to_owned(),
        Over::Cases(n) => format!(
            "one entry point starts in {n} cases (one per choice of the rows it names), more than the distinct states of a run"
        ),
    };
    let lost = if found == 0 {
        String::new()
    } else {
        format!(
            "; {found} event(s) found before the stop are not shown, lower `[check] instances`, `rows` or `values` to see them"
        )
    };
    format!(
        "too large, not covered: {limit} (`[check.budget]` in anabasis.toml) before the model was explored, so nothing is known about its promises; the states line says where they grew{lost}"
    )
}

/// Turns the report of an entity whose exploration the budget stopped into
/// one without verdicts: what the partial exploration found (or did not
/// reach) says nothing about the rest.
pub fn over_budget_entity(report: &mut EntityReport, over: Over, found: usize) {
    for p in &mut report.promises {
        p.verdict = Verdict::TooLarge;
        p.why = None;
        p.findings.clear();
    }
    report.notes.push(over_note(over, found));
}

/// What `check` says about one hand-written TLA+ refinement spec (#25).
#[derive(Debug, Clone, Serialize)]
pub struct RefinementReport {
    /// Configured refinement name (`[[refinements]] name`).
    pub name: String,
    /// Relative path to the hand-written `.tla` file.
    pub spec: String,
    /// TLA+ module name declared in `spec`.
    pub module: String,
    /// Entity checked against the spec.
    pub entity: String,
    pub verdict: Verdict,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub findings: Vec<RefinementFinding>,
    pub slice: SliceSize,
    pub instances: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub values: Option<(i64, i64)>,
    pub states: u64,
    pub runs: usize,
    pub seconds: f64,
    pub notes: Vec<String>,
    pub growth: Growth,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub scope: Option<ScopeReport>,
}

/// Which obligation of a hand-written refinement spec failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum RefinementViolationKind {
    /// Concrete initial state did not satisfy the abstract `Init`.
    Init,
    /// Concrete transition did not satisfy `[][Abs!Next]_absVars`.
    Step,
    /// Reachable concrete state violated a named abstract invariant.
    Invariant,
    /// Concrete behavior violated a named temporal property or `spec_op`.
    Property,
}

impl fmt::Display for RefinementViolationKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            RefinementViolationKind::Init => "init",
            RefinementViolationKind::Step => "step",
            RefinementViolationKind::Invariant => "invariant",
            RefinementViolationKind::Property => "property",
        })
    }
}

/// One counterexample violating a hand-written TLA+ refinement spec.
#[derive(Debug, Clone, Serialize)]
pub struct RefinementFinding {
    pub kind: RefinementViolationKind,
    pub property: String,
    pub at: Loc,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub function: Option<String>,
    pub trace: Vec<Step>,
}

/// [`over_budget_promise`] for a hand-written refinement spec.
pub fn over_budget_refinement(report: &mut RefinementReport, over: Over) {
    report.verdict = Verdict::TooLarge;
    report.findings.clear();
    report.notes.push(over_note(over, 0));
}

pub(crate) fn slice_size_of(model: &Model) -> SliceSize {
    let mut by_process: Vec<(String, usize)> = model
        .procs
        .iter()
        .map(|p| (p.id.clone(), statements(p)))
        .collect();
    by_process.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    SliceSize {
        processes: model.procs.len(),
        statements: by_process.iter().map(|(_, n)| n).sum(),
        by_process,
        left_out: 0,
    }
}

pub(crate) fn model_caveat_notes(model: &Model) -> Vec<String> {
    let mut notes = collapsed_note(model);
    if !model.starts_absent {
        notes.push(format!(
            "nothing in the code creates {}: the row may start in any state",
            model.entity
        ));
    }
    if model.scale > 0 {
        let (lo, hi) = model.values;
        notes.push(format!(
            "values count units of {} (the range {lo}..{hi} is {}..{}), and may be NaN: a value with more places is not followed (the database rounds an input to the places its column keeps, while a test in the code sees it unrounded; a column that keeps more than {} places is counted in this unit)",
            decimal(model.step, model.scale),
            decimal(lo * model.step, model.scale),
            decimal(hi * model.step, model.scale),
            crate::ir::MAX_UNIT_SCALE,
        ));
    }
    if !model.off_grid.is_empty() {
        notes.push(format!(
            "the code uses {}, which is not a whole number of the model's units: tests on it go both ways and values made from it are any value",
            model.off_grid.join(", ")
        ));
    }
    if !model.beyond.is_empty() {
        let (lo, hi) = model.values;
        notes.push(format!(
            "the code compares with {}, which the range {lo}..{hi} does not cover with a value on each side: a test against it may never go both ways; widen `[check] values` in anabasis.toml to cover it",
            model
                .beyond
                .iter()
                .map(|n| decimal(n * model.step, model.scale))
                .collect::<Vec<_>>()
                .join(", ")
        ));
    }
    notes
}

/// [`over_budget_entity`] for a user promise.
pub fn over_budget_promise(report: &mut UserReport, over: Over, found: usize) {
    report.verdict = Verdict::TooLarge;
    report.findings.clear();
    report.refinements.clear();
    report.notes.push(over_note(over, found));
}

/// The places where every violation found was raised only by an uncommitted
/// value outside the followed range, which a refinement may follow further.
pub fn uncommitted_only(exploration: &Exploration) -> Vec<Loc> {
    let mut places: BTreeMap<&str, bool> = BTreeMap::new();
    for found in &exploration.found {
        if found.event.kind == EventKind::Promise {
            let only = places.entry(&found.event.at).or_insert(true);
            *only &= found.event.from == super::tla::UNCOMMITTED;
        }
    }
    places
        .into_iter()
        .filter(|(_, only)| *only)
        .map(|(at, _)| parse_loc(at))
        .collect()
}

/// The places where the model stopped at a computed value outside the
/// followed range (a `bound` event): what the run did next there is unknown.
pub fn stopped_at(exploration: &Exploration) -> Vec<Loc> {
    let places: BTreeSet<&str> = exploration
        .found
        .iter()
        .filter(|f| f.event.kind == EventKind::Bound)
        .map(|f| f.event.at.as_str())
        .collect();
    places.into_iter().map(parse_loc).collect()
}

/// A step that can leave the row breaking a user promise, and how.
#[derive(Debug, Clone, Serialize)]
#[serde(untagged)]
pub enum UserFinding {
    /// One step at a single place.
    Step {
        at: Loc,
        #[serde(skip_serializing_if = "Option::is_none")]
        function: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        baseline: Option<Mark>,
        trace: Vec<Step>,
    },
    /// The model's single havoc step, shared across every havoc place whose
    /// first breaking event for this promise came from it.
    Havoc {
        places: Vec<UserHavocPlace>,
        trace: Vec<Step>,
    },
}

/// One havoc place that shares the havoc step's counterexample in
/// [`UserFinding::Havoc`].
#[derive(Debug, Clone, Serialize)]
pub struct UserHavocPlace {
    pub process: String,
    pub at: Loc,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub via: Vec<Loc>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub function: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub baseline: Option<Mark>,
}

/// Borrowed coordinates of a havoc place, used to rebind the last step of a
/// shared trace on demand.
#[derive(Debug, Clone, Copy)]
struct PlaceTarget<'a> {
    process: &'a str,
    at: &'a Loc,
    via: &'a [Loc],
}

fn rebind_trace<'a>(trace: &'a [Step], target: Option<PlaceTarget<'a>>) -> Cow<'a, [Step]> {
    let Some(target) = target else {
        return Cow::Borrowed(trace);
    };
    let mut steps = trace.to_vec();
    if let Some(last) = steps.last_mut() {
        last.process = target.process.to_owned();
        last.at = target.at.clone();
        last.via = target.via.to_vec();
    }
    Cow::Owned(steps)
}

/// One transition of a write (or of one place of a [`Finding::Havoc`]) in the
/// per-place view.
#[derive(Debug, Clone)]
pub struct PlaceTransition<'a> {
    pub from: &'a str,
    pub to: &'a str,
    pub baseline: Option<Mark>,
    trace: &'a [Step],
    target: Option<PlaceTarget<'a>>,
}

impl<'a> PlaceTransition<'a> {
    /// The counterexample trace, with its last step shown at this place when
    /// it comes from a [`Finding::Havoc`].
    pub fn trace(&self) -> Cow<'a, [Step]> {
        rebind_trace(self.trace, self.target)
    }
}

/// One finding of a built-in promise in the per-place view (what version 9
/// stored).
#[derive(Debug, Clone)]
pub enum PlaceFinding<'a> {
    Write {
        at: &'a Loc,
        function: Option<&'a str>,
        transitions: Vec<PlaceTransition<'a>>,
    },
    Unguarded {
        at: &'a Loc,
        function: Option<&'a str>,
        baseline: Option<Mark>,
    },
    State {
        state: &'a str,
        at: &'a Loc,
        unreachable: bool,
        baseline: Option<Mark>,
    },
}

impl PromiseReport {
    /// The findings as version 9 held them, one per place: each place of a
    /// [`Finding::Havoc`] is a write finding with every transition of the
    /// group, among the ordinary ones in the order of their places' text.
    /// A trace is copied only when it is asked for.
    pub fn per_place(&self) -> impl Iterator<Item = PlaceFinding<'_>> {
        let mut out = Vec::new();
        let mut grouped = false;
        for f in &self.findings {
            match f {
                Finding::Write {
                    at,
                    function,
                    transitions,
                } => out.push(PlaceFinding::Write {
                    at,
                    function: function.as_deref(),
                    transitions: transitions
                        .iter()
                        .map(|t| PlaceTransition {
                            from: &t.from,
                            to: &t.to,
                            baseline: t.baseline,
                            trace: &t.trace,
                            target: None,
                        })
                        .collect(),
                }),
                Finding::Havoc {
                    places,
                    transitions,
                } => {
                    grouped = true;
                    out.extend(places.iter().map(|place| {
                        PlaceFinding::Write {
                            at: &place.at,
                            function: place.function.as_deref(),
                            transitions: transitions
                                .iter()
                                .enumerate()
                                .map(|(i, t)| PlaceTransition {
                                    from: &t.from,
                                    to: &t.to,
                                    baseline: place.baseline.get(i).copied().flatten(),
                                    trace: &t.trace,
                                    target: Some(PlaceTarget {
                                        process: &place.process,
                                        at: &place.at,
                                        via: &place.via,
                                    }),
                                })
                                .collect(),
                        }
                    }));
                }
                Finding::Unguarded {
                    at,
                    function,
                    baseline,
                } => out.push(PlaceFinding::Unguarded {
                    at,
                    function: function.as_deref(),
                    baseline: *baseline,
                }),
                Finding::State {
                    state,
                    at,
                    unreachable,
                    baseline,
                } => out.push(PlaceFinding::State {
                    state,
                    at,
                    unreachable: *unreachable,
                    baseline: *baseline,
                }),
            }
        }
        // Without a havoc finding the findings are already in that order
        // (and the ones that are not writes keep theirs).
        if grouped {
            out.sort_by_cached_key(|f| match f {
                PlaceFinding::Write { at, .. }
                | PlaceFinding::Unguarded { at, .. }
                | PlaceFinding::State { at, .. } => at.to_string(),
            });
        }
        out.into_iter()
    }
}

/// One finding of a user promise in the per-place view (what version 9
/// stored).
#[derive(Debug, Clone)]
pub struct PlaceUserFinding<'a> {
    pub at: &'a Loc,
    pub function: Option<&'a str>,
    pub baseline: Option<Mark>,
    trace: &'a [Step],
    target: Option<PlaceTarget<'a>>,
}

impl<'a> PlaceUserFinding<'a> {
    /// The counterexample trace, with its last step shown at this place when
    /// it comes from a [`UserFinding::Havoc`].
    pub fn trace(&self) -> Cow<'a, [Step]> {
        rebind_trace(self.trace, self.target)
    }
}

impl UserReport {
    /// The findings as version 9 held them, one per place: each place of a
    /// [`UserFinding::Havoc`] among the ordinary ones, in the order of their
    /// places' text. A trace is copied only when it is asked for.
    pub fn per_place(&self) -> impl Iterator<Item = PlaceUserFinding<'_>> {
        let mut out = Vec::new();
        let mut grouped = false;
        for f in &self.findings {
            match f {
                UserFinding::Step {
                    at,
                    function,
                    baseline,
                    trace,
                } => out.push(PlaceUserFinding {
                    at,
                    function: function.as_deref(),
                    baseline: *baseline,
                    trace,
                    target: None,
                }),
                UserFinding::Havoc { places, trace } => {
                    grouped = true;
                    out.extend(places.iter().map(|place| PlaceUserFinding {
                        at: &place.at,
                        function: place.function.as_deref(),
                        baseline: place.baseline,
                        trace,
                        target: Some(PlaceTarget {
                            process: &place.process,
                            at: &place.at,
                            via: &place.via,
                        }),
                    }));
                }
            }
        }
        if grouped {
            out.sort_by_cached_key(|f| f.at.to_string());
        }
        out.into_iter()
    }
}

/// How big the model of a user promise is, and what it grew through.
#[derive(Debug, Clone, Serialize)]
pub struct SliceSize {
    pub processes: usize,
    pub statements: usize,
    /// The processes in the model and their statements, largest first.
    pub by_process: Vec<(String, usize)>,
    /// Processes of the project the slice left out.
    pub left_out: usize,
}

/// Distinct havoc places keyed by their `at` text, keeping the first entry of
/// `HavocStep::places` for each text (what [`translate`] picks).
fn havoc_places(model: &Model) -> BTreeMap<String, &super::model::Place> {
    let mut places = BTreeMap::new();
    if let Some(havoc) = &model.havoc {
        for p in &havoc.places {
            places.entry(p.at.to_string()).or_insert(p);
        }
    }
    places
}

/// Earliest event found for each `(from, to)` transition, with its index in
/// `Exploration::found`.
type FirstByTrans<'a> = BTreeMap<(&'a str, &'a str), (usize, &'a Found)>;

fn merge_first<'a>(own: &FirstByTrans<'a>, havoc: &FirstByTrans<'a>) -> FirstByTrans<'a> {
    let mut merged = own.clone();
    for (&key, &(idx, f)) in havoc {
        merged
            .entry(key)
            .and_modify(|cur| {
                if idx < cur.0 {
                    *cur = (idx, f);
                }
            })
            .or_insert((idx, f));
    }
    merged
}

/// What the model ran as another process: havoc-only processes of the same
/// shape (`docs/model.md`, "Havoc-only processes"), and the processes the
/// havoc step left with nothing to do ("Havoc subsumption").
fn collapsed_note(model: &Model) -> Vec<String> {
    const SHOWN: usize = 5;
    let names = |procs: &[(usize, String)]| {
        let shown: Vec<&str> = procs
            .iter()
            .take(SHOWN)
            .map(|(_, id)| id.as_str())
            .collect();
        let mut names = shown.join(", ");
        if procs.len() > SHOWN {
            names.push_str(&format!(" and {} more", procs.len() - SHOWN));
        }
        names
    };
    let mut notes = Vec::new();
    if !model.collapsed.is_empty() {
        let (n, them) = match model.collapsed.len() {
            1 => ("1 process".to_owned(), "runs"),
            n => (format!("{n} processes"), "run"),
        };
        notes.push(format!(
            "{n} whose statements are all havocs (code anabasis cannot follow, or rows tied to this one that it cannot count) {them} as another of the same shape, which takes every step any of them can: {}",
            names(&model.collapsed)
        ));
    }
    if let Some(havoc) = &model.havoc {
        let n = match havoc.places.len() {
            1 => "the havoc".to_owned(),
            n => format!("the {n} havocs"),
        };
        notes.push(format!(
            "{n} of the row (code anabasis cannot follow) run as one step of the model, which may change the row at any moment"
        ));
        if !havoc.dropped.is_empty() {
            let (n, does) = match havoc.dropped.len() {
                1 => ("1 process".to_owned(), "does"),
                n => (format!("{n} processes"), "do"),
            };
            notes.push(format!(
                "{n} that {does} nothing else to the row are left to that step: {}",
                names(&havoc.dropped)
            ));
        }
    }
    notes
}

/// One step of a counterexample.
#[derive(Debug, Clone, Serialize)]
pub struct Step {
    pub process: String,
    pub run: usize,
    pub at: Loc,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub via: Vec<Loc>,
    pub what: String,
}

pub fn entity_report(
    entity: &Entity,
    model: &Model,
    exploration: &Exploration,
    unguarded: &[Loc],
    elapsed: Duration,
) -> EntityReport {
    let mut notes = collapsed_note(model);
    if !model.starts_absent {
        notes.push(format!(
            "nothing in the code creates {}: the row may start in any status",
            entity.name
        ));
    }
    let havoc_map = havoc_places(model);
    let mut own_by_kind: BTreeMap<EventKind, BTreeMap<&str, FirstByTrans<'_>>> = BTreeMap::new();
    let mut havoc_by_kind: BTreeMap<EventKind, FirstByTrans<'_>> = BTreeMap::new();
    let mut reached = BTreeSet::new();
    let mut exits = BTreeSet::new();
    for (idx, found) in exploration.found.iter().enumerate() {
        let e = &found.event;
        match e.kind {
            EventKind::Reach => {
                reached.insert(e.to.clone());
            }
            EventKind::Exit => {
                exits.insert(e.from.clone());
            }
            kind if e.at == HAVOC_AT => {
                havoc_by_kind
                    .entry(kind)
                    .or_default()
                    .entry((e.from.as_str(), e.to.as_str()))
                    .or_insert((idx, found));
            }
            kind => {
                own_by_kind
                    .entry(kind)
                    .or_default()
                    .entry(e.at.as_str())
                    .or_default()
                    .entry((e.from.as_str(), e.to.as_str()))
                    .or_insert((idx, found));
            }
        }
    }
    if !model.starts_absent {
        reached.extend(model.states.iter().cloned());
    }
    let writes = |kind: EventKind| -> Vec<Finding> {
        let own = own_by_kind.get(&kind);
        let havoc_trans = havoc_by_kind.get(&kind);
        let mut findings = Vec::new();
        if let Some(by_at) = own {
            for (&at, own_trans) in by_at {
                // A havoc place with events of its own for this promise keeps
                // an ordinary write finding with both sets of transitions,
                // earliest event winning per (from, to).
                let merged;
                let source = if havoc_map.contains_key(at)
                    && let Some(havoc_trans) = havoc_trans
                {
                    merged = merge_first(own_trans, havoc_trans);
                    &merged
                } else {
                    own_trans
                };
                let transitions = source
                    .values()
                    .map(|(_, f)| TransitionFinding {
                        from: f.event.from.clone(),
                        to: f.event.to.clone(),
                        baseline: None,
                        trace: translate(model, &f.trace, &f.event.to, at),
                    })
                    .collect();
                findings.push(Finding::Write {
                    at: parse_loc(at),
                    function: None,
                    transitions,
                });
            }
        }
        if let Some(havoc_trans) = havoc_trans
            && !havoc_trans.is_empty()
        {
            let group_places: Vec<(&str, &super::model::Place)> = havoc_map
                .iter()
                .filter(|(at, _)| own.is_none_or(|m| !m.contains_key(at.as_str())))
                .map(|(at, &p)| (at.as_str(), p))
                .collect();
            if let Some((first_at, _)) = group_places.first() {
                let transitions: Vec<HavocTransition> = havoc_trans
                    .values()
                    .map(|(_, f)| HavocTransition {
                        from: f.event.from.clone(),
                        to: f.event.to.clone(),
                        trace: translate(model, &f.trace, &f.event.to, first_at),
                    })
                    .collect();
                let places = group_places
                    .into_iter()
                    .map(|(_, p)| HavocPlace {
                        process: p.process.clone(),
                        at: p.at.clone(),
                        via: p.via.clone(),
                        function: None,
                        baseline: Vec::new(),
                    })
                    .collect();
                findings.push(Finding::Havoc {
                    places,
                    transitions,
                });
            }
        }
        findings
    };
    let verdict = |findings: &[Finding]| {
        if findings.is_empty() {
            Verdict::Holds
        } else {
            Verdict::Violated
        }
    };
    let mut promises = Vec::new();
    for promise in Promise::ALL {
        let report = match promise {
            Promise::TerminalIsFinal => {
                if model.terminal.is_empty() {
                    PromiseReport {
                        promise,
                        verdict: Verdict::NotApplicable,
                        why: Some(format!("{} has no terminal status", entity.name)),
                        findings: vec![],
                    }
                } else {
                    let findings = writes(EventKind::Terminal);
                    PromiseReport {
                        promise,
                        verdict: verdict(&findings),
                        why: None,
                        findings,
                    }
                }
            }
            Promise::TransitionIsGuarded => {
                let findings: Vec<Finding> = unguarded
                    .iter()
                    .map(|at| Finding::Unguarded {
                        at: at.clone(),
                        function: None,
                        baseline: None,
                    })
                    .collect();
                PromiseReport {
                    promise,
                    verdict: verdict(&findings),
                    why: None,
                    findings,
                }
            }
            Promise::NoStaleTransition => {
                let findings = writes(EventKind::Stale);
                PromiseReport {
                    promise,
                    verdict: verdict(&findings),
                    why: None,
                    findings,
                }
            }
            Promise::NoDeadState => {
                let findings: Vec<Finding> = entity
                    .states
                    .iter()
                    .filter_map(|s| {
                        let unreachable = !reached.contains(&s.name);
                        let stuck = !model.terminal.contains(&s.name) && !exits.contains(&s.name);
                        (unreachable || stuck).then(|| Finding::State {
                            state: s.name.clone(),
                            at: s.at.clone(),
                            unreachable,
                            baseline: None,
                        })
                    })
                    .collect();
                PromiseReport {
                    promise,
                    verdict: verdict(&findings),
                    why: None,
                    findings,
                }
            }
            Promise::FollowsTransitionTable => {
                if model.tables.is_empty() {
                    PromiseReport {
                        promise,
                        verdict: Verdict::NotApplicable,
                        why: Some("no transition table is declared".into()),
                        findings: vec![],
                    }
                } else {
                    let findings = writes(EventKind::Table);
                    PromiseReport {
                        promise,
                        verdict: verdict(&findings),
                        why: None,
                        findings,
                    }
                }
            }
        };
        promises.push(report);
    }
    EntityReport {
        entity: entity.name.clone(),
        at: entity.status.as_ref().map(|s| s.at.clone()),
        processes: model.procs.len(),
        instances: model.instances,
        states: exploration.distinct,
        runs: exploration.runs,
        seconds: elapsed.as_secs_f64(),
        notes,
        promises,
        growth: growth(model),
        scope: None,
    }
}

pub fn promise_report(
    promise: &UserPromise,
    model: &Model,
    exploration: &Exploration,
    refinements: Vec<Refinement>,
    elapsed: Duration,
) -> UserReport {
    let mut notes = collapsed_note(model);
    if !model.starts_absent {
        notes.push(format!(
            "nothing in the code creates {}: the row may start with any values that keep the promise",
            model.entity
        ));
    }
    if model.scale > 0 {
        let (lo, hi) = model.values;
        notes.push(format!(
            "values count units of {} (the range {lo}..{hi} is {}..{}), and may be NaN: a value with more places is not followed (the database rounds an input to the places its column keeps, while a test in the code sees it unrounded; a column that keeps more than {} places is counted in this unit)",
            decimal(model.step, model.scale),
            decimal(lo * model.step, model.scale),
            decimal(hi * model.step, model.scale),
            crate::ir::MAX_UNIT_SCALE,
        ));
    }
    if !model.off_grid.is_empty() {
        notes.push(format!(
            "the code uses {}, which is not a whole number of the model's units: tests on it go both ways and values made from it are any value",
            model.off_grid.join(", ")
        ));
    }
    if !model.beyond.is_empty() {
        let (lo, hi) = model.values;
        notes.push(format!(
            "the code or the promise compares with {}, which the range {lo}..{hi} does not cover with a value on each side: a test against it may never go both ways; widen `[check] values` in anabasis.toml to cover it",
            model
                .beyond
                .iter()
                .map(|n| decimal(n * model.step, model.scale))
                .collect::<Vec<_>>()
                .join(", ")
        ));
    }
    let havoc_map = havoc_places(model);
    let mut own_first: BTreeMap<&str, (usize, &Found)> = BTreeMap::new();
    let mut first_havoc: Option<(usize, &Found)> = None;
    let mut bounds = BTreeSet::new();
    let mut messages = BTreeSet::new();
    for (idx, found) in exploration.found.iter().enumerate() {
        match found.event.kind {
            EventKind::Promise if found.event.at == HAVOC_AT => {
                if first_havoc.is_none() {
                    first_havoc = Some((idx, found));
                }
            }
            EventKind::Promise => {
                own_first
                    .entry(found.event.at.as_str())
                    .or_insert((idx, found));
            }
            EventKind::Bound => {
                let target = if found.event.from == "messages" {
                    &mut messages
                } else {
                    &mut bounds
                };
                if found.event.at == HAVOC_AT {
                    target.extend(havoc_map.keys().cloned());
                } else {
                    target.insert(found.event.at.clone());
                }
            }
            _ => {}
        }
    }
    let mut findings: Vec<UserFinding> = Vec::new();
    for (&at, &(idx, found)) in &own_first {
        // A havoc place whose first breaking event was the havoc step's goes
        // into the group below instead of an ordinary finding.
        if havoc_map.contains_key(at) && first_havoc.is_some_and(|(h_idx, _)| h_idx < idx) {
            continue;
        }
        findings.push(UserFinding::Step {
            at: parse_loc(at),
            function: None,
            baseline: None,
            trace: translate(model, &found.trace, "-", at),
        });
    }
    if let Some((h_idx, found)) = first_havoc {
        let group_places: Vec<(&str, &super::model::Place)> = havoc_map
            .iter()
            .filter(|(at, _)| {
                own_first
                    .get(at.as_str())
                    .is_none_or(|&(idx, _)| h_idx < idx)
            })
            .map(|(at, &p)| (at.as_str(), p))
            .collect();
        if let Some((first_at, _)) = group_places.first() {
            let trace = translate(model, &found.trace, "-", first_at);
            let places = group_places
                .into_iter()
                .map(|(_, p)| UserHavocPlace {
                    process: p.process.clone(),
                    at: p.at.clone(),
                    via: p.via.clone(),
                    function: None,
                    baseline: None,
                })
                .collect();
            findings.push(UserFinding::Havoc { places, trace });
        }
    }
    if !messages.is_empty() {
        notes.push(format!(
            "more outbox messages about one row than the model holds ({}, the instance bound) at {}: not followed past there, so a pass holds only within that bound",
            model.msgs,
            messages.into_iter().collect::<Vec<_>>().join(", ")
        ));
    }
    if !bounds.is_empty() {
        notes.push(format!(
            "a value left the range {}..{} at {}: not followed past there",
            model.follow.0,
            model.follow.1,
            bounds.into_iter().collect::<Vec<_>>().join(", ")
        ));
    }
    // Each round as a note too, so every output that shows notes (text,
    // SARIF) says the verdict came after a refinement.
    for (round, r) in refinements.iter().enumerate() {
        let at =
            r.at.iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join(", ");
        let (lo, hi) = r.from;
        let why = if round == 0 {
            format!("the violation at {at} came only from an uncommitted value outside {lo}..{hi}")
        } else {
            format!("the previous round still stopped at a value outside {lo}..{hi} at {at}")
        };
        notes.push(format!(
            "refined: values followed in {}..{} instead of {lo}..{hi}: {why}",
            r.to.0, r.to.1
        ));
    }
    let mut by_process: Vec<(String, usize)> = model
        .procs
        .iter()
        .map(|p| (p.id.clone(), statements(p)))
        .collect();
    by_process.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    UserReport {
        promise: promise.name.clone(),
        entity: promise.entity.clone(),
        at: promise.at.clone(),
        verdict: if findings.is_empty() {
            Verdict::Holds
        } else {
            Verdict::Violated
        },
        findings,
        slice: SliceSize {
            processes: model.procs.len(),
            statements: by_process.iter().map(|(_, n)| n).sum(),
            by_process,
            left_out: 0,
        },
        instances: model.instances,
        values: model.values,
        refinements,
        states: exploration.distinct,
        runs: exploration.runs,
        seconds: elapsed.as_secs_f64(),
        notes,
        growth: growth(model),
        scope: None,
    }
}

/// The statements of a process in the model, commit pauses aside.
fn statements(proc: &super::model::Proc) -> usize {
    let mut locs: BTreeSet<(&Loc, &Vec<Loc>)> = BTreeSet::new();
    for s in &proc.stmts {
        if !matches!(s.kind, StmtKind::Commit { .. }) {
            locs.insert((&s.at, &s.via));
        }
    }
    locs.len()
}

fn parse_loc(at: &str) -> Loc {
    Loc::try_from(at.to_owned()).unwrap_or(Loc {
        file: at.to_owned(),
        line: 0,
        column: 0,
    })
}

fn status_of(state: &TraceState, var: &str) -> String {
    state
        .vars
        .get(var)
        .and_then(Value::as_str)
        .unwrap_or("?")
        .to_owned()
}

/// Whether instance `me` holds the row's lock in `state`.
fn holds_lock(model: &Model, state: &TraceState, me: (usize, usize)) -> bool {
    if !model.has_tx {
        return true;
    }
    let holder = state.vars.get("rowLock").map(|v| v.items().to_vec());
    holder.is_some_and(|h| is_me(&h, me))
}

/// Whether a lock holder `<<pid, k>>` is instance `me`.
fn is_me(h: &[Value], me: (usize, usize)) -> bool {
    let run = |v: &Value| match v {
        Value::Str(s) => super::tla::run_number(s),
        other => other.as_int().map(|n| n as usize),
    };
    h.len() == 2 && h[0].as_int() == Some(me.0 as i64) && run(&h[1]) == Some(me.1)
}

/// Every row of a model of several rows as instance `me` sees it.
fn rows_text(model: &Model, state: &TraceState, me: (usize, usize)) -> String {
    let get = |var: &str, slot: &str| state.vars.get(var).and_then(|v| v.field(slot)).cloned();
    let mut out = Vec::new();
    for i in 1..=model.rows {
        let slot = format!("row{i}");
        let mine = model.has_tx && get("rowLock", &slot).is_some_and(|h| is_me(h.items(), me));
        let (sv, vv) = if mine || !model.has_tx {
            ("status", "vals")
        } else {
            ("committed", "cvals")
        };
        let st = get(sv, &slot)
            .and_then(|v| v.as_str().map(str::to_owned))
            .unwrap_or_else(|| "?".into());
        if st == super::model::ABSENT {
            out.push(format!("row {i}: none"));
            continue;
        }
        let mut parts = Vec::new();
        if model
            .promise
            .as_ref()
            .is_some_and(|p| p.status_field.is_some())
        {
            parts.push(st);
        }
        let vals = get(vv, &slot);
        for f in model.tracked() {
            let v = match vals.as_ref().and_then(|r| r.field(f)) {
                Some(Value::Int(n)) => n.to_string(),
                // An id: a model value.
                Some(Value::Str(id)) => id.clone(),
                _ => "?".to_owned(),
            };
            parts.push(format!("{f} {v}"));
        }
        out.push(format!("row {i}: {}", parts.join(", ")));
    }
    // The related row the promise reads.
    if let Some(p) = &model.parent {
        let slot = "par";
        let mine = model.has_tx && get("rowLock", slot).is_some_and(|h| is_me(h.items(), me));
        let sv = if mine || !model.has_tx {
            "status"
        } else {
            "committed"
        };
        let st = get(sv, slot)
            .and_then(|v| v.as_str().map(str::to_owned))
            .unwrap_or_else(|| "?".into());
        let st = if st == super::model::ABSENT {
            "none".to_owned()
        } else {
            st
        };
        out.push(format!("its {} row: {st}", p.entity));
    }
    out.join("; ")
}

/// What instance `me` saw of the row in `state`.
fn view(model: &Model, state: &TraceState, me: (usize, usize)) -> String {
    let mine = holds_lock(model, state, me);
    status_of(state, if mine { "status" } else { "committed" })
}

/// The row as instance `me` sees it in `state`, in a user promise's terms:
/// the status when the promise names it, and the numeric fields.
fn row_text(model: &Model, state: &TraceState, me: (usize, usize)) -> String {
    let mine = holds_lock(model, state, me);
    let st = status_of(state, if mine { "status" } else { "committed" });
    if st == super::model::ABSENT {
        return "no row".into();
    }
    let mut parts = Vec::new();
    if model
        .promise
        .as_ref()
        .is_some_and(|p| p.status_field.is_some())
    {
        parts.push(format!("status {st}"));
    }
    let vals = state.vars.get(if mine || !model.has_tx {
        "vals"
    } else {
        "cvals"
    });
    for (i, f) in model.nums.iter().enumerate() {
        let v = vals.and_then(|r| r.field(f)).and_then(Value::as_int);
        match &model.lease {
            Some(lease) if lease.field == i => {
                parts.push(format!("{f} {}", stamp_text(model, lease, v, state, mine)));
            }
            _ => parts.push(format!(
                "{f} {}",
                v.map_or("?".to_owned(), |n| {
                    // An enum field holds the index of its value.
                    match model.enums.get(f) {
                        Some(values) => usize::try_from(n)
                            .ok()
                            .and_then(|i| values.get(i).cloned())
                            .unwrap_or_else(|| format!("(no value {n})")),
                        None if model.decimal && n == super::model::NAN => "NaN".to_owned(),
                        None => decimal(n * model.step, model.scale),
                    }
                })
            )),
        }
    }
    parts.join(", ")
}

/// `n` units of `10^-scale`, as a decimal: `-10500` at scale 4 is `-1.0500`.
pub fn decimal(n: i64, scale: u32) -> String {
    if scale == 0 {
        return n.to_string();
    }
    let digits = format!("{:0>width$}", n.unsigned_abs(), width = scale as usize + 1);
    let (int, frac) = digits.split_at(digits.len() - scale as usize);
    format!("{}{int}.{frac}", if n < 0 { "-" } else { "" })
}

/// A lease's time field in a counterexample: how long ago it was stamped,
/// between the waits the model compares with, and which run holds it.
fn stamp_text(
    model: &Model,
    lease: &super::model::LeaseModel,
    level: Option<i64>,
    state: &TraceState,
    mine: bool,
) -> String {
    let t = &lease.thresholds;
    let ago = match level {
        None => "?".to_owned(),
        Some(l) if l <= 0 => format!("under {} ms ago", t[0]),
        Some(l) if l >= lease.max => format!("{} ms ago or more (or none)", t[t.len() - 1]),
        Some(l) => format!("{} to {} ms ago", t[l as usize - 1], t[l as usize]),
    };
    let holder = state
        .vars
        .get(if mine || !model.has_tx {
            "holder"
        } else {
            "cholder"
        })
        .map(|v| v.items().to_vec());
    let by = match holder.as_deref() {
        Some([p, k]) => match (p.as_int(), k.as_int()) {
            (Some(0), Some(0)) => "held by nobody".to_owned(),
            (Some(0), _) => "held by a run that ended".to_owned(),
            (Some(p), Some(k)) => {
                let id = model
                    .procs
                    .iter()
                    .find(|q| q.pid as i64 == p)
                    .map_or("?", |q| q.id.as_str());
                format!("held by {id} #{k}")
            }
            _ => String::new(),
        },
        _ => String::new(),
    };
    if by.is_empty() {
        format!("stamped {ago}")
    } else {
        format!("stamped {ago}, {by}")
    }
}

/// A counterexample, step by step, in the code's words. `last_to` is the
/// status the last step wrote (the event's), which a rollback in the same
/// step hides from the state after it.
pub fn translate(model: &Model, trace: &[TraceState], last_to: &str, last_at: &str) -> Vec<Step> {
    let steps_total = trace.len().saturating_sub(1);
    let mut steps = Vec::new();
    if let Some(first) = trace.first()
        && !model.starts_absent
    {
        steps.push(Step {
            process: "(start)".into(),
            run: 0,
            at: Loc {
                file: "-".into(),
                line: 0,
                column: 0,
            },
            via: vec![],
            what: if model.promise.is_some() {
                format!(
                    "the {} row exists: {}",
                    model.entity,
                    row_text(model, first, (0, 0))
                )
            } else {
                format!(
                    "the {} row exists with status {}",
                    model.entity,
                    status_of(first, "status")
                )
            },
        });
    }
    for (i, pair) in trace.windows(2).enumerate() {
        let (before, after) = (&pair[0], &pair[1]);
        let (pid, k, aid) = after.step();
        // The havoc step: shown as the havoc whose place the event is at,
        // when it raised it, else as the first (any of them could take it).
        if (pid, aid) == (0, 0)
            && let Some(havoc) = &model.havoc
        {
            let last = i + 1 == steps_total;
            let place = havoc
                .places
                .iter()
                .find(|p| last && p.at.to_string() == last_at)
                .unwrap_or(&havoc.places[0]);
            let what = if model.promise.is_some() {
                format!(
                    "runs code anabasis cannot follow, which leaves the row as {}",
                    row_text(model, after, (0, 0))
                )
            } else {
                format!(
                    "runs code anabasis cannot follow, which leaves the row {}",
                    status_of(after, "status")
                )
            };
            // Run 1: any run of the process could take it (run 0 is no
            // process's, and shows no place).
            steps.push(Step {
                process: place.process.clone(),
                run: 1,
                at: place.at.clone(),
                via: place.via.clone(),
                what,
            });
            continue;
        }
        if pid == 0
            && let Some(provider) = aid.checked_sub(1).and_then(|i| model.providers.get(i))
        {
            let did = after
                .vars
                .get("did")
                .and_then(|d| d.field(&super::tla::did_field(model, &provider.name)))
                .and_then(Value::as_str)
                .unwrap_or("?");
            steps.push(Step {
                process: format!("provider {}", provider.name),
                run: 0,
                at: provider.at.clone(),
                via: vec![],
                what: format!("acts on the row: {did}"),
            });
            continue;
        }
        let Some(proc) = model.procs.iter().find(|p| p.pid == pid) else {
            continue;
        };
        let Some(action) = proc.actions.iter().find(|a| a.id == aid) else {
            continue;
        };
        let stmt = &proc.stmts[action.stmt];
        let outcome = action.micro.iter().rev().find_map(|m| match m {
            Micro::Run { outcome, .. } => Some(*outcome),
            _ => None,
        });
        let entity = &model.entity;
        let from = view(model, before, (pid, k));
        let rolled_back = action
            .micro
            .iter()
            .any(|m| matches!(m, Micro::TxEnd { commit: false, .. }));
        let to = if !rolled_back {
            status_of(after, "status")
        } else if i + 1 == steps_total && last_to != "-" {
            last_to.to_owned()
        } else {
            match &stmt.kind {
                StmtKind::Create {
                    status: super::model::Vals::One(v),
                    ..
                }
                | StmtKind::Write {
                    to: super::model::Vals::One(v),
                    ..
                } => v.clone(),
                _ => "some status".into(),
            }
        };
        let promise_model = model.promise.is_some();
        let before_row = row_text(model, before, (pid, k));
        let after_row = row_text(model, after, (pid, k));
        let mut what = match (&stmt.kind, outcome) {
            _ if model.multi() => {
                let kind = super::tla::describe_kind(&stmt.kind);
                let did = match outcome {
                    Some(Outcome::Miss) => " (finds no row)",
                    Some(Outcome::Other) => " (finds a row of none of these)",
                    _ => "",
                };
                let on = match &model.parent {
                    Some(p) if stmt.parent => format!(" on the {} row", p.entity),
                    _ => String::new(),
                };
                let rows = if model.parent.is_some() {
                    "row"
                } else {
                    "rows"
                };
                format!(
                    "{kind}{on}{did}: {} {rows} {}",
                    entity,
                    rows_text(model, after, (pid, k))
                )
            }
            (StmtKind::LockVal { family, .. }, _) => {
                format!("locks a {} row (FOR UPDATE)", model.vlocks[*family])
            }
            (StmtKind::Create { .. }, Some(Outcome::Hit)) if promise_model => {
                format!("creates the {entity} row: {after_row}")
            }
            (StmtKind::Read { .. }, Some(Outcome::Hit)) if promise_model => {
                format!("reads the {entity} row: {before_row}")
            }
            (StmtKind::ReadMany { .. }, Some(Outcome::Hit)) if promise_model => {
                format!("lists {entity} rows: the row is among them, as {before_row}")
            }
            (StmtKind::Write { .. }, Some(Outcome::Hit)) if promise_model && rolled_back => {
                format!("changes the row from {before_row}")
            }
            (StmtKind::Write { .. }, Some(Outcome::Hit)) if promise_model => {
                let landed = if stmt.in_tx { "" } else { " (committed)" };
                format!("changes the row from {before_row} to {after_row}{landed}")
            }
            (StmtKind::Havoc, _) if promise_model => {
                format!("runs code anabasis cannot follow, which leaves the row as {after_row}")
            }
            (StmtKind::Create { .. }, Some(Outcome::Hit)) => {
                format!("creates the {entity} row as {to}")
            }
            (StmtKind::Create { .. }, _) => format!("creates another {entity} row"),
            (StmtKind::Read { .. }, Some(Outcome::Hit)) => {
                format!("reads the {entity} row: {from}")
            }
            (StmtKind::Read { .. }, _) => format!("reads no {entity} row"),
            (StmtKind::ReadMany { .. }, Some(Outcome::Hit)) => {
                format!("lists {entity} rows: the row is among them, as {from}")
            }
            (StmtKind::ReadMany { .. }, _) => {
                format!("lists {entity} rows: the row is not among them")
            }
            (StmtKind::Write { .. }, Some(Outcome::Hit)) => {
                let landed = if stmt.in_tx { "" } else { " (committed)" };
                format!("writes {from} -> {to}{landed}")
            }
            (StmtKind::Write { .. }, _) => "updates no row".into(),
            (StmtKind::LockRow { .. }, Some(Outcome::Locked)) => {
                format!("locks the {entity} row (FOR UPDATE)")
            }
            (StmtKind::LockRow { .. }, _) => format!("finds no {entity} row to lock"),
            (StmtKind::LockKey { key, .. }, _) => {
                format!("takes the advisory lock {}", model.keys[*key])
            }
            (StmtKind::Havoc, _) => {
                format!("runs code anabasis cannot follow, which leaves the row {to}")
            }
            (StmtKind::Commit { .. }, _) => "reaches the end of its transaction".into(),
            (StmtKind::Child { counter }, _) => {
                let child = match &model.counters[*counter].term {
                    crate::ir::Term::Count { count } => count.entity.clone(),
                    _ => "counted".into(),
                };
                let landed = if stmt.in_tx {
                    ", counted when its transaction commits"
                } else {
                    " (committed)"
                };
                format!("creates a {child} row of this {entity} row{landed}")
            }
            (StmtKind::Event { counter, .. }, _) => {
                let target = match &model.counters[*counter].term {
                    crate::ir::Term::Calls { calls } => calls.target.clone(),
                    _ => "a counted function".into(),
                };
                format!("calls {target} for this {entity} row (no rollback undoes it)")
            }
            (StmtKind::Message, _) => {
                let landed = if stmt.in_tx {
                    ", sent when its transaction commits"
                } else {
                    " (committed)"
                };
                format!("writes an outbox message about this {entity} row{landed}")
            }
            (StmtKind::Claim { .. }, Some(Outcome::Miss)) => {
                "finds the id of the message it got already marked: inserts nothing".into()
            }
            (StmtKind::Claim { .. }, _) => "marks the id of the message it got as handled".into(),
            (StmtKind::CountHavoc { .. } | StmtKind::MsgHavoc, _) => {
                format!("runs code anabasis cannot follow on rows tied to this {entity} row")
            }
        };
        // What a provider said on the way, when the run keeps it.
        let local = after.vars.get(&format!("p{pid}")).and_then(|runs| {
            if model.single_active() {
                Some(runs.clone())
            } else {
                runs.items().get(k.wrapping_sub(1)).cloned()
            }
        });
        let mut ran = false;
        for m in &action.micro {
            if matches!(m, Micro::Run { .. }) {
                ran = true;
            }
            // A word no later step reads is reset at the end of the step:
            // the state after it no longer says what was heard.
            if let Micro::Hear { field, .. } = m
                && action.to.is_some()
                && !action.resets.contains(field)
                && let Some(word) = local
                    .as_ref()
                    .and_then(|l| l.field(field))
                    .and_then(Value::as_str)
            {
                what = if ran {
                    format!("{what}; the provider answers {word}")
                } else {
                    format!("the provider says {word}; {what}")
                };
            }
        }
        for m in &action.micro {
            match m {
                Micro::TxEnd { commit: true, .. } => what.push_str(", commits"),
                Micro::TxEnd { commit: false, .. } => what.push_str(", rolls back"),
                Micro::Throw => what.push_str(", throws"),
                _ => {}
            }
        }
        // A step of a process that stands for several havoc-only ones is
        // shown as the one that raised the event, when it did: any of them
        // could have taken the step (`docs/model.md`).
        let place = (i + 1 == steps_total)
            .then(|| {
                let target = Loc::try_from(last_at.to_owned()).ok();
                stmt.places.iter().find(|p| match &target {
                    Some(loc) => p.at == *loc,
                    None => p.at.to_string() == last_at,
                })
            })
            .flatten();
        let (process, at, via) = match place {
            Some(p) => (p.process.clone(), p.at.clone(), p.via.clone()),
            None => (proc.id.clone(), stmt.at.clone(), stmt.via.clone()),
        };
        steps.push(Step {
            process,
            run: k,
            at,
            via,
            what,
        });
    }
    steps
}

/// `1 everystate run`, `3 TLC runs`.
fn checker_runs(runs: usize, checker: &str) -> String {
    let s = if runs == 1 { "" } else { "s" };
    format!("{runs} {checker} run{s}")
}

/// The report as text, for people.
pub fn render(report: &Report) -> String {
    let mut out = String::new();
    for note in &report.notes {
        let _ = writeln!(out, "note: {note}\n");
    }
    for p in &report.promises {
        let slice: Vec<String> = p
            .slice
            .by_process
            .iter()
            .map(|(id, n)| format!("{id} {n}"))
            .collect();
        let _ = writeln!(
            out,
            "{} on {} ({}; {} concurrent runs each, values {}..{}; {} states, {}, {:.1} s)",
            p.promise,
            p.entity,
            p.at,
            p.instances,
            p.values.0,
            p.values.1,
            p.states,
            checker_runs(p.runs, &report.checker),
            p.seconds
        );
        let _ = writeln!(
            out,
            "  slice: {} processes, {} statements ({}); {} processes left out",
            p.slice.processes,
            p.slice.statements,
            slice.join(", "),
            p.slice.left_out
        );
        let _ = writeln!(out, "{}", growth_line(&p.growth, p.instances));
        scope_lines(&mut out, p.scope.as_ref());
        for note in &p.notes {
            let _ = writeln!(out, "  note: {note}");
        }
        let _ = writeln!(out, "  {}", p.verdict);
        for f in p.per_place() {
            let _ = writeln!(out, "    {}{}", f.at, mark(f.baseline));
            let _ = writeln!(out, "      how it happens:");
            for (i, s) in f.trace().iter().enumerate() {
                let who = if s.run == 0 {
                    s.process.clone()
                } else {
                    format!("{} #{}", s.process, s.run)
                };
                let _ = writeln!(out, "        {:>2}. {who}: {}", i + 1, s.what);
                if s.run != 0 {
                    let _ = writeln!(out, "            at {}", s.at);
                }
            }
        }
        out.push('\n');
    }
    for r in &report.refinements {
        let slice: Vec<String> = r
            .slice
            .by_process
            .iter()
            .map(|(id, n)| format!("{id} {n}"))
            .collect();
        let vals = r
            .values
            .map(|(lo, hi)| format!(", values {lo}..{hi}"))
            .unwrap_or_default();
        let _ = writeln!(
            out,
            "refinement {} on {} ({}; {} concurrent runs each{vals}; {} states, {}, {:.1} s)",
            r.name,
            r.entity,
            r.spec,
            r.instances,
            r.states,
            checker_runs(r.runs, &report.checker),
            r.seconds
        );
        let _ = writeln!(
            out,
            "  slice: {} processes, {} statements ({}); {} processes left out",
            r.slice.processes,
            r.slice.statements,
            slice.join(", "),
            r.slice.left_out
        );
        let _ = writeln!(out, "{}", growth_line(&r.growth, r.instances));
        scope_lines(&mut out, r.scope.as_ref());
        for note in &r.notes {
            let _ = writeln!(out, "  note: {note}");
        }
        let _ = writeln!(out, "  {}", r.verdict);
        for f in &r.findings {
            let _ = writeln!(out, "    {}  {} {} violated", f.at, f.kind, f.property);
            let _ = writeln!(out, "      how it happens:");
            for (i, s) in f.trace.iter().enumerate() {
                let who = if s.run == 0 {
                    s.process.clone()
                } else {
                    format!("{} #{}", s.process, s.run)
                };
                let _ = writeln!(out, "        {:>2}. {who}: {}", i + 1, s.what);
                if s.run != 0 {
                    let _ = writeln!(out, "            at {}", s.at);
                }
            }
        }
        out.push('\n');
    }
    for e in &report.entities {
        let _ = writeln!(
            out,
            "{} ({} processes, {} concurrent runs each; {} states, {}, {:.1} s)",
            e.entity,
            e.processes,
            e.instances,
            e.states,
            checker_runs(e.runs, &report.checker),
            e.seconds
        );
        let _ = writeln!(out, "{}", growth_line(&e.growth, e.instances));
        scope_lines(&mut out, e.scope.as_ref());
        for note in &e.notes {
            let _ = writeln!(out, "  note: {note}");
        }
        for p in &e.promises {
            let why = p
                .why
                .as_ref()
                .map(|w| format!(" ({w})"))
                .unwrap_or_default();
            let _ = writeln!(out, "  {:<26}{}{why}", p.promise.name(), p.verdict);
            for f in p.per_place() {
                match f {
                    PlaceFinding::Write {
                        at, transitions, ..
                    } => {
                        let list: Vec<String> = transitions
                            .iter()
                            .map(|t| format!("{} -> {}{}", t.from, t.to, mark(t.baseline)))
                            .collect();
                        let _ = writeln!(out, "    {at}  {}", list.join(", "));
                        if let Some(t) = transitions.first() {
                            let _ = writeln!(out, "      how {} -> {} happens:", t.from, t.to);
                            for (i, s) in t.trace().iter().enumerate() {
                                let who = if s.run == 0 {
                                    s.process.clone()
                                } else {
                                    format!("{} #{}", s.process, s.run)
                                };
                                let _ = writeln!(out, "        {:>2}. {who}: {}", i + 1, s.what);
                                if s.run != 0 {
                                    let _ = writeln!(out, "            at {}", s.at);
                                }
                            }
                        }
                    }
                    PlaceFinding::Unguarded { at, baseline, .. } => {
                        let _ = writeln!(
                            out,
                            "    {at}  constrains no status, and no lock taken before a tested read guards it{}",
                            mark(baseline)
                        );
                    }
                    PlaceFinding::State {
                        state,
                        at,
                        unreachable,
                        baseline,
                    } => {
                        let why = if unreachable {
                            "no run reaches it"
                        } else {
                            "no transition leaves it"
                        };
                        let _ = writeln!(out, "    {state} ({at}): {why}{}", mark(baseline));
                    }
                }
            }
        }
        out.push('\n');
    }
    if !report.unchanged.is_empty() {
        let since = report
            .since
            .as_deref()
            .map(|s| format!(" since {s}"))
            .unwrap_or_default();
        let _ = writeln!(
            out,
            "Unchanged{since}, not checked: {}\n",
            report.unchanged.join(", ")
        );
    }
    if !report.not_selected.is_empty() {
        let _ = writeln!(
            out,
            "Not selected with --entity, not checked: {}\n",
            report.not_selected.join(", ")
        );
    }
    if report.entities.is_empty()
        && report.promises.is_empty()
        && report.refinements.is_empty()
        && report.unchanged.is_empty()
        && report.not_selected.is_empty()
    {
        let _ = writeln!(
            out,
            "Nothing checked: no model with a `status` enum field, and no promise in anabasis.promises.ts\n"
        );
    }
    entry_point_lines(&mut out, &report.entry_points);
    let c = report.calls;
    if c.one + c.several + c.havoc > 0 {
        let _ = writeln!(
            out,
            "Calls: {} to one function, {} to one of several chosen at run time, {} not followed (havoc)\n",
            c.one, c.several, c.havoc
        );
    }
    render_assumptions(&mut out, &report.assumptions);
    render_uncovered(&mut out, &report.uncovered);
    if let Some(b) = &report.baseline {
        let _ = writeln!(
            out,
            "Baseline {}: {} known, {} new, {} no longer found",
            b.file,
            b.known,
            b.new,
            b.stale.len()
        );
        for e in &b.stale {
            let _ = writeln!(out, "  no longer found: {e}");
        }
    }
    out
}

/// The `Assumptions` section of a text report, when non-empty.
pub(crate) fn render_assumptions(out: &mut String, assumptions: &[Assumption]) {
    if assumptions.is_empty() {
        return;
    }
    let noun = if assumptions.len() == 1 {
        "declared assumption"
    } else {
        "declared assumptions"
    };
    let _ = writeln!(
        out,
        "Assumptions (verdicts hold under {} {noun}):",
        assumptions.len()
    );
    for a in assumptions {
        let _ = writeln!(out, "  {}: {} ({})", a.at, a.why, a.origin);
    }
    out.push('\n');
}

/// The `Not covered` section of a text report, when non-empty.
pub(crate) fn render_uncovered(out: &mut String, uncovered: &[Uncovered]) {
    if uncovered.is_empty() {
        return;
    }
    let _ = writeln!(
        out,
        "Not covered (modeled as \"anything may happen\", or left out):"
    );
    for u in uncovered {
        let _ = writeln!(out, "  {}: {}", u.at, u.why);
    }
}

/// How many entry points each mode found; with generic mode, each one and
/// what found it.
fn entry_point_lines(out: &mut String, entry_points: &[EntryPoint]) {
    let generic = entry_points
        .iter()
        .filter(|e| e.found_by == FoundBy::Generic)
        .count();
    if generic == 0 {
        let _ = writeln!(
            out,
            "Entry points: {}, found by the framework adapter\n",
            entry_points.len()
        );
        return;
    }
    let _ = writeln!(
        out,
        "Entry points: {} found by the framework adapter, {generic} by generic mode (exported code that reaches the database):",
        entry_points.len() - generic
    );
    for e in entry_points {
        let mode = match e.found_by {
            FoundBy::Framework => "framework",
            FoundBy::Generic => "generic",
        };
        let _ = writeln!(out, "  {mode}: {} ({}) at {}", e.process, e.trigger, e.at);
    }
    out.push('\n');
}

/// What a model's verdicts are about under a declared scope, as text.
pub fn scope_text(scope: &ScopeReport) -> Vec<String> {
    let mut lines = vec![format!(
        "scope: the verdicts are for the {} entry point(s) in scope; {} are out of scope",
        scope.in_scope, scope.out_of_scope
    )];
    for x in &scope.excluded {
        let does = if x.writes {
            "changes"
        } else {
            "reads or locks"
        };
        lines.push(format!(
            "out of scope, {does} what this model holds: {} ({}) at {}",
            x.process, x.trigger, x.at
        ));
    }
    lines
}

/// Compact variant of [`scope_text`] for human-readable text output: when more
/// than 5 out-of-scope entry points touch the model, collapse them into one
/// summary line with write/read counts instead of flooding stdout.
fn scope_text_compact(scope: &ScopeReport) -> Vec<String> {
    const MAX_LISTED_EXCLUDED: usize = 5;
    if scope.excluded.len() <= MAX_LISTED_EXCLUDED {
        return scope_text(scope);
    }
    let writes = scope.excluded.iter().filter(|x| x.writes).count();
    let reads = scope.excluded.len() - writes;
    vec![
        format!(
            "scope: the verdicts are for the {} entry point(s) in scope; {} are out of scope",
            scope.in_scope, scope.out_of_scope
        ),
        format!(
            "out of scope, touching what this model holds: {} entry point(s) ({writes} write, {reads} read or lock); run with --format json for the full list",
            scope.excluded.len()
        ),
    ]
}

fn scope_lines(out: &mut String, scope: Option<&ScopeReport>) {
    for line in scope.map(scope_text_compact).unwrap_or_default() {
        let _ = writeln!(out, "  {line}");
    }
}

/// A finding's mark in the text report: ` (known)`, ` (new)`, or nothing
/// without a baseline.
fn mark(m: Option<Mark>) -> String {
    m.map(|m| format!(" ({m})")).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use serde_json::{Value, json};

    use super::super::model::{self, Target};
    use super::super::run::{self, Found};
    use super::super::{Checker, DEFAULT_INSTANCES, DEFAULT_VALUES};
    use super::{EventKind, HAVOC_AT, UserFinding, UserReport, promise_report};
    use crate::ir::Ir;

    fn at(line: u32) -> String {
        format!("src/orders.ts:{line}:1")
    }

    fn process(id: &str, line: u32, body: Value) -> Value {
        json!({
            "id": id,
            "trigger": {"kind": "http", "route": format!("POST /{id}")},
            "at": at(line),
            "body": body,
        })
    }

    /// The places of a user promise's findings: the ones with a finding of
    /// their own, and the ones of the havoc step's.
    fn places(report: &UserReport) -> (Vec<String>, Vec<String>) {
        let mut own = Vec::new();
        let mut step = Vec::new();
        for f in &report.findings {
            match f {
                UserFinding::Step { at, .. } => own.push(at.to_string()),
                UserFinding::Havoc { places, .. } => {
                    step.extend(places.iter().map(|p| p.at.to_string()));
                }
            }
        }
        (own, step)
    }

    /// A user promise's finding has one counterexample per place, the first
    /// one found, as in version 9: a statement that is a write and a havoc
    /// at once is a finding of its own when its write broke the promise
    /// before the havoc step did, and one of the havoc step's places when
    /// the havoc step did first. Either way both places are reported.
    #[test]
    fn a_place_keeps_the_counterexample_found_first() {
        let ir: Ir = serde_json::from_value(json!({
            "ir": crate::ir::VERSION,
            "entities": [{
                "name": "Order",
                "status": {"field": "status", "enum": "OrderStatus", "at": "prisma/schema.prisma:10:3"},
                "default": "PENDING",
                "terminal": [],
                "generated": ["id"],
                "states": [
                    {"name": "PENDING", "at": "prisma/schema.prisma:2:3"},
                    {"name": "PAID", "at": "prisma/schema.prisma:3:3"},
                ],
                "fields": [{"name": "total", "at": "prisma/schema.prisma:11:3"}],
            }],
            "processes": [
                process("Orders.create", 1, json!([{
                    "op": "create",
                    "entity": "Order",
                    "status": {"default": true},
                    "set": {"total": 0},
                    "at": at(2),
                }])),
                // One statement, a write and a havoc: a nested write.
                process("Orders.refund", 24, json!([
                    {
                        "op": "write",
                        "entity": "Order",
                        "row": {"id": "id"},
                        "where": "any",
                        "set": {"total": {"sub": 1}},
                        "on_no_match": "noop",
                        "at": at(25),
                    },
                    {"op": "havoc", "entity": "Order", "at": at(25)},
                ])),
                process("Orders.legacy", 29, json!([
                    {"op": "havoc", "entity": "Order", "at": at(30)},
                ])),
            ],
            "transition_tables": [],
            "promises": [{
                "name": "total-non-negative",
                "entity": "Order",
                "at": "anabasis.promises.ts:1:1",
                "holds": {"cmp": [{"field": "total"}, ">=", 0]},
            }],
            "uncovered": [],
        }))
        .unwrap_or_else(|e| panic!("not IR: {e}"));
        let promise = &ir.promises[0];
        let model = model::compile_collapsed(
            &ir,
            &ir.entities[0],
            DEFAULT_INSTANCES,
            DEFAULT_VALUES,
            Target::Promise(promise),
            1,
            true,
            None,
        )
        .unwrap_or_else(|over| panic!("{over:?}"));
        assert!(model.havoc.is_some(), "the havocs run as one step");
        let dir = std::env::temp_dir().join(format!("anabasis-first-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("a directory");
        let budget = run::Budget {
            states: 5_000_000,
            deadline: Instant::now() + Duration::from_secs(3600),
        };
        let exploration = run::explore(&model, &dir, &Checker::everystate(), budget, true)
            .unwrap_or_else(|e| panic!("{e}"));
        let _ = std::fs::remove_dir_all(&dir);

        let breaks =
            |f: &Found, place: &str| f.event.kind == EventKind::Promise && f.event.at == place;
        let write = at(25);
        for place in [write.as_str(), HAVOC_AT] {
            assert!(
                exploration.found.iter().any(|f| breaks(f, place)),
                "no event at {place}: {:?}",
                exploration
                    .found
                    .iter()
                    .map(|f| &f.event)
                    .collect::<Vec<_>>()
            );
        }
        // The same events, the ones at `first` found before the others.
        let report = |first: &str| {
            let mut exploration = exploration.clone();
            exploration.found.sort_by_key(|f| !breaks(f, first));
            promise_report(promise, &model, &exploration, Vec::new(), Duration::ZERO)
        };

        let own = report(&write);
        assert_eq!(places(&own), (vec![at(25)], vec![at(30)]));
        let last = |r: &UserReport| {
            let f = r.per_place().next().expect("a finding");
            assert_eq!(f.at.to_string(), at(25));
            f.trace().last().expect("a step").what.clone()
        };
        assert!(last(&own).starts_with("changes the row"), "{}", last(&own));

        let step = report(HAVOC_AT);
        assert_eq!(places(&step), (vec![], vec![at(25), at(30)]));
        assert!(
            last(&step).starts_with("runs code anabasis cannot follow"),
            "{}",
            last(&step)
        );
        for r in [&own, &step] {
            let ats: Vec<String> = r.per_place().map(|f| f.at.to_string()).collect();
            assert_eq!(ats, [at(25), at(30)]);
        }
    }

    #[test]
    fn render_explains_when_nothing_was_checked_unless_skipped_slices_explain_it() {
        let empty = super::Report {
            check: super::VERSION,
            checker: "everystate".into(),
            entities: Vec::new(),
            promises: Vec::new(),
            refinements: Vec::new(),
            unchanged: Vec::new(),
            not_selected: Vec::new(),
            since: None,
            notes: Vec::new(),
            assumptions: Vec::new(),
            entry_points: Vec::new(),
            uncovered: Vec::new(),
            calls: super::CallCounts::default(),
            baseline: None,
            over_budget_exit: 3,
        };
        let text = super::render(&empty);
        assert!(
            text.contains(
                "Nothing checked: no model with a `status` enum field, and no promise in anabasis.promises.ts"
            ),
            "{text}"
        );

        let mut unchanged = empty.clone();
        unchanged.since = Some("abc1234".into());
        unchanged.unchanged = vec!["Order".into()];
        let unchanged_text = super::render(&unchanged);
        assert!(
            unchanged_text.contains("Unchanged since abc1234, not checked: Order"),
            "{unchanged_text}"
        );
        assert!(
            !unchanged_text.contains("Nothing checked:"),
            "{unchanged_text}"
        );

        let mut not_selected = empty;
        not_selected.not_selected = vec!["Invoice".into()];
        let not_selected_text = super::render(&not_selected);
        assert!(
            not_selected_text.contains("Not selected with --entity, not checked: Invoice"),
            "{not_selected_text}"
        );
        assert!(
            !not_selected_text.contains("Nothing checked:"),
            "{not_selected_text}"
        );
    }
}
