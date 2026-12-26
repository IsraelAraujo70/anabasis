//! Reads every step of an action map before anything runs, as the loader of specs would read it once
//! the model filled its placeholders. What only the model can tell is left for then.

use serde_yaml::Value as Yaml;

use crate::config::ProjectConfig;
use crate::spec::{FormalMode, ReproductionSpec, SleepStep, Step, step_forges_origin_ip};

use super::action_map::{ActionMap, How};
use super::placeholders::{is_from_model, is_text, whole_placeholder};

/// What stands in for a text that the model fills: a variable, which most fields take, as when a step
/// saved it. An error that quotes it is about a value nobody knows yet.
pub(super) const STAND_IN: &str = "{{zz1z}}";
pub(super) const STAND_IN_NAME: &str = "zz1z";

/// A place in a step, from its top.
type Place = Vec<Yaml>;

/// Everything wrong with the steps of `map`, each with the action it is in. With `config`, only what
/// does not agree with it.
pub(crate) fn step_problems(map: &ActionMap, config: Option<&ProjectConfig>) -> Vec<String> {
    let check = |spec: ReproductionSpec| match config {
        Some(config) => spec.validate_against_config(config),
        None => spec.validate(),
    };
    // What every spec made from the map shares is wrong once, and not in each step.
    let nothing = Step::Sleep(SleepStep {
        name: "none".to_string(),
        seconds: 1,
    });
    let mut problems = Vec::new();
    let shared = check(spec_with(map, nothing)).err();
    problems.extend(shared.iter().map(|e| format!("{e:#}")));

    for (name, action) in &map.actions {
        let section = match action.how {
            How::Call => "calls",
            How::Internal => "internal",
            How::Simulated => "simulated",
        };
        for (i, template) in action.steps.iter().enumerate() {
            let verdict = |step: Yaml| -> Result<(), String> {
                let step: Step = serde_yaml::from_value(step).map_err(|e| e.to_string())?;
                if shared.is_some() {
                    return Ok(());
                }
                check(spec_with(map, step)).map_err(|e| format!("{e:#}"))
            };
            if let Some(problem) = problem_of(template, verdict) {
                let step = match action.steps.len() {
                    1 => String::new(),
                    _ => format!(", step {}", i + 1),
                };
                let problem = problem.replace("step 'step': ", "");
                problems.push(format!("{section}.{name}{step}: {problem}"));
            }
        }
    }
    problems
}

/// A spec with `step` alone, and what the map gives to all of them.
fn spec_with(map: &ActionMap, step: Step) -> ReproductionSpec {
    let mut requires = map.requires.clone();
    // Asked of the whole spec, not of each step.
    requires.forge_origin_ip &= step_forges_origin_ip(&step);
    // The command line may give another model, and its path is checked when it is loaded.
    let mut formal = map.formal_spec("Model.tla".to_string(), None, 0);
    formal.mode = FormalMode::Strict;
    ReproductionSpec {
        id: "map".to_string(),
        title: "map".to_string(),
        source: "map".to_string(),
        tags: Vec::new(),
        requires,
        formal: Some(formal),
        steps: vec![step],
    }
}

/// The error of `template`, if it has one whatever the model says. When in doubt, none: what is
/// missed here is still found when the step is rendered.
fn problem_of(template: &Yaml, verdict: impl Fn(Yaml) -> Result<(), String>) -> Option<String> {
    let mut step = template.clone();
    let mut filled = Vec::new();
    fill(&mut step, &mut Vec::new(), &mut filled);
    // The names are for people, and errors quote them.
    let mut at = Some(&mut step);
    while let Some(Yaml::Mapping(map)) = at {
        map.insert("name".into(), "step".into());
        at = map.get_mut("step");
    }
    let error = verdict(step.clone()).err()?;
    if error.contains(STAND_IN_NAME) {
        return None;
    }
    // An error that is not there, or is another, without a field that the model fills is about it.
    filled
        .iter()
        .all(|place| error_without(&step, place, &verdict).is_none_or(|other| other == error))
        .then_some(error)
}

