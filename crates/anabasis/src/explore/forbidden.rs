//! Forbidden calls: requests for an action that the model does not allow in the current state.
//! The API has to refuse them and change nothing.

use std::collections::{BTreeMap, BTreeSet, HashSet, VecDeque};
use std::path::{Path, PathBuf};

use anyhow::{Result, anyhow};
use everystate::ast::{E, K};
use everystate::checker::Checker;
use everystate::eval::StateRef;
use everystate::intern::{Fail, Loc};
use everystate::model::{Action, Model, expr_level};
use serde_json::{Value, json};

use crate::json_match;
use crate::spec::{HttpRequest, Step};
use crate::synthesize::{
    ActionMap, How, TraceTransition, expand_transition_steps, hash_state, saved_vars,
    state_to_json_map, transition_from_action,
};

use super::driver::{CandidateEvent, SplitMix64};

/// How often a walk stops at a state to ask for something forbidden there.
const FORBIDDEN_RATE: f64 = 0.5;

/// Calls tried at a state before giving up on finding one that can be sent.
const MAX_PICKS: usize = 16;

/// Longest guard shown in a report, in characters.
const MAX_GUARD_CHARS: usize = 120;

/// Most states looked at to know where the service may be after its internal actions.
const MAX_INTERNAL_STATES: usize = 256;

/// How many times each call was tried, so that the walks spread over states and actions.
#[derive(Default)]
pub(super) struct ForbiddenHits {
    by_call: BTreeMap<String, usize>,
    by_state: HashSet<(u64, String)>,
}

/// A state of the walk, and the variables its earlier steps have saved.
pub(super) struct Position<'a> {
    pub(super) state: &'a StateRef,
    pub(super) json: &'a BTreeMap<String, Value>,
    pub(super) saved: &'a BTreeSet<String>,
}

/// A state the service may be in, and where each action enabled there leads.
struct Reached {
    state: StateRef,
    successors: Vec<(StateRef, usize)>,
}

/// What the model allows at a position.
struct Allowed {
    calls: HashSet<String>,
    /// The requests of the allowed actions. Two actions of the model may be the two outcomes of
    /// one request, and then asking for the outcome that is not enabled asks for the other.
    requests: Vec<HttpRequest>,
}

pub(super) struct ForbiddenCalls<'a> {
    model: &'a Model,
    ck: &'a Checker<'a>,
    spec_path: PathBuf,
    map: ActionMap,
}

impl<'a> ForbiddenCalls<'a> {
    pub(super) fn new(
        model: &'a Model,
        ck: &'a Checker<'a>,
        spec_path: &Path,
        map: ActionMap,
    ) -> Self {
        Self {
            model,
            ck,
            spec_path: spec_path.to_path_buf(),
            map,
        }
    }

    /// Sometimes picks a call to try at `at`, the least tried ones first.
    pub(super) fn pick(
        &self,
        at: &Position<'_>,
        state_hash: u64,
        rng: &mut SplitMix64,
        hits: &mut ForbiddenHits,
    ) -> Result<Option<CandidateEvent>> {
        if rng.next_f64() >= FORBIDDEN_RATE {
            return Ok(None);
        }
        let Some(allowed) = self.allowed(at)? else {
            return Ok(None);
        };
        let mut seen = HashSet::new();
        let mut calls: Vec<(usize, String)> = Vec::new();
        for (act_idx, action) in self.model.actions.iter().enumerate() {
            let label = call_label(action);
            if self.may_try(action) && !allowed.calls.contains(&label) && seen.insert(label.clone())
            {
                calls.push((act_idx, label));
            }
        }
        let mut weights: Vec<f64> = calls
            .iter()
            .map(|(_, label)| {
                let tried = hits.by_call.get(label).copied().unwrap_or(0);
                let here = hits.by_state.contains(&(state_hash, label.clone()));
                (if here { 0.1 } else { 1.0 }) / (1.0 + tried as f64)
            })
            .collect();
        for _ in 0..calls.len().min(MAX_PICKS) {
            let i = rng.pick_weighted(&weights);
            let (act_idx, label) = calls.swap_remove(i);
            weights.swap_remove(i);
            if let Some(event) = self.event(at, act_idx, &allowed)? {
                *hits.by_call.entry(label.clone()).or_insert(0) += 1;
                hits.by_state.insert((state_hash, label));
                return Ok(Some(event));
            }
        }
        Ok(None)
    }

    /// The call for `act_idx` at `at`, when the model still forbids it there.
    pub(super) fn reground(
        &self,
        at: &Position<'_>,
        act_idx: usize,
    ) -> Result<Option<CandidateEvent>> {
        let Some(allowed) = self.allowed(at)? else {
            return Ok(None);
        };
        if allowed
            .calls
            .contains(&call_label(&self.model.actions[act_idx]))
        {
            return Ok(None);
        }
        self.event(at, act_idx, &allowed)
    }

