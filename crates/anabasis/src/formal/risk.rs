//! Which uncovered TLA+ actions matter most, told from the model alone.
//!
//! An action is as risky as the invariants that watch what it changes. Each invariant counts for
//! what it can tell apart: its weight is the share of the model's actions that do not change
//! anything it reads, so an invariant that nearly every action touches (a type check, say) weighs
//! almost nothing, and one that only a few actions touch weighs almost one. The risk of an action is
//! the sum of the weights of the invariants that read a variable it changes. Nothing is kept by
//! hand: the variables an action changes are seen while the witness search walks the model, and
//! the variables an invariant reads come from the text of the invariant.
//!
//! The ranking only orders and explains. It never changes what is covered.

use std::collections::{BTreeMap, BTreeSet};

use everystate::model::Model;
use everystate::stepmemo::state_reads;
use serde::{Deserialize, Serialize};

use crate::redact;

use super::coverage::{ModelCoverageReport, UncoveredAction, WitnessStatus};

/// What to do about an uncovered action. The order is not the ranking.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum GapKind {
    /// The model reaches it and no spec does: write one that follows the shortest path.
    WriteSpec,
    /// Runs only inferred it: observe a value it changes.
    ObserveValue,
    /// Runs only simulated it: let the service do it.
    ServiceDoesIt,
    /// Not reached within the witness budget: raise it, or see whether the model can fire it.
    RaiseBudget,
    /// No state of the model fires it: fix or remove the action.
    ReviewModel,
}

impl GapKind {
    /// `0` can be covered now, `1` needs a bigger search first, `2` is a problem of the model.
    /// An action of a later tier never ranks above one of an earlier tier.
    pub fn tier(self) -> u8 {
        match self {
            Self::WriteSpec | Self::ObserveValue | Self::ServiceDoesIt => 0,
            Self::RaiseBudget => 1,
            Self::ReviewModel => 2,
        }
    }
}

/// What an invariant reads, as told from its text.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct InvariantReads {
    pub name: String,
    pub reads: Vec<String>,
    /// How many of the actions the model can fire change a variable it reads.
    pub touched_by: usize,
    /// Its weight, from `0` (every action touches it) to `1` (none does), to three decimals.
    pub weight: f64,
}

/// An invariant that is not counted, and why.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct IgnoredInvariant {
    pub name: String,
    pub why: String,
}

/// Where the risk of a model's actions comes from, so a position is never a bare number.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct RiskBasis {
    /// How many actions the model can fire (the search found a step of each).
    pub actions_firing: usize,
    /// Invariants that count, with the variables each reads.
    pub invariants: Vec<InvariantReads>,
    /// Invariants that do not count.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub ignored: Vec<IgnoredInvariant>,
}

/// One uncovered action with its risk, the reason for its place and the next step to cover it.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ActionRisk {
    pub action: String,
    pub kind: GapKind,
    /// Sum of the weights of the invariants that read a variable the action changes.
    pub score: f64,
    /// Those invariants.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub guarded_by: Vec<String>,
    /// Variables the action was seen to change while the model was searched.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub changes: Vec<String>,
    /// How many of those variables some counted invariant reads (breaks a tie in `score`).
    pub watched_changes: usize,
    /// Steps of the shortest path from `Init`, when the model reaches the action.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub witness_steps: Option<usize>,
    /// Why the action is where it is.
    pub reason: String,
    /// What to do to cover it.
    pub next_step: String,
}

/// The risk of every uncovered action of one model, most important first.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct ModelRisk {
    pub basis: RiskBasis,
    pub actions: Vec<ActionRisk>,
}

impl ActionRisk {
    pub fn redacted(&self, secrets: &[String]) -> Self {
        let t = |s: &str| redact::text(s, secrets);
        Self {
            action: t(&self.action),
            kind: self.kind,
            score: self.score,
            guarded_by: self.guarded_by.iter().map(|g| t(g)).collect(),
            changes: self.changes.iter().map(|c| t(c)).collect(),
            watched_changes: self.watched_changes,
            witness_steps: self.witness_steps,
            reason: t(&self.reason),
            next_step: t(&self.next_step),
        }
    }
}

