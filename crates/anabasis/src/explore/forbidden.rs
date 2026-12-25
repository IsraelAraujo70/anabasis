//! Forbidden calls: requests for an action that the model does not allow in the current state.
//! The API has to refuse them and change nothing.

use std::cell::{OnceCell, RefCell};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};

use anyhow::{Result, anyhow};
use everystate::ast::{E, K};
use everystate::checker::Checker;
use everystate::eval::StateRef;
use everystate::intern::{Fail, Loc};
use everystate::model::{Action, Model, expr_level};
use everystate::value::Hasher;
use serde_json::{Value, json};

use crate::formal::{Relevance, Relevant};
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

/// Whether the service may be, after some internal actions, where a call is right.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MayAllow {
    Yes,
    No,
    /// Too many states to look at.
    Unknown,
}

/// A forbidden call that was not made, though nothing says that the model allows it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SkippedCall {
    pub(crate) action: String,
    pub(crate) reason: &'static str,
}

/// The call may be the request of an action the model allows: no answer to it would tell.
const SAME_REQUEST: &str = "after its internal actions the service may be in too many states to look at, and in one of them the same request may be that of another action, which the model allows";

/// The call can only be judged by the checker, and nothing sensible could follow it.
const NOT_LAST: &str = "after its internal actions the service may be in too many states to look at, so the call is only made as the last one of a walk, and this walk went on";