    /// Adds the variables that the steps of `transition` save.
    pub(super) fn record_saved(
        &self,
        transition: &TraceTransition,
        saved: &mut BTreeSet<String>,
    ) -> Result<()> {
        if let Some(tpl) = self.map.actions.get(&transition.action) {
            saved_vars(&expand_transition_steps(0, transition, tpl)?, saved);
        }
        Ok(())
    }

    fn may_try(&self, action: &Action) -> bool {
        let action = self.map.actions.get(action.part_name());
        action.is_some_and(|action| {
            action.try_forbidden
                // With no status for a refusal, no answer would be right.
                && action.refused.as_ref().is_none_or(|list| !list.is_empty())
                && action.single_request().is_some()
        })
    }

    /// Every action enabled at `at`, or once the service has done some of its internal actions by
    /// itself: the call may find it in any of those states. Counts also the actions that a
    /// CONSTRAINT would cut, which the system may take, and the ones the action map leaves out.
    /// `None` when there are too many such states to look at.
    fn allowed(&self, at: &Position<'_>) -> Result<Option<Allowed>> {
        let (reached, complete) = self.after_internal_actions(at.state)?;
        let mut calls = HashSet::new();
        let mut requests = Vec::new();
        for Reached { state, successors } in &reached {
            let json = state_to_json_map(self.model, state);
            for (succ, act_idx) in successors {
                let action = &self.model.actions[*act_idx];
                calls.insert(call_label(action));
                if self.is_internal(action) {
                    continue;
                }
                // As the walk would send it, and as a forbidden call, which has no next state.
                for next in [&state_to_json_map(self.model, succ), &json] {
                    let steps = self.render(&json, action, next).unwrap_or_default();
                    requests.extend(steps.iter().filter_map(http_request));
                }
            }
        }
        Ok(complete.then_some(Allowed { calls, requests }))
    }

    /// The actions enabled at `state` that the service may disable by itself, through its internal
    /// actions, before a call for them arrives.
    pub(super) fn may_be_lost(&self, state: &StateRef) -> Result<HashSet<String>> {
        if !self.map.actions.values().any(|a| a.how == How::Internal) {
            return Ok(HashSet::new());
        }
        let (reached, _) = self.after_internal_actions(state)?;
        let enabled = |r: &Reached| -> HashSet<String> {
            let labels = r.successors.iter();
            labels
                .map(|(_, act_idx)| call_label(&self.model.actions[*act_idx]))
                .collect()
        };
        let here = enabled(&reached[0]);
        let mut always = here.clone();
        for later in &reached[1..] {
            let there = enabled(later);
            always.retain(|label| there.contains(label));
        }
        Ok(here.difference(&always).cloned().collect())
    }

    /// Whether the service may disable the call `act_idx` by itself before it arrives.
    pub(super) fn is_contested(&self, state: &StateRef, act_idx: usize) -> Result<bool> {
        let action = &self.model.actions[act_idx];
        Ok(!self.is_internal(action) && self.may_be_lost(state)?.contains(&call_label(action)))
    }

    /// Whether the answer to `act_idx` tells if it happened.
    pub(super) fn is_one_request(&self, act_idx: usize) -> bool {
        let mapped = self
            .map
            .actions
            .get(self.model.actions[act_idx].part_name());
        mapped.is_some_and(|a| a.single_request().is_some())
    }

    /// Whether later steps may need a variable that `act_idx` saves, which a refusal does not give.
    pub(super) fn saves(&self, act_idx: usize) -> bool {
        let mapped = self
            .map
            .actions
            .get(self.model.actions[act_idx].part_name());
        mapped.is_some_and(|a| a.steps.iter().any(|step| step.get("save").is_some()))
    }

    fn is_internal(&self, action: &Action) -> bool {
        let mapped = self.map.actions.get(action.part_name());
        mapped.is_some_and(|a| a.how == How::Internal)
    }

    /// `state` first, and the ones internal actions lead to from it, with whether these are all.
    fn after_internal_actions(&self, state: &StateRef) -> Result<(Vec<Reached>, bool)> {
        let fail = |e: Box<Fail>| anyhow!("{}", self.ck.describe_err(&e, true));
        let nvars = self.model.vars.len();
        let mut seen = HashSet::from([hash_state(state, nvars).map_err(fail)?]);
        let mut queue = VecDeque::from([state.clone()]);
        let mut reached = Vec::new();
        while let Some(state) = queue.pop_front() {
            if reached.len() == MAX_INTERNAL_STATES {
                return Ok((reached, false));
            }
            let (mut succs, mut acts) = (Vec::new(), Vec::new());
            self.ck
                .successors(&state, &mut succs, &mut acts)
                .map_err(fail)?;
            let successors: Vec<(StateRef, usize)> = succs
                .into_iter()
                .zip(acts.iter().map(|a| *a as usize))
                .collect();
            for (succ, act_idx) in &successors {
                if self.is_internal(&self.model.actions[*act_idx])
                    && seen.insert(hash_state(succ, nvars).map_err(fail)?)
                {
                    queue.push_back(succ.clone());
                }
            }
            reached.push(Reached { state, successors });
        }
        Ok((reached, true))
    }

