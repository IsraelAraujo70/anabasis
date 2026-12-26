//! The names that the probes and the projections of an action map take from its steps. What names
//! something that no step saves can never be read, and leaving it out would leave no word of it.

use std::collections::BTreeSet;
use std::sync::LazyLock;

use regex::Regex;
use serde_json::Value;
use serde_yaml::Value as Yaml;

use crate::lifecycle::is_run_name;
use crate::spec::is_projection_descriptor;

use super::action_map::{ActionMap, How};
use super::observe::saved_in;
use super::placeholders::is_from_model;
use super::step_check::{STAND_IN, STAND_IN_NAME, fill_text};

static NAME: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\{\{([A-Za-z_][A-Za-z0-9_.-]*)\}\}").unwrap());

/// Every name in `map` that is never known where it is, each with its place.
pub(super) fn name_problems(map: &ActionMap) -> Vec<String> {
    let mut saved = BTreeSet::new();
    let mut observed = Vec::new();
    for (name, action) in &map.actions {
        let section = match action.how {
            How::Call => "calls",
            How::Internal => "internal",
            How::Simulated => "simulated",
        };
        for step in &action.steps {
            let step = json_of(step);
            saved_in(&step, &mut saved);
            collect_observes(&step, &format!("{section}.{name}: observe"), &mut observed);
        }
    }
    // A name may have a value of the model in it, as in `save: { "id_{{param.0}}": id }`.
    let saved: Vec<String> = (saved.iter()).map(|name| of_the_step(name)).collect();
    let defaults = map.formal.observe_defaults.iter();
    observed.extend(defaults.filter_map(|d| {
        let json = serde_json::to_value(d).ok()?;
        Some((DEFAULTS.to_string(), json))
    }));
    let initial = map.formal.initial.iter();
    observed.extend(initial.filter_map(|i| {
        let json = serde_json::to_value(i).ok()?;
        Some(("formal.initial".to_string(), json))
    }));

    let mut problems = BTreeSet::new();
    let mut used = BTreeSet::new();
    for (place, observe) in &observed {
        if place == DEFAULTS {
            problems.extend(of_the_model(observe, &saved).map(|p| format!("{place}: {p}")));
        }
        let (mut named, mut probes) = (Vec::new(), BTreeSet::new());
        names_in(&observe["state"], &mut named, &mut probes);
        let listed = observe["probes"].as_array().into_iter().flatten();
        probes.extend(listed.filter_map(Value::as_str).map(of_the_step));
        for name in &probes {
            let found: Vec<_> = map.formal.probes.keys().filter(|p| fits(name, p)).collect();
            if found.is_empty() {
                problems.insert(format!(
                    "{place}: there is no probe '{name}' in formal.probes"
                ));
            }
            used.extend(found.into_iter().cloned());
        }
        for name in named.iter().filter(|n| !is_known(n, &saved)) {
            problems.insert(match is_run_name(name) {
                true => format!("{place}: '{{{{{name}}}}}' is not known here. {ONLY_PROBES}"),
                false => format!("{place}: {}", unsaved(name)),
            });
        }
    }
    // One that nothing uses, such as one of the `base`, is never read.
    for (name, probe) in map.formal.probes.iter().filter(|(n, _)| used.contains(*n)) {
        let mut named = Vec::new();
        let probe_json = serde_json::to_value(probe).unwrap_or_default();
        problems.extend(
            of_the_model(&probe_json, &saved).map(|p| format!("formal.probes.{name}: {p}")),
        );
        names_in(&probe_json, &mut named, &mut BTreeSet::new());
        for name_in in named.iter().filter(|n| !is_known(n, &saved)) {
            let place = format!("formal.probes.{name}");
            match (is_run_name(name_in), probe.takes_run_names()) {
                (true, true) => {}
                (true, false) => {
                    problems.insert(format!(
                        "{place}: a probe of type {} does not know '{{{{{name_in}}}}}'. {ONLY_PROBES}",
                        probe.kind()
                    ));
                }
                (false, _) => {
                    problems.insert(format!("{place}: {}", unsaved(name_in)));
                }
            }
        }
    }
    // What the model gives has no name of its own to show.
    let shown = problems.into_iter().map(|p| p.replace(STAND_IN_NAME, "*"));
    shown.collect()
}

const DEFAULTS: &str = "formal.observe_defaults";
const ONLY_PROBES: &str = "Only probes of type exec, dynamodb and sqs know the names of the run: \
                           write a fixed name here, or `save` it in a step before";

