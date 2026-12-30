//! What each action of a trace runs, and the observation that ties it to the model. The action map
//! says which action a step is, so its author never writes `observe.action`.

use std::collections::{BTreeMap, BTreeSet};

use anyhow::{Context, Result};
use everystate::conform::REST_KEY;
use serde_json::{Map, Value};

use crate::json_match::placeholders;
use crate::lifecycle::is_run_name;
use crate::spec::{
    Actor, BurstAction, HttpStep, ObserveDefaults, ObserveSpec, ReproductionSpec, Step,
    is_projection_descriptor, takes_a_value,
};

use super::action_map::{ActionMap, How};
use super::emit::expand_transition_steps;
use super::placeholders::interpolate_initial_observe;
use super::trace::TraceTransition;

/// A state of the model, variable by variable.
type State = BTreeMap<String, Value>;

/// Writes the observations of one spec, step by step.
pub(crate) struct Observer<'a> {
    map: &'a ActionMap,
    /// The variables saved by the steps so far.
    saved: BTreeSet<String>,
    /// The state of the model, each variable where it was last read.
    read_at: Option<State>,
    /// Some step came before a variable that `observe_defaults` needs, so the spec cannot have
    /// them: each observation says all that it reads.
    without_defaults: bool,
}

/// What, besides probes and saved variables, tells something about the service at a step.
#[derive(Clone, Copy)]
struct Sources {
    literals: bool,
    /// The answer of the step itself.
    step: bool,
}

/// Only what was read: a constant or an answer in a template describes a success.
const READ: Sources = Sources {
    literals: false,
    step: false,
};

impl<'a> Observer<'a> {
    pub(crate) fn new(map: &'a ActionMap) -> Self {
        Self {
            map,
            saved: BTreeSet::new(),
            read_at: None,
            without_defaults: false,
        }
    }

    /// The steps of `transition`, one of them observing it. None for an internal action that the
    /// map does not say how to see.
    pub(crate) fn steps(
        &mut self,
        step_index: usize,
        transition: &TraceTransition,
    ) -> Result<Vec<Step>> {
        let action =
            self.map.actions.get(&transition.action).with_context(|| {
                format!("action '{}' is not in the action map", transition.action)
            })?;
        let mut steps = expand_transition_steps(step_index, transition, action)?;
        let last = self
            .read_at
            .get_or_insert_with(|| transition.prev_state.clone())
            .clone();
        if steps.is_empty() {
            return Ok(steps);
        }
        let own = steps[action.observed].observe().cloned();
        let saved = self.saved.clone();
        saved_vars(&steps[..=action.observed], &mut self.saved);
        let mut at = action.observed;
        let mut what = match &own {
            Some(own) => own.clone(),
            None => self.initial(&transition.state)?,
        }
        .resolve_with_defaults(self.defaults(true)?.as_ref());
        // A read has to show the action it names. When what it reads is not going to change, the
        // request that asks for the action names it instead, without a promise of the effect.
        let mut unseen = false;
        if action.how == How::Call
            && steps[at].actors() == [Actor::Reader]
            && !may_show(&what, [&last, &transition.prev_state, &transition.state])
        {
            unseen = true;
            let before = &steps[..at];
            let asks = before.iter().rposition(|s| s.actors() == [Actor::Service]);
            // (a `GET` with an effect)
            let asks = asks.or_else(|| before.iter().rposition(|s| matches!(s, Step::Http(_))));
            if let Some(request) = asks {
                at = request;
                self.saved = saved;
                saved_vars(&steps[..=at], &mut self.saved);
                what = match &own {
                    Some(own) => self.readable(own, READ)?,
                    None => self.initial(&transition.state)?,
                }
                .resolve_with_defaults(self.defaults(false)?.as_ref());
                // Here the effect may still be on its way.
                let settled =
                    |var: &String| transition.prev_state.get(var) == transition.state.get(var);
                let all = what.state.len();
                what.state.retain(|var, _| settled(var));
                self.without_defaults |= what.state.len() < all;
            }
        }
        self.read(&what, &transition.state);
        for (i, step) in steps.iter_mut().enumerate() {
            if i != at
                && let Some(slot) = step.observe_slot()
            {
                *slot = None;
            }
        }
        let step = &mut steps[at];
        let by_answer = match &*step {
            Step::Http(http) if unseen => Some(BurstAction {
                effect_optional: true,
                ..transition.burst_action(action, &http.expect.status)
            }),
            // The answer tells whether the action happened when it can be a success or not.
            Step::Http(http) if action.how == How::Call => {
                let entry = transition.burst_action(action, &http.expect.status);
                (action.effect_optional || http.expect.status.leaves_it_open()).then_some(entry)
            }
            _ => None,
        };
        let observe = match by_answer {
            Some(entry) => ObserveSpec {
                burst: vec![Some(entry)],
                ..what
            },
            None => ObserveSpec {
                action: Some(transition.action.clone()),
                params: transition.params_json(),
                ..what
            },
        };
        if let Some(slot) = step.observe_slot() {
            *slot = Some(observe);
        }
        saved_vars(&steps[at + 1..], &mut self.saved);
        Ok(steps)
    }