    /// The steps of `action`, taken from the state `from` to the state `next`.
    fn render(
        &self,
        from: &BTreeMap<String, Value>,
        action: &Action,
        next: &BTreeMap<String, Value>,
    ) -> Option<Vec<Step>> {
        let tpl = self.map.actions.get(action.part_name())?;
        let transition = transition_from_action(action, from.clone(), next.clone());
        expand_transition_steps(0, &transition, tpl).ok()
    }

    /// `None` when the call cannot be sent: its template needs a value the model does not give or
    /// a variable no earlier step saved, or it is the request of an action that is allowed here.
    fn event(
        &self,
        at: &Position<'_>,
        act_idx: usize,
        allowed: &Allowed,
    ) -> Result<Option<CandidateEvent>> {
        let action = &self.model.actions[act_idx];
        let steps = self.render(at.json, action, at.json);
        let Some(request) = steps
            .as_deref()
            .and_then(<[Step]>::first)
            .and_then(http_request)
        else {
            return Ok(None);
        };
        let needs = json_match::placeholders(&serde_json::to_string(&request)?);
        if !needs.is_subset(at.saved) || allowed.requests.contains(&request) {
            return Ok(None);
        }
        Ok(Some(CandidateEvent::Forbidden {
            act_idx,
            transition: transition_from_action(action, at.json.clone(), at.json.clone()),
            reason: self.reason(at, action),
        }))
    }

    /// The state the call is made in and why the model forbids it there, in one clause.
    fn reason(&self, at: &Position<'_>, action: &Action) -> String {
        let guard = self.failed_guard(at.state, action.e, &action.ctx, 0);
        let guard = guard.and_then(|(loc, module)| {
            self.source_text(loc, module.as_deref().unwrap_or(&action.module))
        });
        let Some(guard) = guard else {
            return format!(
                "with {}, where the model does not enable it",
                json!(at.json)
            );
        };
        // Only the variables the guard reads, when it names them itself.
        let words: BTreeSet<&str> = guard
            .split(|c: char| !c.is_alphanumeric() && c != '_')
            .collect();
        let read: Vec<String> = at
            .json
            .iter()
            .filter(|(var, _)| words.contains(var.as_str()))
            .map(|(var, value)| format!("{var} = {value}"))
            .collect();
        let state = if read.is_empty() {
            json!(at.json).to_string()
        } else {
            read.join(", ")
        };
        format!("with {state}, where the model forbids it ({guard} is false)")
    }

    /// The first condition on the current state that keeps the action `e` from happening.
    fn failed_guard(
        &self,
        state: &StateRef,
        e: everystate::ast::N,
        ctx: &everystate::eval::C,
        depth: usize,
    ) -> Option<(Loc, Option<String>)> {
        let ev = self.model.ev;
        if expr_level(ev, e, ctx) <= 1 && !matches!(e.e, E::Op(K::And, _)) {
            let holds = self.ck.eval_pred_at(e, ctx, state, None);
            return matches!(holds, Ok(false)).then(|| (e.loc, e.module_str()));
        }
        match &e.e {
            E::Let { defs, body } => {
                self.failed_guard(state, body, &ev.bind_let(defs, ctx), depth + 1)
            }
            E::Op(K::And, parts) => parts
                .iter()
                .find_map(|part| self.failed_guard(state, part, ctx, depth + 1)),
            E::App { .. } if depth < 16 => {
                let (body, inner) = ev.expand_app(e, ctx).ok()??;
                self.failed_guard(state, body, &inner, depth + 1)
            }
            _ => None,
        }
    }

    /// The text of `loc` in the file of `module`, in one line.
    fn source_text(&self, loc: Loc, module: &str) -> Option<String> {
        let path = if module == self.model.root_name {
            self.spec_path.clone()
        } else {
            self.spec_path.with_file_name(format!("{module}.tla"))
        };
        let source = std::fs::read_to_string(path).ok()?;
        let [first, from, last, to] = loc.map(|n| n as usize);
        let mut out = String::new();
        for (number, line) in source.lines().enumerate() {
            let number = number + 1;
            if number < first || number > last {
                continue;
            }
            let start = if number == first { from.max(1) } else { 1 };
            let end = if number == last { to } else { usize::MAX };
            let text: String = line
                .chars()
                .take(end)
                .skip(start - 1)
                .collect::<String>()
                .trim()
                .to_string();
            if !out.is_empty() {
                out.push(' ');
            }
            out.push_str(&text);
        }
        (!out.is_empty() && out.chars().count() <= MAX_GUARD_CHARS).then_some(out)
    }
}

pub(super) fn call_label(action: &Action) -> String {
    format!("{}{}", action.part_name(), action.part_params())
}

fn http_request(step: &Step) -> Option<HttpRequest> {
    match step {
        Step::Http(h) => Some(h.as_request()),
        _ => None,
    }
}