impl ModelRisk {
    pub fn redacted(&self, secrets: &[String]) -> Self {
        let t = |s: &str| redact::text(s, secrets);
        Self {
            basis: RiskBasis {
                actions_firing: self.basis.actions_firing,
                invariants: self
                    .basis
                    .invariants
                    .iter()
                    .map(|i| InvariantReads {
                        name: t(&i.name),
                        reads: i.reads.iter().map(|r| t(r)).collect(),
                        touched_by: i.touched_by,
                        weight: i.weight,
                    })
                    .collect(),
                ignored: self
                    .basis
                    .ignored
                    .iter()
                    .map(|i| IgnoredInvariant {
                        name: t(&i.name),
                        why: t(&i.why),
                    })
                    .collect(),
            },
            actions: self.actions.iter().map(|a| a.redacted(secrets)).collect(),
        }
    }
}

/// How much the score of an action of a model marked as priority (`formal.priority_models`) counts.
pub(crate) const PRIORITY_FACTOR: f64 = 2.0;

/// Says on every action of `risk` that its model is marked as priority, and so its score counts
/// [`PRIORITY_FACTOR`] times.
pub(crate) fn mark_priority(risk: &mut ModelRisk) {
    for action in &mut risk.actions {
        action.reason = format!(
            "{}; the model is marked as priority (formal.priority_models), so its score counts {PRIORITY_FACTOR} times",
            action.reason
        );
    }
}

/// Position of two actions: coverable before the rest, then more invariants watching what it
/// changes, then more of the changed variables watched, then the shorter path, then by the name of the action.
pub(crate) fn order(a: &ActionRisk, b: &ActionRisk) -> std::cmp::Ordering {
    order_by(a, a.score, b, b.score)
}

/// [`order`] with the scores to rank by: a model marked as priority counts its scores twice
/// ([`PRIORITY_FACTOR`]), which moves its actions up within what can be covered, never above a
/// different tier.
pub(crate) fn order_by(
    a: &ActionRisk,
    score_a: f64,
    b: &ActionRisk,
    score_b: f64,
) -> std::cmp::Ordering {
    a.kind
        .tier()
        .cmp(&b.kind.tier())
        .then(score_b.total_cmp(&score_a))
        .then(b.watched_changes.cmp(&a.watched_changes))
        .then(
            a.witness_steps
                .unwrap_or(usize::MAX)
                .cmp(&b.witness_steps.unwrap_or(usize::MAX)),
        )
        .then(a.action.cmp(&b.action))
}

/// Reads the invariants of `model`, and ranks the uncovered actions of `report`.
/// `touched`: for each action the model fires (covered or not), the variables (indexes in
/// `model.vars`) it changes where it first fires.
pub(super) fn build_model_risk(
    model: &Model,
    report: &ModelCoverageReport,
    touched: &BTreeMap<String, BTreeSet<usize>>,
) -> ModelRisk {
    let nvars = model.vars.len();
    let var_names: Vec<String> = model.vars.iter().map(|v| v.name.to_string()).collect();

    let firing = touched.len();
    let mut basis = RiskBasis {
        actions_firing: firing,
        ..RiskBasis::default()
    };
    let mut counted: Vec<(String, BTreeSet<usize>, f64)> = Vec::new();
    for inv in &model.invariants {
        let Some(reads) = state_reads(model.ev, inv, nvars) else {
            basis.ignored.push(IgnoredInvariant {
                name: inv.name.clone(),
                why: "what it reads could not be told".to_string(),
            });
            continue;
        };
        let reads: BTreeSet<usize> = reads.into_iter().collect();
        let touched_by = touched.values().filter(|c| !c.is_disjoint(&reads)).count();
        let weight = if firing == 0 {
            0.0
        } else {
            round3(1.0 - touched_by as f64 / firing as f64)
        };
        basis.invariants.push(InvariantReads {
            name: inv.name.clone(),
            reads: reads.iter().map(|&i| var_names[i].clone()).collect(),
            touched_by,
            weight,
        });
        counted.push((inv.name.clone(), reads, weight));
    }

    let inferred: BTreeSet<&str> = report
        .inferred_actions
        .iter()
        .map(|a| a.action.as_str())
        .collect();
    let simulated: BTreeSet<&str> = report
        .simulated_actions
        .iter()
        .map(|a| a.action.as_str())
        .collect();

    let mut actions: Vec<ActionRisk> = report
        .uncovered_actions
        .iter()
        .map(|gap| {
            let changed = touched.get(&gap.action).cloned().unwrap_or_default();
            action_risk(
                gap, &inferred, &simulated, &changed, &counted, &var_names, report,
            )
        })
        .collect();
    actions.sort_by(order);
    ModelRisk { basis, actions }
}

