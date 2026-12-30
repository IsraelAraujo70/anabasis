//! What an observation says about the parameters of the action it names. When it leaves some out, the
//! checker takes whichever makes the trace conform, so a step on `t2` would pass for one on `t1`.

use everystate::conform::{Json, check_action, params_match, parse_trace_entries};
use everystate::model::{Action, Model};
use serde_json::Value;

use anabasis_core::json_match::placeholders;
use anabasis_core::spec::{ObserveSpec, is_projection_descriptor};

use super::projection::ProjectedObservation;

/// An action named by an observation, and where.
#[derive(Debug, Clone)]
pub(super) struct NamedAction {
    place: String,
    action: String,
    params: Option<Value>,
}

type Named<'a> = (&'a String, Option<&'a Value>);

impl NamedAction {
    fn all(
        place: &str,
        action: &Option<String>,
        params: &Option<Value>,
        burst: Vec<Option<Named>>,
    ) -> Vec<Self> {
        let own = action.as_ref().map(|a| (a, params.as_ref()));
        let named = |place, (action, params): Named| Self {
            place,
            action: action.clone(),
            params: params.cloned(),
        };
        let entries = burst.into_iter().enumerate();
        let entries = entries
            .filter_map(|(i, entry)| Some(named(format!("{place}, request {}", i + 1), entry?)));
        own.map(|own| named(place.to_string(), own))
            .into_iter()
            .chain(entries)
            .collect()
    }

    /// The actions that `observe`, at `place`, names.
    pub(super) fn written(place: &str, observe: &ObserveSpec) -> Vec<Self> {
        let burst = observe.burst.iter().map(Option::as_ref);
        Self::all(
            place,
            &observe.action,
            &observe.params,
            burst
                .map(|b| b.map(|b| (&b.action, b.params.as_ref())))
                .collect(),
        )
    }

    /// The actions that an observation of a run names.
    pub(super) fn observed(observation: &ProjectedObservation) -> Vec<Self> {
        let place = format!("step '{}'", observation.step_name.as_deref().unwrap_or("?"));
        let burst = observation.burst.iter().map(Option::as_ref);
        Self::all(
            &place,
            &observation.action,
            &observation.params,
            burst
                .map(|b| b.map(|b| (&b.action, b.params.as_ref())))
                .collect(),
        )
    }
}

/// The parameters of `named` that are left out, one line for each action.
pub(super) fn missing_params(model: &Model, named: &[NamedAction]) -> Vec<String> {
    let missing = named.iter().filter_map(|n| {
        let problem = incomplete(&steps_of(model, &n.action), n)?;
        Some(format!("{}: {problem}", n.place))
    });
    missing.collect()
}

/// Everything wrong with `named` that can be told before a run, one line for each action.
pub(super) fn params_problems(model: &Model, named: &[NamedAction]) -> Vec<String> {
    let problem = |n: &NamedAction| {
        // What only the run knows is checked there.
        if !placeholders(&n.action).is_empty() {
            return None;
        }
        let read = |p: &Value| p.as_object().is_some_and(is_projection_descriptor);
        if n.params.as_ref().is_some_and(read) {
            return check_action(model, &n.action, None).err();
        }
        let params = n.params.as_ref().map(to_json);
        if let Err(problem) = check_action(model, &n.action, params.as_ref()) {
            return Some(problem);
        }
        let steps = steps_of(model, &n.action);
        if let Some(problem) = incomplete(&steps, n) {
            return Some(problem);
        }
        let (value, json) = (n.params.as_ref()?, params?);
        let known = is_fixed(value) && !steps.iter().any(|a| params_match(&json, a));
        known.then(|| {
            format!(
                "no step of {} in the model has params: {value}. The first one it has is {}{}.",
                n.action,
                n.action,
                steps[0].part_params()
            )
        })
    };
    let line = |n: &NamedAction| Some(format!("{}: {}", n.place, problem(n)?));
    named.iter().filter_map(line).collect()
}

fn steps_of<'a>(model: &'a Model, action: &str) -> Vec<&'a Action> {
    let named = |a: &&Action| a.part_name() == action;
    model.actions.iter().filter(named).collect()
}

/// Why `named` does not say all the parameters that some step of the action has.
fn incomplete(steps: &[&Action], named: &NamedAction) -> Option<String> {
    let names = |a: &Action| -> Vec<String> {
        let vals = a.part_vals().iter();
        vals.map(|(name, _)| name.clone()).collect()
    };
    let all: Vec<Vec<String>> = steps.iter().map(|a| names(a)).collect();
    let first = all.iter().find(|names| !names.is_empty())?;
    let complete = match &named.params {
        None => all.iter().any(Vec::is_empty),
        Some(Value::Array(items)) => all.iter().any(|names| names.len() == items.len()),
        Some(Value::Object(map)) => all
            .iter()
            .any(|names| names.iter().all(|name| map.contains_key(name))),
        Some(_) => true,
    };
    if complete {
        return None;
    }
    let wanted = first.join(", ");
    let has = match &named.params {
        Some(Value::Array(items)) => format!("this gives {}", items.len()),
        Some(Value::Object(map)) => {
            let left_out: Vec<&str> = first
                .iter()
                .filter(|name| !map.contains_key(*name))
                .map(String::as_str)
                .collect();
            format!("this leaves out {}", left_out.join(", "))
        }
        _ => "this gives none".to_string(),
    };
    let example: Vec<String> = first.iter().map(|name| format!("<{name}>")).collect();
    Some(format!(
        "{} has the params ({wanted}), and {has}: the checker would take any that fits, and a step \
         on another one would pass. Write params: [{}]. If only the service knows which one it \
         was, read it: params: [{{ from: probe.<name>.<path> }}].",
        named.action,
        example.join(", ")
    ))
}

/// Whether `value` is known before the run.
fn is_fixed(value: &Value) -> bool {
    match value {
        Value::Object(map) => !is_projection_descriptor(map) && map.values().all(is_fixed),
        Value::Array(items) => items.iter().all(is_fixed),
        other => placeholders(&other.to_string()).is_empty(),
    }
}

pub(super) fn to_json(value: &Value) -> Json {
    let entries = parse_trace_entries(&format!("[{value}]")).unwrap_or_default();
    entries.into_iter().next().map_or(Json::Null, |(_, j)| j)
}
