//! What each action of a trace runs, and the observation that ties it to the model. The action map
//! says which action a step is, so its author never writes `observe.action`.

use std::collections::{BTreeMap, BTreeSet};

use anyhow::{Context, Result};
use everystate::conform::REST_KEY;
use serde_json::{Map, Value};

use crate::json_match::placeholders;
use crate::spec::{
    HttpStep, ObserveDefaults, ObserveSpec, ReproductionSpec, StatusExpect, Step,
    is_projection_descriptor,
};

use super::action_map::{ActionMap, How};
use super::emit::expand_transition_steps;
use super::placeholders::interpolate_initial_observe;
use super::trace::TraceTransition;

/// Writes the observations of one spec, step by step.
pub(crate) struct Observer<'a> {
    map: &'a ActionMap,
    /// The variables saved by the steps so far.
    saved: BTreeSet<String>,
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
        if steps.is_empty() {
            return Ok(steps);
        }
        saved_vars(&steps[..=action.observed], &mut self.saved);
        let step = &mut steps[action.observed];
        let own = match step.observe() {
            Some(own) => own.clone(),
            None => self.initial(&transition.state)?,
        };
        let defaults = self.defaults(true)?;
        let what = own.resolve_with_defaults(defaults.as_ref());
        let by_answer = match &*step {
            // The answer tells whether the action happened when it can be a success or not.
            Step::Http(http) if action.how == How::Call => {
                let entry = transition.burst_action(action, &http.expect.status);
                let mixed = match &http.expect.status {
                    StatusExpect::Single(_) => false,
                    StatusExpect::OneOf(list) => {
                        let successes = list.one_of.iter().filter(|s| (200..300).contains(*s));
                        !matches!(successes.count(), n if n == 0 || n == list.one_of.len())
                    }
                };
                (action.effect_optional || mixed).then_some(entry)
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
        saved_vars(&steps[action.observed + 1..], &mut self.saved);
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
        Ok((!all.state.is_empty()).then_some(all))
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
            if self.is_saved(&serde_json::to_string(probe)?) {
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
            && items.iter().any(reads_something)
        {
            let whole = Sources {
                literals: true,
                ..sources
            };
            let items = items.iter().map(|i| self.readable_part(i, usable, whole));
            return items.collect::<Option<Vec<_>>>().map(Value::Array);
        }
        let Value::Object(map) = expr else {
            return (sources.literals && self.is_saved(&expr.to_string())).then(|| expr.clone());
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
                "var" => self.saved.contains(name),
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

/// Whether a projection takes some value from a probe, a variable or an answer.
pub(super) fn reads_something(expr: &Value) -> bool {
    match expr {
        Value::Object(map) => is_projection_descriptor(map) || map.values().any(reads_something),
        Value::Array(items) => items.iter().any(reads_something),
        _ => false,
    }
}

/// Adds the names under every `save` of `steps`.
pub(crate) fn saved_vars(steps: &[Step], out: &mut BTreeSet<String>) {
    fn walk(value: &Value, out: &mut BTreeSet<String>) {
        match value {
            Value::Object(map) => {
                for (key, inner) in map {
                    match inner {
                        Value::Object(names) if key == "save" => out.extend(names.keys().cloned()),
                        Value::String(name) if key == "save" => {
                            out.insert(name.clone());
                        }
                        _ => walk(inner, out),
                    }
                }
            }
            Value::Array(items) => items.iter().for_each(|item| walk(item, out)),
            _ => {}
        }
    }
    for step in steps {
        walk(&serde_json::to_value(step).unwrap_or_default(), out);
    }
}