fn action_risk(
    gap: &UncoveredAction,
    inferred: &BTreeSet<&str>,
    simulated: &BTreeSet<&str>,
    changed: &BTreeSet<usize>,
    counted: &[(String, BTreeSet<usize>, f64)],
    var_names: &[String],
    report: &ModelCoverageReport,
) -> ActionRisk {
    let witness_steps = gap.witness.as_ref().map(|w| w.len().saturating_sub(1));
    let kind = match gap.status {
        WitnessStatus::Unreachable => GapKind::ReviewModel,
        WitnessStatus::UnreachableWithinBudget => GapKind::RaiseBudget,
        WitnessStatus::Found if inferred.contains(gap.action.as_str()) => GapKind::ObserveValue,
        WitnessStatus::Found if simulated.contains(gap.action.as_str()) => GapKind::ServiceDoesIt,
        WitnessStatus::Found => GapKind::WriteSpec,
    };

    let mut guards: Vec<&(String, BTreeSet<usize>, f64)> = counted
        .iter()
        .filter(|(_, reads, w)| *w > 0.0 && !reads.is_disjoint(changed))
        .collect();
    guards.sort_by(|a, b| b.2.total_cmp(&a.2));
    let guarded_by: Vec<String> = guards.iter().map(|g| g.0.clone()).collect();
    let score = round3(guards.iter().map(|g| g.2).sum());
    let changes: Vec<String> = changed.iter().map(|&i| var_names[i].clone()).collect();
    let watched_vars = changed
        .iter()
        .filter(|i| counted.iter().any(|(_, reads, _)| reads.contains(i)))
        .count();

    let reason = match kind {
        GapKind::ReviewModel => format!(
            "no state of the model fires it ({} states explored), so there is nothing to cover until the model is fixed",
            gap.states_explored
        ),
        GapKind::RaiseBudget => format!(
            "not reached within the witness budget (max_states={}, max_depth={}): its risk cannot be told yet",
            report.budget.max_states, report.budget.max_depth
        ),
        _ if changes.is_empty() => {
            "changes no variable of the model in any step the search took, so there is nothing for an invariant to watch".to_string()
        }
        _ if guarded_by.is_empty() => format!(
            "changes {}, and no invariant reads them: the model cannot say what it does wrong",
            list(&changes)
        ),
        _ => format!(
            "changes {}, read by {} of {} invariants (weight {:.2}): {}",
            list(&changes),
            guarded_by.len(),
            counted.len(),
            score,
            list(&guarded_by)
        ),
    };

    let path = witness_steps.map_or_else(String::new, |n| {
        gap.witness
            .as_ref()
            .map(|w| {
                let names: Vec<&str> = w
                    .iter()
                    .map(|s| s.action.as_deref().unwrap_or("Init"))
                    .collect();
                format!("{} ({n} steps)", names.join(" -> "))
            })
            .unwrap_or_default()
    });
    let next_step = match kind {
        GapKind::WriteSpec => format!(
            "write a spec that follows the shortest path {path}; `anabasis synthesize --mode suite-uncovered` drafts one from an action map"
        ),
        GapKind::ObserveValue => {
            if changes.is_empty() {
                format!(
                    "runs only inferred it: make the service do it in a step the spec observes (shortest path {path})"
                )
            } else {
                format!(
                    "runs only inferred it: observe a value that shows {} changed (a read after the step, or the answer that says it happened)",
                    list(&changes)
                )
            }
        }
        GapKind::ServiceDoesIt => format!(
            "only the test does it, in place of something outside the service: drive it through the service so the service does it (shortest path {path})"
        ),
        GapKind::RaiseBudget => {
            "raise the witness budget (`max_states`, `max_depth`) or check whether the model can fire it".to_string()
        }
        GapKind::ReviewModel => {
            "review the model: fix the guard that keeps it from firing, or remove the action".to_string()
        }
    };

    ActionRisk {
        action: gap.action.clone(),
        kind,
        score,
        guarded_by,
        changes,
        witness_steps,
        reason,
        next_step,
        watched_changes: watched_vars,
    }
}

fn round3(x: f64) -> f64 {
    (x * 1000.0).round() / 1000.0
}

fn list(items: &[String]) -> String {
    items.join(", ")
}