pub(super) struct ForbiddenCalls<'a> {
    model: &'a Model,
    ck: &'a Checker<'a>,
    spec_path: PathBuf,
    map: ActionMap,
    relevance: OnceCell<Relevance>,
    /// What `may_allow` said, by state, call and request.
    judged: RefCell<HashMap<(u64, String, String), MayAllow>>,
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
            relevance: OnceCell::new(),
            judged: RefCell::default(),
        }
    }

    /// Sometimes picks a call to try at `at`, the least tried ones first. The ones it had to pass
    /// over go to `skipped`. A walk ends in about one of `walk_len` places with a call that only the
    /// checker can judge, and in the first place where one was never made.
    pub(super) fn pick(
        &self,
        at: &Position<'_>,
        state_hash: u64,
        rng: &mut SplitMix64,
        hits: &mut ForbiddenHits,
        walk_len: usize,
        skipped: &mut Vec<SkippedCall>,
    ) -> Result<Option<CandidateEvent>> {
        if rng.next_f64() >= FORBIDDEN_RATE {
            return Ok(None);
        }
        let allowed = self.allowed(at)?;
        let may_end = allowed.is_none() && rng.next_f64() * (walk_len as f64) < 1.0;
        let mut seen = HashSet::new();
        let mut calls: Vec<(usize, String)> = Vec::new();
        for (act_idx, action) in self.model.actions.iter().enumerate() {
            let label = call_label(action);
            let allows = |allowed: &Allowed| allowed.calls.contains(&label);
            if self.may_try(action)
                && !allowed.as_ref().is_some_and(allows)
                && seen.insert(label.clone())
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
            let event = match &allowed {
                Some(allowed) => self.event(at, act_idx, allowed)?,
                None => match self.judge(at, state_hash, act_idx)? {
                    Judged::Forbidden(event) => Some(event),
                    Judged::Unproven(event) if may_end || !hits.by_call.contains_key(&label) => {
                        Some(event)
                    }
                    Judged::Unproven(_) => {
                        skipped.push(self.skipped(act_idx, NOT_LAST));
                        None
                    }
                    Judged::SameRequest => {
                        skipped.push(self.skipped(act_idx, SAME_REQUEST));
                        None
                    }
                    Judged::NotSent => None,
                },
            };
            if let Some(event) = event {
                *hits.by_call.entry(label.clone()).or_insert(0) += 1;
                hits.by_state.insert((state_hash, label));
                return Ok(Some(event));
            }
        }
        Ok(None)
    }

    fn skipped(&self, act_idx: usize, reason: &'static str) -> SkippedCall {
        SkippedCall {
            action: self.model.actions[act_idx].part_name().to_string(),
            reason,
        }
    }

    /// The call for `act_idx` at `at`, when there are too many states for [`Self::allowed`].
    fn judge(&self, at: &Position<'_>, state_hash: u64, act_idx: usize) -> Result<Judged> {
        let Some(request) = self.sendable(at, act_idx)? else {
            return Ok(Judged::NotSent);
        };
        let label = call_label(&self.model.actions[act_idx]);
        let others = self.others_with(at, &label, &request);
        Ok(
            match self.may_allow(at.state, state_hash, &label, &request, &others)? {
                MayAllow::Yes => Judged::NotSent,
                MayAllow::No => Judged::Forbidden(self.forbidden(at, act_idx, true)),
                MayAllow::Unknown if others.is_empty() => {
                    Judged::Unproven(self.forbidden(at, act_idx, false))
                }
                MayAllow::Unknown => Judged::SameRequest,
            },
        )
    }

    /// The other actions that ask the service, and whose request may be `request` in some state,
    /// each with whether its request depends on the state.
    fn others_with(
        &self,
        at: &Position<'_>,
        label: &str,
        request: &HttpRequest,
    ) -> Vec<(usize, bool)> {
        let actions = self.model.actions.iter().enumerate();
        actions
            .filter(|(_, other)| !self.is_internal(other) && call_label(other) != label)
            .filter_map(|(i, other)| {
                let tpl = self.map.actions.get(other.part_name())?;
                let text = serde_json::to_string(&tpl.steps).unwrap_or_default();
                // `{{state.x}}` and `{{prev_state.x}}`
                let by_state = text.contains("state");
                let same = || {
                    let steps = self.render(at.json, other, at.json).unwrap_or_default();
                    steps.iter().filter_map(http_request).any(|r| r == *request)
                };
                (by_state || same()).then_some((i, by_state))
            })
            .collect()
    }

    /// Whether the call `label`, or `request` as one of `others`, may be enabled at `state` or after
    /// internal actions. Looks only at what decides that, so the other internal actions, whose
    /// orders are most often what makes the states too many, do not count.
    fn may_allow(
        &self,
        state: &StateRef,
        state_hash: u64,
        label: &str,
        request: &HttpRequest,
        others: &[(usize, bool)],
    ) -> Result<MayAllow> {
        let key = (
            state_hash,
            label.to_string(),
            serde_json::to_string(request)?,
        );
        if let Some(known) = self.judged.borrow().get(&key) {
            return Ok(*known);
        }
        let by_state = others.iter().any(|(_, by_state)| *by_state);
        let asked = self
            .with_label(label)
            .chain(others.iter().map(|(i, _)| *i))
            .collect::<Vec<_>>();
        let allows = |reached: &Reached| {
            let json = by_state.then(|| state_to_json_map(self.model, &reached.state));
            reached.successors.iter().any(|(succ, i)| {
                let action = &self.model.actions[*i];
                if call_label(action) == label {
                    return true;
                }
                match (others.iter().find(|(other, _)| other == i), &json) {
                    (None, _) => false,
                    (Some((_, false)), _) | (_, None) => true,
                    (Some(_), Some(json)) => {
                        let after = state_to_json_map(self.model, succ);
                        [&after, json].into_iter().any(|next| {
                            let steps = self.render(json, action, next).unwrap_or_default();
                            steps.iter().filter_map(http_request).any(|r| r == *request)
                        })
                    }
                }
            })
        };
        let found = self.search(state, &asked, by_state, allows)?;
        self.judged.borrow_mut().insert(key, found);
        Ok(found)
    }

    fn with_label(&self, label: &str) -> impl Iterator<Item = usize> {
        let actions = self.model.actions.iter().enumerate();
        actions.filter_map(move |(i, a)| (call_label(a) == label).then_some(i))
    }

    /// Whether `found` holds at `state` or where internal actions lead from it. Two states that only
    /// differ in what does not matter to the actions `asked` are one. With `whole`, all matters.
    fn search(
        &self,
        state: &StateRef,
        asked: &[usize],
        whole: bool,
        found: impl Fn(&Reached) -> bool,
    ) -> Result<MayAllow> {
        let internal: Vec<bool> = self
            .model
            .actions
            .iter()
            .map(|a| self.is_internal(a))
            .collect();
        let relevance = self.relevance.get_or_init(|| Relevance::of(self.model));
        let vars = vec![whole; self.model.vars.len()];
        let relevant = relevance.to(asked.iter().copied(), vars, &internal);
        let mut found_at = false;
        let complete = self.reach(state, &relevant, |reached| {
            found_at = found(reached);
            found_at
        })?;
        Ok(match (found_at, complete) {
            (true, _) => MayAllow::Yes,
            (false, true) => MayAllow::No,
            (false, false) => MayAllow::Unknown,
        })
    }

    /// The call for `act_idx` at `at`, when the model still forbids it there.
    pub(super) fn reground(
        &self,
        at: &Position<'_>,
        act_idx: usize,
        last: bool,
    ) -> Result<Option<CandidateEvent>> {
        let Some(allowed) = self.allowed(at)? else {
            let hash = hash_state(at.state, self.model.vars.len()).map_err(|e| self.fail(e))?;
            return Ok(match self.judge(at, hash, act_idx)? {
                Judged::Forbidden(event) => Some(event),
                Judged::Unproven(event) if last => Some(event),
                _ => None,
            });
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
        let (reached, complete) = self.after_internal_actions(state)?;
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
        if !complete {
            // Not all states were looked at. One call at a time, there may be fewer that matter.
            for label in &here {
                let asked: Vec<usize> = self.with_label(label).collect();
                if asked
                    .iter()
                    .any(|i| self.is_internal(&self.model.actions[*i]))
                {
                    continue;
                }
                let without = |r: &Reached| {
                    let mut calls = r.successors.iter();
                    !calls.any(|(_, i)| call_label(&self.model.actions[*i]) == *label)
                };
                if self.search(state, &asked, false, without)? == MayAllow::Yes {
                    always.remove(label);
                }
            }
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
        let actions = self.model.actions.iter();
        let all = Relevant {
            vars: vec![true; self.model.vars.len()],
            actions: actions.map(|a| self.is_internal(a)).collect(),
        };
        let mut reached = Vec::new();
        let complete = self.reach(state, &all, |one| {
            reached.push(Reached {
                state: one.state.clone(),
                successors: one.successors.clone(),
            });
            false
        })?;
        Ok((reached, complete))
    }

    fn fail(&self, e: Box<Fail>) -> anyhow::Error {
        anyhow!("{}", self.ck.describe_err(&e, true))
    }

    /// Hands `stop` each state from `state` on through the actions of `relevant`, one for each value
    /// of its variables, until it says so. False when there were more than `MAX_INTERNAL_STATES`.
    fn reach(
        &self,
        state: &StateRef,
        relevant: &Relevant,
        mut stop: impl FnMut(&Reached) -> bool,
    ) -> Result<bool> {
        let fail = |e: Box<Fail>| self.fail(e);
        let hash = |state: &StateRef| {
            let mut hasher = Hasher::new();
            for (i, _) in relevant.vars.iter().enumerate().filter(|(_, r)| **r) {
                hasher.value(&state.get(i)).map_err(fail)?;
            }
            anyhow::Ok(hasher.finish())
        };
        let mut seen = HashSet::from([hash(state)?]);
        let mut queue = VecDeque::from([state.clone()]);
        let mut looked_at = 0;
        while let Some(state) = queue.pop_front() {
            if looked_at == MAX_INTERNAL_STATES {
                return Ok(false);
            }
            looked_at += 1;
            let (mut succs, mut acts) = (Vec::new(), Vec::new());
            self.ck
                .successors(&state, &mut succs, &mut acts)
                .map_err(fail)?;
            let successors: Vec<(StateRef, usize)> = succs
                .into_iter()
                .zip(acts.iter().map(|a| *a as usize))
                .collect();
            for (succ, act_idx) in &successors {
                if relevant.actions[*act_idx] && seen.insert(hash(succ)?) {
                    queue.push_back(succ.clone());
                }
            }
            if stop(&Reached { state, successors }) {
                return Ok(true);
            }
        }
        Ok(true)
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
        let request = self.sendable(at, act_idx)?;
        Ok(request
            .filter(|request| !allowed.requests.contains(request))
            .map(|_| self.forbidden(at, act_idx, true)))
    }

    /// The request of the call, when the model and the earlier steps give all it needs.
    fn sendable(&self, at: &Position<'_>, act_idx: usize) -> Result<Option<HttpRequest>> {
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
        Ok(needs.is_subset(at.saved).then_some(request))
    }

    fn forbidden(&self, at: &Position<'_>, act_idx: usize, proven: bool) -> CandidateEvent {
        let action = &self.model.actions[act_idx];
        CandidateEvent::Forbidden {
            act_idx,
            transition: transition_from_action(action, at.json.clone(), at.json.clone()),
            reason: self.reason(at, action),
            proven,
        }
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

enum Judged {
    /// The model allows it in no state the service may be in.
    Forbidden(CandidateEvent),
    /// Not allowed in any state that was looked at, and there are others: the checker has to judge
    /// the answer, and nothing may come after it.
    Unproven(CandidateEvent),
    SameRequest,
    /// It may be allowed, or it lacks a value.
    NotSent,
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