/// What is wrong with `step` without the field at `place`, or, when it cannot do without it, without
/// the one that field is in. `None` when that is the whole step.
fn error_without(
    step: &Yaml,
    place: &[Yaml],
    verdict: impl Fn(Yaml) -> Result<(), String>,
) -> Option<String> {
    for depth in (1..=place.len()).rev() {
        let mut without = step.clone();
        remove(&mut without, &place[..depth]);
        match verdict(without) {
            Err(e) if e.contains("missing field") => {}
            Err(e) => return Some(e),
            Ok(()) => return Some(String::new()),
        }
    }
    None
}

fn remove(step: &mut Yaml, place: &[Yaml]) {
    let Some((last, path)) = place.split_last() else {
        return;
    };
    let mut at = Some(step);
    for key in path {
        at = at.and_then(|value| child(value, key));
    }
    match at {
        Some(Yaml::Mapping(map)) => {
            map.remove(last);
        }
        Some(Yaml::Sequence(items)) => {
            if let Some(i) = last.as_u64().and_then(|i| usize::try_from(i).ok()) {
                items.remove(i);
            }
        }
        _ => {}
    }
}

fn child<'a>(value: &'a mut Yaml, key: &Yaml) -> Option<&'a mut Yaml> {
    match value {
        Yaml::Mapping(map) => map.get_mut(key),
        Yaml::Sequence(items) => items.get_mut(usize::try_from(key.as_u64()?).ok()?),
        _ => None,
    }
}

/// Puts something in place of all that the model fills, and says where there is a text now. A number
/// gets one that fits.
fn fill(value: &mut Yaml, place: &mut Place, filled: &mut Vec<Place>) {
    let key = |i: usize| place.iter().rev().filter_map(Yaml::as_str).nth(i);
    match value {
        Yaml::String(text) => {
            let is_whole = whole_placeholder(text).is_some_and(is_from_model);
            // Every value under `headers` is a text, whatever its name.
            let is_text = is_text(key(0)) || key(1) == Some("headers");
            if is_whole
                && !is_text
                && let Some(typed) = typed_value(key(0), key(1), place.last())
            {
                *value = typed;
                return;
            }
            let with_text = fill_text(text);
            if with_text != *text {
                *text = with_text;
                filled.push(place.clone());
            }
        }
        Yaml::Sequence(items) => {
            for (i, item) in items.iter_mut().enumerate() {
                place.push((i as u64).into());
                fill(item, place, filled);
                place.pop();
            }
        }
        Yaml::Mapping(map) => {
            for (key, mut value) in std::mem::take(map) {
                let key: Yaml = match key.as_str() {
                    Some(name) => fill_text(name).replace(STAND_IN, STAND_IN_NAME).into(),
                    None => key,
                };
                place.push(key.clone());
                fill(&mut value, place, filled);
                place.pop();
                map.insert(key, value);
            }
        }
        _ => {}
    }
}

/// A right value for a field that takes no text. The numbers fit the limits of any step.
fn typed_value(key: Option<&str>, parent: Option<&str>, last: Option<&Yaml>) -> Option<Yaml> {
    let in_a_list = last.is_some_and(Yaml::is_u64);
    Some(match (key?, parent) {
        ("status", _) => 200.into(),
        ("one_of", Some("status")) if in_a_list => 200.into(),
        ("one_of", Some("status")) => Yaml::Sequence(vec![200.into()]),
        ("timeout_s", _) => 1200.into(),
        ("interval_s", _) => 1.into(),
        ("seconds" | "rows" | "deleted" | "ttl_ms" | "duplicate" | "min_bytes" | "length", _) => {
            2.into()
        }
        _ => return None,
    })
}

/// Replaces the placeholders of the model in `input`, the innermost first, and leaves the variables.
pub(super) fn fill_text(input: &str) -> String {
    let mut out = input.to_string();
    let mut from = 0;
    while let Some(close) = out[from..].find("}}").map(|i| from + i) {
        match out[..close].rfind("{{") {
            Some(open) if is_from_model(out[open + 2..close].trim()) => {
                // Inside another placeholder, it is a part of a name.
                let is_inner =
                    out[..open].matches("{{").count() > out[..open].matches("}}").count();
                let with = if is_inner { STAND_IN_NAME } else { STAND_IN };
                out.replace_range(open..close + 2, with);
                from = open + with.len();
            }
            _ => from = close + 2,
        }
    }
    out
}
