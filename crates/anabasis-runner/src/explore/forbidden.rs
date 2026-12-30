//! Forbidden calls: requests for an action that the model does not allow in the current state.
//! The API has to refuse them and change nothing.

use std::cell::{Cell, OnceCell, RefCell};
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
use serde_yaml::Value as Yaml;

use crate::formal::{Relevance, Relevant, hash_state, state_to_json_map};
use crate::json_match;
use crate::spec::{HttpRequest, Step};
use crate::synthesize::{
    ActionMap, How, MappedAction, TraceTransition, expand_transition_steps, saved_vars,
    transition_from_action,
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

/// The same, before a service is accused of accepting a call that could not be judged so
/// ([`ForbiddenCalls::thoroughly`]).
const MAX_THOROUGH_STATES: usize = 20_000;

/// An action whose request may be the one of a call.
struct Other {
    act_idx: usize,
    /// The variables its request takes values from, if it does.
    state_vars: Option<Vec<bool>>,
}

/// How many times each call was tried, so that the walks spread over states and actions.
#[derive(Default)]
pub(super) struct ForbiddenHits {
    by_call: BTreeMap<String, usize>,
    by_state: HashSet<(u64, String)>,
    /// For [`ForbiddenCalls::not_candidates`]: the actions told, and where each was looked at.
    told: HashSet<usize>,
    looked_at: HashSet<(usize, u64)>,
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
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct SkippedCall {
    pub(crate) action: String,
    pub(crate) reason: &'static str,
}

/// An action that asks the service, and is never made as a forbidden call.
struct NeverTried {
    call: SkippedCall,
    labels: HashSet<String>,
    relevant: Relevant,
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
    /// The actions of `map` that ask the service, with only what makes their requests.
    requests: BTreeMap<String, MappedAction>,
    relevance: OnceCell<Relevance>,
    never_tried: OnceCell<Vec<NeverTried>>,
    thorough: Cell<bool>,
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
            requests: requests_of(&map),
            map,
            relevance: OnceCell::new(),
            never_tried: OnceCell::new(),
            thorough: Cell::new(false),
            judged: RefCell::default(),
        }
    }

    /// Does `work` looking at many more states before it gives up on a call.
    pub(super) fn thoroughly<T>(&self, work: impl FnOnce() -> T) -> T {
        self.thorough.set(true);
        let done = work();
        self.thorough.set(false);
        done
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

    /// The actions that ask the service, that the model forbids at `at`, and that are never made as
    /// a forbidden call. Each one is told once. This is only for the report, so what cannot be told,
    /// also because the model breaks in a state that no walk goes to, is left out.
    pub(super) fn not_candidates(
        &self,
        at: &Position<'_>,
        hits: &mut ForbiddenHits,
    ) -> Vec<SkippedCall> {
        let never_tried = self.never_tried.get_or_init(|| self.find_never_tried());
        let mut found = Vec::new();
        for (i, action) in never_tried.iter().enumerate() {
            if hits.told.contains(&i) {
                continue;
            }
            // States that only differ in what does not matter to the action are one.
            let Ok(state) = self.hash_of(at.state, &action.relevant.vars) else {
                continue;
            };
            if hits.looked_at.insert((i, state)) && self.is_forbidden(at.state, action) {
                hits.told.insert(i);
                found.push(action.call.clone());
            }
        }
        found
    }

    fn find_never_tried(&self) -> Vec<NeverTried> {
        let actions = &self.model.actions;
        let internal: Vec<bool> = actions.iter().map(|a| self.is_internal(a)).collect();
        let relevance = self.relevance.get_or_init(|| Relevance::of(self.model));
        let never = |(name, mapped): (&String, &MappedAction)| {
            let reason = why_not_tried(mapped)?;
            let asked = (0..actions.len()).filter(|i| actions[*i].part_name() == name);
            let none = vec![false; self.model.vars.len()];
            Some(NeverTried {
                call: SkippedCall {
                    action: name.clone(),
                    reason,
                },
                labels: asked.clone().map(|i| call_label(&actions[i])).collect(),
                relevant: relevance.to(asked, none, &internal),
            })
        };
        self.map.actions.iter().filter_map(never).collect()
    }

    /// Whether a call of `action` is enabled neither at `state` nor after what the service does by
    /// itself. False also when that cannot be told.
    fn is_forbidden(&self, state: &StateRef, action: &NeverTried) -> bool {
        let mut left = action.labels.clone();
        let complete = self.reach(state, &action.relevant, MAX_INTERNAL_STATES, |reached| {
            for (_, i) in &reached.successors {
                left.remove(&call_label(&self.model.actions[*i]));
            }
            left.is_empty()
        });
        complete.is_ok_and(|complete| complete && !left.is_empty())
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
        let others = self.others_with(at, &label, &request)?;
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

    /// The other actions that ask the service, and whose request may be `request` in some state.
    fn others_with(
        &self,
        at: &Position<'_>,
        label: &str,
        request: &HttpRequest,
    ) -> Result<Vec<Other>> {
        let request = serde_json::to_value(request)?;
        let mut others = Vec::new();
        for (act_idx, action) in self.model.actions.iter().enumerate() {
            if self.is_internal(action) || call_label(action) == label {
                continue;
            }
            let Some(tpl) = self.requests.get(action.part_name()) else {
                continue;
            };
            let may_be = |step: &&Yaml| {
                ["method", "service", "provider", "path"].iter().all(|key| {
                    let text = step.get(*key).and_then(Yaml::as_str);
                    text.is_none_or(|t| t.contains("{{") || Some(t) == request[*key].as_str())
                })
            };
            let steps: Vec<&Yaml> = tpl.steps.iter().filter(may_be).collect();
            if steps.is_empty() {
                continue;
            }
            let state_vars = self.state_vars(&serde_json::to_string(&steps)?);
            if state_vars.is_none() && !self.asks(action, at.json, at.json, &request) {
                continue;
            }
            others.push(Other {
                act_idx,
                state_vars,
            });
        }
        Ok(others)
    }

    /// The variables that `{{state.x}}` and `{{prev_state.x}}` name in `text`: all of them when a
    /// name is not one of the model. `None` when the text has no such placeholder.
    fn state_vars(&self, text: &str) -> Option<Vec<bool>> {
        let mut vars = vec![false; self.model.vars.len()];
        let mut any = false;
        for (at, _) in text.match_indices("state.") {
            let before = text[..at].trim_end_matches("prev_").trim_end();
            if !before.ends_with("{{") {
                continue;
            }
            any = true;
            let rest = &text[at + "state.".len()..];
            let end = rest.find(|c: char| !c.is_alphanumeric() && c != '_');
            let name = &rest[..end.unwrap_or(rest.len())];
            let mut known = self.model.vars.iter();
            match known.position(|v| v.name.to_string() == name) {
                Some(var) => vars[var] = true,
                None => vars.fill(true),
            }
        }
        any.then_some(vars)
    }

    /// Whether a request of `action`, from the state `from` to `next`, is `request`. Also when it
    /// cannot be told.
    fn asks(
        &self,
        action: &Action,
        from: &BTreeMap<String, Value>,
        next: &BTreeMap<String, Value>,
        request: &Value,
    ) -> bool {
        let Some(tpl) = self.requests.get(action.part_name()) else {
            return false;
        };
        let transition = transition_from_action(action, from.clone(), next.clone());
        let Ok(steps) = expand_transition_steps(0, &transition, tpl) else {
            return true;
        };
        let mut requests = steps.iter().filter_map(http_request);
        requests.any(|r| serde_json::to_value(r).is_ok_and(|r| r == *request))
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
        others: &[Other],
    ) -> Result<MayAllow> {
        let key = (
            state_hash,
            label.to_string(),
            serde_json::to_string(request)?,
        );
        match self.judged.borrow().get(&key) {
            Some(MayAllow::Unknown) if self.thorough.get() => {}
            Some(known) => return Ok(*known),
            None => {}
        }
        let request = serde_json::to_value(request)?;
        let mut vars = vec![false; self.model.vars.len()];
        for named in others.iter().filter_map(|o| o.state_vars.as_ref()) {
            vars.iter_mut().zip(named).for_each(|(v, n)| *v |= n);
        }
        let by_state = vars.contains(&true);
        let asked = self
            .with_label(label)
            .chain(others.iter().map(|o| o.act_idx))
            .collect::<Vec<_>>();
        let allows = |reached: &Reached| {
            let json = by_state.then(|| state_to_json_map(self.model, &reached.state));
            reached.successors.iter().any(|(succ, i)| {
                let action = &self.model.actions[*i];
                if call_label(action) == label {
                    return true;
                }
                let Some(other) = others.iter().find(|o| o.act_idx == *i) else {
                    return false;
                };
                let (Some(_), Some(json)) = (&other.state_vars, &json) else {
                    return true;
                };
                let after = state_to_json_map(self.model, succ);
                [&after, json]
                    .into_iter()
                    .any(|next| self.asks(action, json, next, &request))
            })
        };
        let found = self.search(state, &asked, vars, allows)?;
        self.judged.borrow_mut().insert(key, found);
        Ok(found)
    }

    fn with_label(&self, label: &str) -> impl Iterator<Item = usize> {
        let actions = self.model.actions.iter().enumerate();
        actions.filter_map(move |(i, a)| (call_label(a) == label).then_some(i))
    }

    /// Whether `found` holds at `state` or where internal actions lead from it. Two states that only
    /// differ in what does not matter to the actions `asked` or `vars`
    /// are one.
    fn search(
        &self,
        state: &StateRef,
        asked: &[usize],
        vars: Vec<bool>,
        found: impl Fn(&Reached) -> bool,
    ) -> Result<MayAllow> {
        let internal: Vec<bool> = self
            .model
            .actions
            .iter()
            .map(|a| self.is_internal(a))
            .collect();
        let relevance = self.relevance.get_or_init(|| Relevance::of(self.model));
        let relevant = relevance.to(asked.iter().copied(), vars, &internal);
        let mut found_at = false;
        let most = if self.thorough.get() {
            MAX_THOROUGH_STATES
        } else {
            MAX_INTERNAL_STATES
        };
        let complete = self.reach(state, &relevant, most, |reached| {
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
        action.is_some_and(|a| a.how == How::Call && why_not_tried(a).is_none())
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
                let none = vec![false; self.model.vars.len()];
                let without = |r: &Reached| {
                    let mut calls = r.successors.iter();
                    !calls.any(|(_, i)| call_label(&self.model.actions[*i]) == *label)
                };
                if self.search(state, &asked, none, without)? == MayAllow::Yes {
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
        let complete = self.reach(state, &all, MAX_INTERNAL_STATES, |one| {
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

    /// The hash of the variables of `state` that `vars` marks.
    fn hash_of(&self, state: &StateRef, vars: &[bool]) -> Result<u64> {
        let mut hasher = Hasher::new();
        for (i, _) in vars.iter().enumerate().filter(|(_, marked)| **marked) {
            hasher.value(&state.get(i)).map_err(|e| self.fail(e))?;
        }
        Ok(hasher.finish())
    }

    /// Hands `stop` each state from `state` on through the actions of `relevant`, one for each value
    /// of its variables, until it says so. False when there were more than `most`.
    fn reach(
        &self,
        state: &StateRef,
        relevant: &Relevant,
        most: usize,
        mut stop: impl FnMut(&Reached) -> bool,
    ) -> Result<bool> {
        let fail = |e: Box<Fail>| self.fail(e);
        let hash = |state: &StateRef| self.hash_of(state, &relevant.vars);
        let mut seen = HashSet::from([hash(state)?]);
        let mut queue = VecDeque::from([state.clone()]);
        let mut looked_at = 0;
        while let Some(state) = queue.pop_front() {
            if looked_at == most {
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

fn requests_of(map: &ActionMap) -> BTreeMap<String, MappedAction> {
    let is_answer = |key: &Yaml| {
        let key = key.as_str().unwrap_or_default();
        ["expect", "observe", "save", "name", "role"].contains(&key)
    };
    let mut requests = map.actions.clone();
    for step in requests.values_mut().flat_map(|a| &mut a.steps) {
        if let Yaml::Mapping(step) = step {
            step.retain(|key, _| !is_answer(key));
            if step.get("type").and_then(Yaml::as_str) == Some("http") {
                let any = Yaml::Mapping([("status".into(), 200.into())].into_iter().collect());
                step.insert("expect".into(), any);
                step.insert("name".into(), "request".into());
            }
        }
    }
    for action in requests.values_mut() {
        let http = |s: &Yaml| s.get("type").and_then(Yaml::as_str) == Some("http");
        action.steps.retain(http);
        action.observed = 0;
    }
    requests
}

/// Why an action that asks the service is never made as a forbidden call.
fn why_not_tried(action: &MappedAction) -> Option<&'static str> {
    if action.how != How::Call {
        None
    } else if !action.try_forbidden {
        Some("it has `try_forbidden: false`")
    } else if action.refused.as_ref().is_some_and(Vec::is_empty) {
        Some("it has `refused: []`, so no answer would be right")
    } else if action.single_request().is_none() {
        Some("it is not a single request")
    } else {
        None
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
