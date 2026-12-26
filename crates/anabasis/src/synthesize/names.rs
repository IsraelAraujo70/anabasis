//! The names that the probes and the projections of an action map take from its steps. What names
//! something that no step saves can never be read, and leaving it out would leave no word of it.

use std::collections::BTreeSet;
use std::sync::LazyLock;

use regex::Regex;
use serde_json::Value;

use crate::lifecycle::is_run_name;
use crate::spec::is_projection_descriptor;

use super::action_map::{ActionMap, How};
use super::observe::saved_in;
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
            // A key that no JSON has: the step is refused for it elsewhere.
            let Ok(step) = serde_json::to_value(step) else {
                return Vec::new();
            };
            saved_in(&step, &mut saved);
            collect_observes(&step, &format!("{section}.{name}: observe"), &mut observed);
        }
    }
    // A name may have a value of the model in it, as in `save: { "id_{{param.0}}": id }`.
    let saved: Vec<String> = (saved.iter())
        .map(|name| fill_text(name).replace(STAND_IN, STAND_IN_NAME))
        .collect();
    let defaults = map.formal.observe_defaults.iter();
    observed.extend(defaults.filter_map(|d| {
        let json = serde_json::to_value(d).ok()?;
        Some(("formal.observe_defaults".to_string(), json))
    }));
    let initial = map.formal.initial.iter();
    observed.extend(initial.filter_map(|i| {
        let json = serde_json::to_value(i).ok()?;
        Some(("formal.initial".to_string(), json))
    }));

    let mut problems = BTreeSet::new();
    let mut probes = BTreeSet::new();
    for (place, observe) in &observed {
        let mut named = Vec::new();
        names_in(&observe["state"], &mut named, &mut probes);
        let listed = observe["probes"].as_array().into_iter().flatten();
        probes.extend(listed.filter_map(Value::as_str).map(str::to_string));
        for name in named.iter().filter(|n| !is_known(n, &saved)) {
            problems.insert(match is_run_name(name) {
                true => format!("{place}: '{{{{{name}}}}}' is not known here. {ONLY_PROBES}"),
                false => format!("{place}: {}", unsaved(name)),
            });
        }
    }
    // One that nothing uses, such as one of the `base`, is never read.
    for (name, probe) in map
        .formal
        .probes
        .iter()
        .filter(|(n, _)| probes.contains(*n))
    {
        let mut named = Vec::new();
        let probe_json = serde_json::to_value(probe).unwrap_or_default();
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
    problems.into_iter().collect()
}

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
                let name = rest.split('.').next().unwrap_or_default();
                match kind {
                    "probe" => {
                        probes.insert(name.to_string());
                    }
                    "var" if !name.contains("{{") => names.push(name.to_string()),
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
    let fits = |pattern: &str, name: &str| {
        let parts: Vec<String> = pattern.split(STAND_IN_NAME).map(regex::escape).collect();
        Regex::new(&format!("^{}$", parts.join(".*"))).is_ok_and(|r| r.is_match(name))
    };
    name == STAND_IN_NAME || saved.iter().any(|s| fits(s, name) || fits(name, s))
}