    /// What can be read after `http` was refused. `None` when nothing can.
    pub(crate) fn after_refusal(
        &mut self,
        http: &HttpStep,
        state: &BTreeMap<String, Value>,
    ) -> Result<Option<ObserveSpec>> {
        let defaults = self.defaults(false)?;
        let initial = self
            .initial(state)?
            .resolve_with_defaults(defaults.as_ref());
        let own = match &http.observe {
            Some(own) => self.readable(own, READ)?,
            None => ObserveSpec::default(),
        };
        let all = own.resolve_with_defaults(Some(&ObserveDefaults {
            probes: initial.probes,
            state: initial.state,
        }));
        self.read_at.get_or_insert_with(|| state.clone());
        self.read(&all, state);
        Ok((!all.state.is_empty()).then_some(all))
    }

    /// Notes that `observe` reads its variables in `state`.
    fn read(&mut self, observe: &ObserveSpec, state: &State) {
        let read = observe
            .state
            .keys()
            .filter_map(|var| state.get_key_value(var));
        let read = read.map(|(var, value)| (var.clone(), value.clone()));
        self.read_at.get_or_insert_default().extend(read);
    }

    /// Leaves in `spec` only what each observation adds to `observe_defaults`, or, when some step
    /// could not read them, writes them out everywhere.
    pub(crate) fn finish(mut self, spec: &mut ReproductionSpec) -> Result<()> {
        let Some(formal) = &mut spec.formal else {
            return Ok(());
        };
        // `formal.initial` is read before any step, so it may be the one that cannot read them all.
        if let Some(own) = &formal.initial {
            self.saved.clear();
            let defaults = self.defaults(false)?;
            if self.without_defaults {
                let all = own.resolve_with_defaults(defaults.as_ref());
                formal.initial = (!all.state.is_empty()).then_some(all);
            }
        }
        if self.without_defaults {
            formal.observe_defaults = None;
        }
        super::emit::compact_spec_observations(spec);
        Ok(())
    }

    /// The part of `formal.observe_defaults` that can be read here.
    fn defaults(&mut self, step: bool) -> Result<Option<ObserveDefaults>> {
        let Some(all) = &self.map.formal.observe_defaults else {
            return Ok(None);
        };
        let whole = ObserveSpec {
            probes: all.probes.clone(),
            state: all.state.clone(),
            ..ObserveSpec::default()
        };
        let sources = Sources {
            literals: true,
            step,
        };
        let part = self.readable(&whole, sources)?;
        self.without_defaults |= part != whole;
        Ok(Some(ObserveDefaults {
            probes: part.probes,
            state: part.state,
        }))
    }

    /// What `formal.initial` reads, which is also what an action without an `observe` reads.
    fn initial(&self, state: &BTreeMap<String, Value>) -> Result<ObserveSpec> {
        match &self.map.formal.initial {
            Some(initial) => self.readable(&interpolate_initial_observe(initial, state)?, READ),
            None => Ok(ObserveSpec::default()),
        }
    }

    fn readable(&self, obs: &ObserveSpec, sources: Sources) -> Result<ObserveSpec> {
        let mut usable: BTreeSet<&str> = BTreeSet::new();
        for (name, probe) in &self.map.formal.probes {
            let mut names = placeholders(&serde_json::to_string(probe)?);
            names.retain(|n| !(probe.takes_run_names() && is_run_name(n)));
            if names.is_subset(&self.saved) {
                usable.insert(name);
            }
        }
        let part = |(var, expr): (&String, &Value)| {
            Some((var.clone(), self.readable_part(expr, &usable, sources)?))
        };
        Ok(ObserveSpec {
            probes: obs
                .probes
                .iter()
                .filter(|p| usable.contains(p.as_str()))
                .cloned()
                .collect(),
            state: obs.state.iter().filter_map(part).collect(),
            ..ObserveSpec::default()
        })
    }

