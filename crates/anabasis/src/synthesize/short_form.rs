//! The short form of a step in an action map: one key says what the step is and gives its main
//! value (`POST: wallet/tx/open`, `sql: SELECT ...`). Turned into the long form of a spec.

use anyhow::{Context, Result, bail};
use serde_yaml::{Mapping, Value as Yaml};

use crate::spec::Actor;

const METHODS: [&str; 6] = ["GET", "POST", "PUT", "PATCH", "DELETE", "OPTIONS"];

/// The other short keys: the type of the step and the field that takes the value.
const KEYS: [(&str, &str, &str); 2] = [
    ("sql", "sql", "query"),
    ("sql_write", "sql_write", "statement"),
];

/// A wait without its own numbers.
const WAIT_TIMEOUT_S: u64 = 30;
const WAIT_INTERVAL_S: u64 = 1;

/// The long form of `step`, which may already be in it.
pub(super) fn full_step(step: Yaml) -> Result<Yaml> {
    let Yaml::Mapping(mut map) = step else {
        bail!("a step has to be a mapping");
    };
    if !map.contains_key("type") {
        if let Some(wait) = map.remove("wait") {
            if let Some((other, _)) = map.iter().next() {
                bail!("'{}' goes inside 'wait'", other.as_str().unwrap_or("?"));
            }
            return wait_step(wait);
        }
        expand_key(&mut map)?;
    }
    match map.get("type").and_then(Yaml::as_str) {
        Some("http") => expand_status(&mut map),
        // What the test writes is never the thing being proved.
        Some("sql_write" | "redis_write") => {
            map.entry("role".into()).or_insert_with(|| "setup".into());
        }
        _ => {}
    }
    Ok(Yaml::Mapping(map))
}

fn expand_key(map: &mut Mapping) -> Result<()> {
    let shorts = METHODS.into_iter().chain(KEYS.map(|(key, ..)| key));
    let found: Vec<&str> = shorts.filter(|key| map.contains_key(key)).collect();
    let [key] = found[..] else {
        bail!(
            "a step needs one 'type', or one of the short keys {}, sql, sql_write and wait",
            METHODS.join(", ")
        );
    };
    let value = map.remove(key).expect("found above");
    let mut set = |field: &str, value: Yaml| match map.insert(field.into(), value) {
        Some(_) => bail!("'{field}' is already given by '{key}'"),
        None => Ok(()),
    };
    if let Some((_, kind, field)) = KEYS.into_iter().find(|(short, ..)| *short == key) {
        set("type", kind.into())?;
        return set(field, value);
    }
    let Yaml::String(target) = value else {
        bail!("'{key}' takes service/path, such as {key}: api/orders");
    };
    set("type", "http".into())?;
    set("method", key.into())?;
    match target.split_once('/') {
        // The service or provider has a key of its own.
        Some(("", _)) => set("path", target.into()),
        Some((service, path)) => {
            set("service", service.into())?;
            set("path", format!("/{path}").into())
        }
        None => bail!("'{key}: {target}' has no path: write {key}: {target}/"),
    }
}

/// `expect: 200` and `expect: [200, 409]` give the status alone.
fn expand_status(map: &mut Mapping) {
    let Some(expect) = map.get_mut("expect") else {
        return;
    };
    let field = |key: &str, value: Yaml| Yaml::Mapping(Mapping::from_iter([(key.into(), value)]));
    match expect {
        Yaml::Number(_) | Yaml::String(_) => *expect = field("status", expect.clone()),
        Yaml::Sequence(_) => *expect = field("status", field("one_of", expect.clone())),
        _ => {}
    }
}

/// A `wait_until` step from the read to repeat, which may also carry the keys of the wait.
pub(super) fn wait_step(wait: Yaml) -> Result<Yaml> {
    let Yaml::Mapping(mut read) = wait else {
        bail!("a wait takes the read to repeat, such as {{ sql: ..., expect: [...] }}");
    };
    let mut step = Mapping::from_iter([("type".into(), "wait_until".into())]);
    for key in ["name", "role", "observe"] {
        if let Some(value) = read.remove(key) {
            step.insert(key.into(), value);
        }
    }
    for (key, default) in [
        ("timeout_s", WAIT_TIMEOUT_S),
        ("interval_s", WAIT_INTERVAL_S),
    ] {
        step.insert(key.into(), read.remove(key).unwrap_or(default.into()));
    }
    let read = full_step(Yaml::Mapping(read)).context("the read of the wait")?;
    let kind = read.get("type").and_then(Yaml::as_str).unwrap_or_default();
    if kind == "wait_until" || Actor::of_yaml(&read)? != Some(Actor::Reader) {
        bail!("a wait only reads: give it a sql, a GET, a redis or a log, not '{kind}'");
    }
    let filled = |key: &str| match read.get(key) {
        Some(Yaml::Sequence(list)) => !list.is_empty(),
        Some(Yaml::Mapping(map)) => !map.is_empty(),
        _ => false,
    };
    if kind != "log" && !filled("expect") && !filled("save") {
        bail!(
            "a wait needs 'expect', or a 'save' that finds something: without it, any read ends it"
        );
    }
    step.insert("step".into(), read);
    Ok(Yaml::Mapping(step))
}