fn unsaved(name: &str) -> String {
    format!(
        "nothing saves '{{{{{name}}}}}', so this could never be read. Fix the name, or `save` it in \
         a step of the map"
    )
}

/// The `observe` of a step, also of one inside a `wait_until`.
fn collect_observes(step: &Value, place: &str, out: &mut Vec<(String, Value)>) {
    if step["observe"].is_object() {
        out.push((place.to_string(), step["observe"].clone()));
    }
    if step["step"].is_object() {
        collect_observes(&step["step"], place, out);
    }
}

/// The names that the texts and the keys of `value` take from a step, and the probes it reads.
fn names_in(value: &Value, names: &mut Vec<String>, probes: &mut BTreeSet<String>) {
    let of_text = |text: &str, names: &mut Vec<String>| {
        let text = fill_text(text);
        names.extend(NAME.captures_iter(&text).map(|c| c[1].to_string()));
    };
    match value {
        Value::String(text) => of_text(text, names),
        Value::Array(items) => items.iter().for_each(|v| names_in(v, names, probes)),
        Value::Object(map) => {
            if is_projection_descriptor(map)
                && let Some((kind, rest)) = map["from"].as_str().and_then(|f| f.split_once('.'))
            {
                let rest = of_the_step(rest);
                let name = rest.split('.').next().unwrap_or_default().to_string();
                match kind {
                    "probe" => {
                        probes.insert(name);
                    }
                    // `var.{{which}}` names what holds the name, which is looked at as any text.
                    "var" if !name.contains("{{") => names.push(name),
                    _ => {}
                }
            }
            for (key, inner) in map {
                of_text(key, names);
                names_in(inner, names, probes);
            }
        }
        _ => {}
    }
}

/// Whether some step may save it. When a part of a name comes from the model, any value may be there.
fn is_known(name: &str, saved: &[String]) -> bool {
    name == STAND_IN_NAME || saved.iter().any(|s| fits(s, name))
}

/// Whether the two may be the same text, with anything in the place of what the model gives.
fn fits(a: &str, b: &str) -> bool {
    fn parts(text: &str) -> Vec<Option<char>> {
        let mut out = Vec::new();
        for (i, piece) in text.split(STAND_IN_NAME).enumerate() {
            if i > 0 {
                out.push(None);
            }
            out.extend(piece.chars().map(Some));
        }
        out
    }
    let (a, b) = (parts(a), parts(b));
    // `may[j]`: whether the part of `a` so far may be the first `j` of `b`.
    let mut may = vec![true; b.len() + 1];
    for j in 1..=b.len() {
        may[j] = may[j - 1] && b[j - 1].is_none();
    }
    for one in &a {
        let before = may.clone();
        may[0] = before[0] && one.is_none();
        for j in 1..=b.len() {
            let other = &b[j - 1];
            may[j] = match (one, other) {
                (Some(x), Some(y)) => before[j - 1] && x == y,
                _ => before[j - 1] || before[j] || may[j - 1],
            };
        }
    }
    may[b.len()]
}

/// A text of a step, with something in the place of what the model gives.
fn of_the_step(text: &str) -> String {
    fill_text(text).replace(STAND_IN, STAND_IN_NAME)
}

/// Refuses what only a step has: the probes and the defaults are the same for all of them.
fn of_the_model(value: &Value, saved: &[String]) -> impl Iterator<Item = String> {
    static MODEL: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"\{\{\s*([A-Za-z_][^{}]*?)\s*\}\}").unwrap());
    let text = value.to_string();
    let names: BTreeSet<String> = (MODEL.captures_iter(&text))
        .map(|c| c[1].to_string())
        .filter(|name| is_from_model(name) && !saved.contains(name))
        .collect();
    names.into_iter().map(|name| {
        format!(
            "'{{{{{name}}}}}' is of one step of the model, and this is the same for all of them. Put \
             it in the `observe` of a step, or `save` the value and name that"
        )
    })
}

/// A step as JSON, where a key such as the `200` of `counts` is a text.
fn json_of(yaml: &Yaml) -> Value {
    match yaml {
        Yaml::Mapping(map) => {
            let text = |key: &Yaml| match key {
                Yaml::String(text) => text.clone(),
                other => serde_yaml::to_string(other)
                    .unwrap_or_default()
                    .trim()
                    .to_string(),
            };
            Value::Object(map.iter().map(|(k, v)| (text(k), json_of(v))).collect())
        }
        Yaml::Sequence(items) => Value::Array(items.iter().map(json_of).collect()),
        Yaml::Tagged(tagged) => json_of(&tagged.value),
        other => serde_json::to_value(other).unwrap_or_default(),
    }
}