    /// The values of a projection that can be read. The keys left out are unconstrained.
    fn readable_part(
        &self,
        expr: &Value,
        usable: &BTreeSet<&str>,
        sources: Sources,
    ) -> Option<Value> {
        if let Value::Array(items) = expr
            && items.iter().any(takes_a_value)
        {
            let whole = Sources {
                literals: true,
                ..sources
            };
            let items = items.iter().map(|i| self.readable_part(i, usable, whole));
            return items.collect::<Option<Vec<_>>>().map(Value::Array);
        }
        let Value::Object(map) = expr else {
            // A `{{var}}` is what some step saved, and not a constant.
            let is_read = sources.literals || takes_a_value(expr);
            return (is_read && self.is_saved(&expr.to_string())).then(|| expr.clone());
        };
        if map.is_empty() {
            return sources.literals.then(|| expr.clone());
        }
        if is_projection_descriptor(map) {
            let from = map.get("from").and_then(Value::as_str).unwrap_or_default();
            let (kind, rest) = from.split_once('.').unwrap_or((from, ""));
            let name = rest.split('.').next().unwrap_or_default();
            let known = match kind {
                "probe" => usable.contains(name),
                // `var.{{which}}`: which one it is, the run tells.
                "var" => name.contains("{{") || self.saved.contains(name),
                _ => sources.step,
            };
            return (known && self.is_saved(&expr.to_string())).then(|| expr.clone());
        }
        let mut kept = Map::new();
        for (key, value) in map.iter().filter(|(key, _)| *key != REST_KEY) {
            if self.is_saved(key)
                && let Some(part) = self.readable_part(value, usable, sources)
            {
                kept.insert(key.clone(), part);
            }
        }
        if kept.is_empty() {
            return None;
        }
        if kept.len() < map.len() {
            let rest = map.get(REST_KEY).cloned().unwrap_or_else(|| 0.into());
            kept.insert(REST_KEY.to_string(), rest);
        }
        Some(Value::Object(kept))
    }

    fn is_saved(&self, text: &str) -> bool {
        placeholders(text).is_subset(&self.saved)
    }
}

/// Whether what `observe` reads can show the step of the model that led from `before` to `after`,
/// when it was read before in the state `last`: some value changes, and is not the one read before.
fn may_show(observe: &ObserveSpec, [last, before, after]: [&State; 3]) -> bool {
    fn differs(read: &Value, [last, before, after]: [Option<&Value>; 3]) -> bool {
        let changed = before != after && last != after;
        match read {
            Value::Object(map) if !is_projection_descriptor(map) => {
                let whole = !map.contains_key(REST_KEY);
                (whole && changed && takes_a_value(read))
                    || map.iter().any(|(key, read)| {
                        // The model does not know the value of a variable of the test.
                        let known = placeholders(key).is_empty();
                        let at = |v: Option<&'_ Value>| match v? {
                            Value::Object(map) => map.get(key).cloned(),
                            Value::Array(items) => items
                                .get(key.parse::<usize>().ok()?.checked_sub(1)?)
                                .cloned(),
                            _ => None,
                        };
                        let [last, before, after] = [at(last), at(before), at(after)];
                        !known || differs(read, [last.as_ref(), before.as_ref(), after.as_ref()])
                    })
            }
            _ => changed && takes_a_value(read),
        }
    }
    let mut vars = observe.state.iter();
    vars.any(|(var, read)| differs(read, [last.get(var), before.get(var), after.get(var)]))
}

/// Adds the names under every `save` of `steps`.
pub(crate) fn saved_vars(steps: &[Step], out: &mut BTreeSet<String>) {
    for step in steps {
        saved_in(&serde_json::to_value(step).unwrap_or_default(), out);
    }
}

/// Adds the names under every `save` in `value`.
pub(super) fn saved_in(value: &Value, out: &mut BTreeSet<String>) {
    match value {
        Value::Object(map) => {
            for (key, inner) in map {
                match inner {
                    Value::Object(names) if key == "save" => out.extend(names.keys().cloned()),
                    Value::String(name) if key == "save" => {
                        out.insert(name.clone());
                    }
                    _ => saved_in(inner, out),
                }
            }
        }
        Value::Array(items) => items.iter().for_each(|item| saved_in(item, out)),
        _ => {}
    }
}
