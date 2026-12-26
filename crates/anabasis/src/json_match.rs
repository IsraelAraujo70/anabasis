//! Dotted JSON path lookup, condition evaluation, `{{var}}` interpolation, and
//! `save` variable extraction.
//!
//! All mismatch descriptions wrap potentially long values with
//! [`crate::redact::marked`] rather than truncating directly, preserving the
//! single-exit redaction guarantee.

use std::collections::BTreeMap;
use std::sync::LazyLock;

use anyhow::{Result, bail};
use regex::Regex;
use serde_json::Value;

use crate::redact::{MAX_SHOWN, REDACTED, marked, redact_value};
use crate::spec::{Condition, Includes, Operator, SaveSpec};

pub use crate::redact::is_secret_field;

static VAR_PLACEHOLDER: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\{\{([A-Za-z_][A-Za-z0-9_]*)\}\}").unwrap());
static VAR_NAME: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[A-Za-z_][A-Za-z0-9_]*$").unwrap());

/// Result of extracting `save` specifications from a JSON value.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ExtractedSaves {
    /// Every extracted value (used by steps such as `redis` where all saved
    /// values are added to the runtime redaction set).
    pub all: Vec<String>,
    /// Subset of values saved from secret-named paths or into secret-named
    /// variables (detected via [`is_secret_field`]).
    pub secrets: Vec<String>,
}

/// How a value saved by [`SaveSpec::Whole`] is kept and asked for: as `=name`, which no `{{name}}`
/// of a YAML reaches, and in JSON.
pub(crate) fn whole_placeholder(name: &str) -> String {
    format!("{{{{={name}}}}}")
}

/// The name that a saved value is kept under.
pub(crate) fn kept_as(name: &str, save: &SaveSpec) -> String {
    match save {
        SaveSpec::Whole(w) if !w.as_text => format!("={name}"),
        _ => name.to_string(),
    }
}

/// The value whole, when `text` is nothing but the placeholder of one that was saved.
fn whole_value(text: &str, vars: &BTreeMap<String, String>) -> Option<Value> {
    let name = text.strip_prefix("{{")?.strip_suffix("}}")?;
    let kept = name.starts_with('=').then(|| vars.get(name))??;
    serde_json::from_str(kept).ok()
}

/// Whether they are the same: `10.0` is `10`, as in TypeScript. Two whole numbers are compared digit
/// by digit, and one past 2^53 is not the same as anything with a decimal, which may have lost some.
fn same(a: &Value, b: &Value) -> bool {
    const EXACT: f64 = 9_007_199_254_740_992.0;
    match (a, b) {
        (Value::Number(a), Value::Number(b)) => {
            let whole = !a.is_f64() && !b.is_f64();
            let exact = |n: &serde_json::Number| n.as_f64().is_some_and(|n| n.abs() < EXACT);
            (whole || (exact(a) && exact(b)))
                && compare_json_numbers(a, b) == Some(std::cmp::Ordering::Equal)
        }
        (Value::Array(a), Value::Array(b)) => {
            a.len() == b.len() && a.iter().zip(b).all(|(a, b)| same(a, b))
        }
        (Value::Object(a), Value::Object(b)) => {
            let has = |(k, a): (&String, &Value)| b.get(k).is_some_and(|b| same(a, b));
            a.len() == b.len() && a.iter().all(has)
        }
        (a, b) => a == b,
    }
}

/// Why `toContain` does not hold. What it cannot look at never holds, with `not` either.
fn not_included(found: &Value, i: &Includes) -> Option<String> {
    let of_text = |text: &str| match &i.item {
        Value::String(piece) => {
            // In a JSON a quote has a `\` before it, so what must not be there is looked for both ways.
            let escaped = i.in_json && i.not && text.contains(json_inside(piece).as_str());
            Ok(text
                .matches(piece.as_str())
                .count()
                .max(usize::from(escaped)))
        }
        _ => Err("a text has only texts in it"),
    };
    let counted = match found {
        found if i.in_json => of_text(&found.to_string()),
        Value::String(text) => of_text(text),
        Value::Array(items) => {
            let other = |v: &&Value| std::mem::discriminant(*v) != std::mem::discriminant(&i.item);
            match i.not && items.iter().any(|v| other(&v)) {
                true => {
                    Err("the list has items of another type, which are never equal to this one")
                }
                false => Ok(items.iter().filter(|v| same(v, &i.item)).count()),
            }
        }
        _ => Err("this is neither a text nor a list"),
    };
    match counted {
        Err(why) => Some(format!(
            "{why}: say it of a field, or of `JSON.stringify(...)`"
        )),
        Ok(n) => {
            let right = match (i.not, i.times) {
                (true, _) => n == 0,
                (false, None) => n > 0,
                (false, Some(times)) => n == times,
            };
            (!right).then(|| format!("it is there {n} times"))
        }
    }
}

/// The text as it is inside a JSON, without the quotes around it.
fn json_inside(text: &str) -> String {
    let json = Value::from(text).to_string();
    json[1..json.len() - 1].to_string()
}

/// Every text, number and boolean in `value`, as it is without quotes, and whether its path or
/// `secret` says that it is one.
fn leaves(value: &Value, secret: bool, out: &mut ExtractedSaves) {
    let text = match value {
        Value::Array(items) => return items.iter().for_each(|v| leaves(v, secret, out)),
        Value::Object(map) => {
            let each = |(k, v): (&String, &Value)| leaves(v, secret || is_secret_field(k), out);
            return map.iter().for_each(each);
        }
        Value::Null => return,
        Value::String(s) => s.clone(),
        other => other.to_string(),
    };
    if secret {
        out.secrets.push(text.clone());
    }
    out.all.push(text);
}

/// Looks up a dotted path with 0-based array indices (`a.b.0.c`).
/// An empty path `""` targets the whole value.
pub fn lookup<'a>(value: &'a Value, path: &str) -> Option<&'a Value> {
    if path.is_empty() {
        return Some(value);
    }
    path.split('.')
        .try_fold(value, |current, segment| match current {
            Value::Object(map) => map.get(segment),
            Value::Array(items) => segment.parse::<usize>().ok().and_then(|idx| items.get(idx)),
            _ => None,
        })
}

/// Evaluates `conditions` in order and returns the first mismatch description
/// (or `None` if all match). Uses non-opaque mode (`opaque = false`).
pub fn check(value: &Value, conditions: &[Condition]) -> Result<Option<String>> {
    check_with(value, conditions, false)
}

/// Evaluates `conditions` in order and returns the first mismatch description
/// (or `None` if all match).
///
/// Values under secret-named keys are replaced with `<redacted>`, and long
/// values are marked with [`marked`] for truncation at exit. When `opaque` is
/// `true` (e.g. `redis` steps), only numbers, booleans, and `null` are shown;
/// strings, arrays, and objects are rendered as `<redacted>`.
pub fn check_with(value: &Value, conditions: &[Condition], opaque: bool) -> Result<Option<String>> {
    for cond in conditions {
        let found = lookup(value, &cond.path);
        let secret = opaque || cond.path.split('.').any(is_secret_field);
        let show = |v: Option<&Value>| match v {
            None => "(missing)".to_string(),
            Some(v @ (Value::Number(_) | Value::Bool(_) | Value::Null)) if opaque => v.to_string(),
            Some(_) if secret => REDACTED.to_string(),
            Some(v) => marked(&redact_value(v).to_string(), MAX_SHOWN),
        };
        let snippet = |s: &str| visible_snippet(s, secret);
        let mut actual_override = None;

        let mismatch = match cond.operator()? {
            Operator::Equals(expected) => {
                (found != Some(expected)).then(|| format!("expected {}", show(Some(expected))))
            }
            Operator::OneOf(accepted) => {
                (!found.is_some_and(|a| accepted.contains(a))).then(|| {
                    let list: Vec<String> = accepted.iter().map(|v| show(Some(v))).collect();
                    format!("expected one of [{}]", list.join(", "))
                })
            }
            Operator::Same(accepted) => {
                (!found.is_some_and(|a| accepted.iter().any(|v| same(a, v)))).then(|| {
                    let list: Vec<String> = accepted.iter().map(|v| show(Some(v))).collect();
                    match list.as_slice() {
                        [one] => format!("expected {one}"),
                        all => format!("expected one of [{}]", all.join(", ")),
                    }
                })
            }
            Operator::Includes(i) => {
                let why = match found {
                    None => Some("there is nothing there".to_string()),
                    Some(found) => not_included(found, i),
                };
                why.map(|why| {
                    format!(
                        "expected {} ({why})",
                        includes_text(i, &show(Some(&i.item)))
                    )
                })
            }
            Operator::Undefined => {
                let (above, field) = cond.path.rsplit_once('.').unwrap_or(("", &cond.path));
                let has_place = match lookup(value, above) {
                    Some(Value::Object(_)) => true,
                    Some(Value::Array(_)) => field.parse::<usize>().is_ok(),
                    _ => false,
                };
                (found.is_some() || !has_place).then(|| match has_place {
                    true => "expected not to exist".to_string(),
                    false => format!(
                        "expected not to exist in '{}', which has no such field",
                        label(above)
                    ),
                })
            }
            Operator::Contains(needle) => (!found.is_some_and(|a| value_text(a).contains(needle)))
                .then(|| format!("expected to contain {}", snippet(needle))),
            Operator::NotContains(needle) => (found.is_none_or(|a| value_text(a).contains(needle)))
                .then(|| format!("expected not to contain {}", snippet(needle))),
            Operator::Exists(expected) => (found.is_some() != expected).then(|| {
                if expected {
                    "expected to exist".to_string()
                } else {
                    "expected not to exist".to_string()
                }
            }),
            Operator::Length(expected) => {
                let len = found.and_then(value_length);
                (len != Some(expected)).then(|| {
                    actual_override = Some(match (found, len) {
                        (None, _) => "(missing)".to_string(),
                        (Some(_), Some(n)) => n.to_string(),
                        (Some(_), None) => {
                            "value without length (neither array nor string)".to_string()
                        }
                    });
                    format!("expected length {expected}")
                })
            }
            Operator::Occurrences(needle, expected) => {
                let counted = found.map(|a| value_text(a).matches(needle).count());
                (counted != Some(expected)).then(|| {
                    actual_override = Some(match counted {
                        None => "(missing)".to_string(),
                        Some(n) => format!("{n} times"),
                    });
                    format!("expected {} {expected} times", snippet(needle))
                })
            }
            Operator::Gt(expected) => compare_numeric_condition(found, expected, ">", |o| {
                o == std::cmp::Ordering::Greater
            }),
            Operator::Gte(expected) => compare_numeric_condition(found, expected, ">=", |o| {
                matches!(o, std::cmp::Ordering::Greater | std::cmp::Ordering::Equal)
            }),
            Operator::Lt(expected) => {
                compare_numeric_condition(found, expected, "<", |o| o == std::cmp::Ordering::Less)
            }
            Operator::Lte(expected) => compare_numeric_condition(found, expected, "<=", |o| {
                matches!(o, std::cmp::Ordering::Less | std::cmp::Ordering::Equal)
            }),
        };

        if let Some(expected_msg) = mismatch {
            return Ok(Some(format!(
                "{}: {expected_msg}, got {}",
                label(&cond.path),
                actual_override.unwrap_or_else(|| show(found))
            )));
        }
    }
    Ok(None)
}

/// Array item count or string character count; `None` for other JSON types.
fn value_length(v: &Value) -> Option<usize> {
    match v {
        Value::Array(items) => Some(items.len()),
        Value::String(s) => Some(s.chars().count()),
        _ => None,
    }
}

fn compare_json_numbers(
    actual: &serde_json::Number,
    expected: &serde_json::Number,
) -> Option<std::cmp::Ordering> {
    if let (Some(a), Some(b)) = (actual.as_i64(), expected.as_i64()) {
        return Some(a.cmp(&b));
    }
    if let (Some(a), Some(b)) = (actual.as_u64(), expected.as_u64()) {
        return Some(a.cmp(&b));
    }
    match (actual.as_f64(), expected.as_f64()) {
        (Some(a), Some(b)) => a.partial_cmp(&b),
        _ => None,
    }
}

fn compare_numeric_condition<F>(
    found: Option<&Value>,
    expected: &serde_json::Number,
    op_symbol: &str,
    predicate: F,
) -> Option<String>
where
    F: FnOnce(std::cmp::Ordering) -> bool,
{
    let ok = match found {
        Some(Value::Number(actual)) => {
            compare_json_numbers(actual, expected).is_some_and(predicate)
        }
        _ => false,
    };
    (!ok).then(|| format!("expected {op_symbol} {expected}"))
}

fn includes_text(i: &Includes, item: &str) -> String {
    let not = if i.not { "not " } else { "" };
    let times = i.times.map_or(String::new(), |n| format!(" {n} times"));
    let json = if i.in_json { " in its JSON" } else { "" };
    format!("{not}to contain {item}{times}{json}")
}

fn label(path: &str) -> &str {
    if path.is_empty() {
        "(whole value)"
    } else {
        path
    }
}

/// Text form used by `contains`, `not_contains`, and `occurrences`: raw string
/// for JSON strings, compact JSON serialization for all other types.
fn value_text(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

fn visible_snippet(needle: &str, secret: bool) -> String {
    if secret {
        REDACTED.to_string()
    } else {
        marked(&format!("{needle:?}"), MAX_SHOWN)
    }
}

/// Human-readable description of a matched condition (with secret values hidden).
pub fn describe(cond: &Condition) -> String {
    describe_with(cond, false)
}

/// Like [`describe`]; when `opaque` is `true` (e.g. `redis` steps), only
/// numbers, booleans, and `null` are printed.
pub fn describe_with(cond: &Condition, opaque: bool) -> String {
    let secret = opaque || cond.path.split('.').any(is_secret_field);
    let show = |v: &Value| match v {
        Value::Number(_) | Value::Bool(_) | Value::Null if opaque => v.to_string(),
        _ if secret => REDACTED.to_string(),
        _ => redact_value(v).to_string(),
    };
    let lbl = label(&cond.path);
    match cond.operator() {
        Ok(Operator::Equals(e)) => format!("{lbl} = {}", show(e)),
        Ok(Operator::Includes(i)) => format!("{lbl} {}", includes_text(i, &show(&i.item))),
        Ok(Operator::Same([one])) => format!("{lbl} = {}", show(one)),
        Ok(Operator::OneOf(list) | Operator::Same(list)) => format!(
            "{lbl} in [{}]",
            list.iter().map(show).collect::<Vec<_>>().join(", ")
        ),
        Ok(Operator::Contains(t)) => format!("{lbl} contains {}", visible_snippet(t, secret)),
        Ok(Operator::NotContains(t)) => {
            format!("{lbl} does not contain {}", visible_snippet(t, secret))
        }
        Ok(Operator::Exists(true)) => format!("{lbl} exists"),
        Ok(Operator::Exists(false) | Operator::Undefined) => format!("{lbl} does not exist"),
        Ok(Operator::Length(n)) => format!("{lbl} has length {n}"),
        Ok(Operator::Occurrences(t, n)) => {
            format!("{lbl} has {} {n} times", visible_snippet(t, secret))
        }
        Ok(Operator::Gt(n)) => format!("{lbl} > {n}"),
        Ok(Operator::Gte(n)) => format!("{lbl} >= {n}"),
        Ok(Operator::Lt(n)) => format!("{lbl} < {n}"),
        Ok(Operator::Lte(n)) => format!("{lbl} <= {n}"),
        Err(_) => String::new(),
    }
}

/// Replaces every valid `{{var}}` placeholder with `"v"` so static validators
/// can check key/pattern syntax before runtime variable values are known.
pub fn strip_vars(input: &str) -> String {
    VAR_PLACEHOLDER.replace_all(input, "v").into_owned()
}

/// The names of the `{{var}}` placeholders in `input`.
pub(crate) fn placeholders(input: &str) -> std::collections::BTreeSet<String> {
    VAR_PLACEHOLDER
        .captures_iter(input)
        .map(|caps| caps[1].to_string())
        .collect()
}

/// Returns `true` if `name` is a valid `save` / `{{var}}` identifier.
pub fn is_valid_var_name(name: &str) -> bool {
    VAR_NAME.is_match(name)
}

/// Replaces `{{var}}` placeholders in `input` using `vars`.
///
/// Rejects malformed `{{` sequences (e.g. `{{ name }}`, `{{bad-name}}`, stray
/// `{{`) and undefined variables; runtime callers treat errors as `Inconclusive`.
pub fn interpolate(input: &str, vars: &BTreeMap<String, String>) -> Result<String> {
    let stripped = VAR_PLACEHOLDER.replace_all(input, "");
    if let Some(pos) = stripped.find("{{") {
        let near = marked(&stripped[pos..], 24);
        bail!(
            "malformed placeholder near '{near}': use {{{{name}}}} with ASCII letters, digits, and '_'"
        );
    }
    let mut missing = None;
    let replaced =
        VAR_PLACEHOLDER.replace_all(input, |caps: &regex::Captures| match vars.get(&caps[1]) {
            Some(v) => v.clone(),
            None => {
                missing.get_or_insert_with(|| caps[1].to_string());
                String::new()
            }
        });
    if let Some(name) = missing {
        bail!("variable {{{{{name}}}}} used before being saved");
    }
    Ok(replaced.into_owned())
}

/// Recursively applies [`interpolate`] to every string inside a JSON value.
pub fn interpolate_json(value: &Value, vars: &BTreeMap<String, String>) -> Result<Value> {
    map_values(value, &mut |s| interpolate_value(s, vars))
}

fn interpolate_value(text: &str, vars: &BTreeMap<String, String>) -> Result<Value> {
    match whole_value(text, vars) {
        Some(whole) => Ok(whole),
        None => interpolate(text, vars).map(Value::String),
    }
}

/// Interpolates `{{var}}` in `equals`, `one_of`, `contains`, `not_contains`,
/// and `occurrences.needle`, then re-validates every condition's operator so
/// empty interpolated needles fail immediately (as `Inconclusive`).
pub fn interpolate_conditions(
    conditions: &[Condition],
    vars: &BTreeMap<String, String>,
) -> Result<Vec<Condition>> {
    let mut mapped = map_condition_strings(conditions, &mut |s| interpolate(s, vars))?;
    for c in &mut mapped {
        let item = c.includes.as_mut().map(|i| &mut i.item);
        for value in c.same.iter_mut().flatten().chain(item) {
            *value = interpolate_json(value, vars)?;
        }
        c.operator()?;
    }
    Ok(mapped)
}

/// `value` with each string, except the keys, replaced by what `f` gives for it.
pub(crate) fn map_strings(
    value: &Value,
    f: &mut dyn FnMut(&str) -> Result<String>,
) -> Result<Value> {
    map_values(value, &mut |s| f(s).map(Value::String))
}

fn map_values(value: &Value, f: &mut dyn FnMut(&str) -> Result<Value>) -> Result<Value> {
    Ok(match value {
        Value::String(s) => f(s)?,
        Value::Array(items) => Value::Array(
            items
                .iter()
                .map(|v| map_values(v, f))
                .collect::<Result<_>>()?,
        ),
        Value::Object(map) => Value::Object(
            map.iter()
                .map(|(k, v)| Ok((k.clone(), map_values(v, f)?)))
                .collect::<Result<_>>()?,
        ),
        other => other.clone(),
    })
}

/// [`map_strings`] for what the conditions compare with. The operator of each is looked at again.
pub(crate) fn map_condition_strings(
    conditions: &[Condition],
    f: &mut dyn FnMut(&str) -> Result<String>,
) -> Result<Vec<Condition>> {
    let mut mapped = conditions.to_vec();
    for c in &mut mapped {
        for value in c.equals.iter_mut().chain(c.one_of.iter_mut().flatten()) {
            *value = map_strings(value, f)?;
        }
        let needle = c.occurrences.as_mut().map(|o| &mut o.needle);
        let texts = [c.contains.as_mut(), c.not_contains.as_mut(), needle];
        for text in texts.into_iter().flatten() {
            *text = f(text)?;
        }
        c.operator()?;
    }
    Ok(mapped)
}

/// Extracts variables specified in `saves` from `value`, inserting them into
/// `vars`. Returns all extracted values and the subset sourced from
/// secret-named paths or stored under secret-named variable names.
pub fn extract_saves(
    value: &Value,
    saves: &BTreeMap<String, SaveSpec>,
    vars: &mut BTreeMap<String, String>,
) -> Result<ExtractedSaves> {
    let mut extracted = ExtractedSaves::default();
    for (name, spec) in saves {
        let path = match spec {
            SaveSpec::Path(p) => p.as_str(),
            SaveSpec::Extract(e) => e.path.as_str(),
            SaveSpec::Integrity(_) => {
                bail!("save '{name}': integrity can only be computed from raw HTTP response bytes");
            }
            SaveSpec::Whole(w) => {
                // A `null` is a value here, and a field that is not there is not.
                let Some(found) = lookup(value, &w.whole) else {
                    bail!("nothing found at '{}'", label(&w.whole));
                };
                let secret = is_secret_field(name) || w.whole.split('.').any(is_secret_field);
                let kept = match found {
                    Value::String(s) if w.piece.is_some() => {
                        let re = Regex::new(w.piece.as_deref().unwrap_or_default())?;
                        match re.captures(s).and_then(|caps| caps.get(1)) {
                            Some(m) if !m.as_str().is_empty() => m.as_str().to_string(),
                            _ => bail!("the pattern finds nothing at '{}'", label(&w.whole)),
                        }
                    }
                    _ if w.piece.is_some() => bail!("'{}' is not a text", label(&w.whole)),
                    Value::Null if w.as_text => bail!("'{}' is null", label(&w.whole)),
                    Value::String(s) if w.as_text => s.clone(),
                    found => found.to_string(),
                };
                leaves(found, secret, &mut extracted);
                if w.piece.is_some() {
                    if secret {
                        extracted.secrets.push(kept.clone());
                    }
                    extracted.all.push(kept.clone());
                }
                vars.insert(kept_as(name, spec), kept);
                continue;
            }
        };
        let raw = match lookup(value, path) {
            Some(Value::String(s)) => s.clone(),
            Some(Value::Null) | None => bail!("save '{name}': nothing found at '{path}'"),
            Some(other) => other.to_string(),
        };
        let val = match spec {
            SaveSpec::Path(_) => raw,
            SaveSpec::Extract(e) => {
                let re = Regex::new(&e.regex)?;
                if re.captures_len() != 2 {
                    bail!("save '{name}': regex must contain exactly one capture group");
                }
                match re.captures(&raw).and_then(|caps| caps.get(1)) {
                    Some(m) if !m.as_str().is_empty() => m.as_str().to_string(),
                    _ => bail!("save '{name}': regex did not match non-empty group at '{path}'"),
                }
            }
            SaveSpec::Integrity(_) | SaveSpec::Whole(_) => unreachable!(),
        };
        if is_secret_field(name) || path.split('.').any(is_secret_field) {
            extracted.secrets.push(val.clone());
        }
        extracted.all.push(val.clone());
        vars.insert(name.clone(), val);
    }
    Ok(extracted)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::redact::{mask_text, text as redact_exit};
    use crate::spec::{ExtractSave, Occurrences};
    use serde_json::json;

    fn eval(value: &Value, conditions: &[Condition]) -> Result<Option<String>> {
        Ok(check_with(value, conditions, false)?.map(|d| redact_exit(&d, &[])))
    }

    fn describe_out(c: &Condition) -> String {
        redact_exit(&describe(c), &[])
    }

    fn eq_cond(path: &str, equals: Value) -> Condition {
        Condition {
            path: path.into(),
            equals: Some(equals),
            ..Default::default()
        }
    }

    #[test]
    fn lookup_object_keys_array_indices_and_root() {
        let v = json!({"a": [{"b": 3}]});
        assert_eq!(lookup(&v, "a.0.b"), Some(&json!(3)));
        assert_eq!(lookup(&v, "a.1.b"), None);
        assert_eq!(lookup(&v, "a.not_an_index.b"), None);
        assert_eq!(lookup(&v, ""), Some(&v));
    }

    #[test]
    fn one_of_contains_and_not_contains() {
        let v = json!({"status": "DECLINED", "message": "CPF 22233344405 invalid", "n": 3});
        let parse = |yaml: &str| -> Condition { serde_yaml::from_str(yaml).unwrap() };
        let run = |yaml: &str| eval(&v, &[parse(yaml)]).unwrap();

        assert_eq!(run("{path: status, one_of: [APPROVED, DECLINED]}"), None);
        assert_eq!(
            run("{path: status, one_of: [APPROVED]}").unwrap(),
            "status: expected one of [\"APPROVED\"], got \"DECLINED\""
        );
        assert_eq!(run("{path: n, one_of: [1, 3]}"), None);
        assert_eq!(run("{path: message, contains: \"invalid\"}"), None);
        assert!(run("{path: message, not_contains: \"22233344405\"}").is_some());
        assert_eq!(run("{path: message, not_contains: \"99999\"}"), None);

        // Empty path matches against the whole JSON payload as text.
        let d = run("{path: \"\", not_contains: \"22233344405\"}").unwrap();
        assert!(
            d.starts_with("(whole value): expected not to contain"),
            "{d}"
        );
        let whole: Condition = serde_yaml::from_str("{path: \"\", contains: x}").unwrap();
        assert_eq!(describe_out(&whole), "(whole value) contains \"x\"");

        // Missing path fails all operators, including not_contains.
        assert!(
            run("{path: x, not_contains: \"a\"}")
                .unwrap()
                .contains("(missing)")
        );
        assert!(run("{path: x, one_of: [1]}").is_some());
    }

    #[test]
    fn condition_rejects_multiple_operators_empty_needle_or_empty_one_of() {
        let c: Condition = serde_yaml::from_str("{path: a, equals: 1, contains: x}").unwrap();
        assert!(c.operator().is_err());
        let c: Condition = serde_yaml::from_str("{path: a, contains: \"\"}").unwrap();
        assert!(c.operator().is_err());
        let c: Condition = serde_yaml::from_str("{path: a, one_of: []}").unwrap();
        assert!(c.operator().is_err());
    }

    #[test]
    fn check_reports_first_mismatch() {
        let v = json!({"n": 2});
        assert_eq!(eval(&v, &[eq_cond("n", json!(2))]).unwrap(), None);
        assert_eq!(
            eval(&v, &[eq_cond("n", json!(1))]).unwrap().unwrap(),
            "n: expected 1, got 2"
        );
        assert_eq!(
            eval(&v, &[eq_cond("x", json!(1))]).unwrap().unwrap(),
            "x: expected 1, got (missing)"
        );
    }

    #[test]
    fn interpolate_substitutes_vars_and_rejects_missing_or_malformed() {
        let vars = BTreeMap::from([("id".to_string(), "abc".to_string())]);
        assert_eq!(interpolate("/charge/{{id}}", &vars).unwrap(), "/charge/abc");
        assert!(interpolate("/charge/{{other}}", &vars).is_err());

        for bad in ["/a/{{ id }}", "/a/{{bad-name}}", "/a/{{", "{{id}} and {{"] {
            assert!(interpolate(bad, &vars).is_err(), "'{bad}' should fail");
        }
        assert_eq!(
            interpolate("{{id}}/{\"a\":{\"b\":1}}", &vars).unwrap(),
            "abc/{\"a\":{\"b\":1}}"
        );
        assert!(interpolate_json(&json!({"k": ["{{ id }}"]}), &vars).is_err());
        assert!(is_valid_var_name("provider_1"));
        assert!(!is_valid_var_name("bad-name"));
        assert!(!is_valid_var_name(" leading"));
        assert_eq!(strip_vars("prefix:{{id}}:{{other}}"), "prefix:v:v");
    }

    #[test]
    fn secret_field_hides_values_and_contains_snippets() {
        let v = json!({"apiKey": "abc", "name": "abc"});
        let contains = |path: &str, s: &str| Condition {
            path: path.into(),
            contains: Some(s.into()),
            ..Default::default()
        };
        let not_contains = |path: &str, s: &str| Condition {
            path: path.into(),
            not_contains: Some(s.into()),
            ..Default::default()
        };
        let d = eval(&v, &[contains("apiKey", "secret5")]).unwrap().unwrap();
        assert!(!d.contains("secret5") && d.contains("<redacted>"), "{d}");
        let d = eval(&v, &[not_contains("apiKey", "abc")]).unwrap().unwrap();
        assert!(!d.contains("abc") && d.contains("<redacted>"), "{d}");
        assert!(!describe_out(&contains("apiKey", "secret5")).contains("secret5"));

        // Non-secret fields still display snippets.
        let d = eval(&v, &[contains("name", "xyz")]).unwrap().unwrap();
        assert!(d.contains("xyz"), "{d}");
    }

    #[test]
    fn mismatch_redacts_nested_and_ancestor_secret_segments() {
        let v = json!({"accessToken": "secret1", "account": {"password": "secret2", "id": 1}});
        let d = eval(&v, &[eq_cond("accessToken", json!("x"))])
            .unwrap()
            .unwrap();
        assert!(!d.contains("secret1"), "{d}");
        let d = eval(&v, &[eq_cond("account", json!({}))]).unwrap().unwrap();
        assert!(!d.contains("secret2") && d.contains("\"id\":1"), "{d}");

        let v = json!({"credentials": ["secret3"], "apiKey": {"value": "secret4"}});
        let d = eval(&v, &[eq_cond("credentials.0", json!("x"))])
            .unwrap()
            .unwrap();
        assert!(!d.contains("secret3"), "{d}");
        let d = eval(&v, &[eq_cond("apiKey.value", json!("x"))])
            .unwrap()
            .unwrap();
        assert!(!d.contains("secret4"), "{d}");
    }

    #[test]
    fn interpolate_conditions_revalidates_empty_interpolated_needles() {
        let vars = BTreeMap::from([("id".to_string(), "abc".to_string())]);
        let conds: Vec<Condition> = serde_yaml::from_str(
            "[{path: a, equals: \"{{id}}\"}, {path: b, one_of: [x, \"p-{{id}}\"]}, {path: c, contains: \"{{id}}\"}, {path: d, not_contains: \"{{id}}!\"}]",
        )
        .unwrap();
        let v = json!({"a": "abc", "b": "p-abc", "c": "xabcx", "d": "abc"});
        assert!(eval(&v, &conds).unwrap().is_some());
        let replaced = interpolate_conditions(&conds, &vars).unwrap();
        assert_eq!(eval(&v, &replaced).unwrap(), None);

        let missing: Vec<Condition> =
            serde_yaml::from_str("[{path: a, one_of: [\"{{other}}\"]}]").unwrap();
        assert!(interpolate_conditions(&missing, &vars).is_err());

        let empty_vars = BTreeMap::from([("v".to_string(), String::new())]);
        for yaml in [
            "[{path: a, contains: \"{{v}}\"}]",
            "[{path: a, not_contains: \"{{v}}\"}]",
            "[{path: a, occurrences: {needle: \"{{v}}\", count: 1}}]",
        ] {
            let c: Vec<Condition> = serde_yaml::from_str(yaml).unwrap();
            assert!(interpolate_conditions(&c, &empty_vars).is_err(), "{yaml}");
        }
    }

    #[test]
    fn exists_checks_presence_including_null() {
        let v = json!({"a": null, "b": 1});
        let parse = |yaml: &str| -> Condition { serde_yaml::from_str(yaml).unwrap() };
        assert_eq!(eval(&v, &[parse("{path: a, exists: true}")]).unwrap(), None);
        assert_eq!(
            eval(&v, &[parse("{path: x, exists: false}")]).unwrap(),
            None
        );
        assert!(
            eval(&v, &[parse("{path: b, exists: false}")])
                .unwrap()
                .unwrap()
                .contains("expected not to exist")
        );
        assert!(
            parse("{path: b, exists: true, equals: 1}")
                .operator()
                .is_err()
        );
        assert_eq!(describe_out(&parse("{path: b, exists: true}")), "b exists");
    }

    #[test]
    fn equals_null_matches_present_null_and_rejects_missing() {
        let c: Condition = serde_yaml::from_str("{path: a, equals: null}").unwrap();
        assert_eq!(c.operator().unwrap(), Operator::Equals(&Value::Null));
        assert_eq!(
            eval(&json!({"a": null}), std::slice::from_ref(&c)).unwrap(),
            None
        );
        assert_eq!(
            eval(&json!({"a": 1}), std::slice::from_ref(&c))
                .unwrap()
                .unwrap(),
            "a: expected null, got 1"
        );
        assert_eq!(
            eval(&json!({}), std::slice::from_ref(&c)).unwrap().unwrap(),
            "a: expected null, got (missing)"
        );
        assert_eq!(describe_out(&c), "a = null");

        let bare: Condition = serde_yaml::from_str("{path: a}").unwrap();
        assert!(bare.operator().is_err());

        let replaced = interpolate_conditions(&[c], &BTreeMap::new()).unwrap();
        assert_eq!(replaced[0].equals, Some(Value::Null));
    }

    #[test]
    fn length_checks_arrays_and_unicode_strings_and_reports_only_length() {
        let v = json!({"rows": [1, 2, 3, 4, 5, 6, 7], "name": "ação", "n": 7});
        let parse = |yaml: &str| -> Condition { serde_yaml::from_str(yaml).unwrap() };
        assert_eq!(eval(&v, &[parse("{path: rows, length: 7}")]).unwrap(), None);
        assert_eq!(eval(&v, &[parse("{path: name, length: 4}")]).unwrap(), None);
        assert_eq!(
            eval(&v, &[parse("{path: rows, length: 6}")])
                .unwrap()
                .unwrap(),
            "rows: expected length 6, got 7"
        );
        assert!(
            eval(&v, &[parse("{path: n, length: 7}")])
                .unwrap()
                .unwrap()
                .contains("neither array nor string")
        );
        assert!(
            eval(&v, &[parse("{path: x, length: 0}")])
                .unwrap()
                .unwrap()
                .contains("(missing)")
        );
        assert_eq!(
            describe_out(&parse("{path: rows, length: 7}")),
            "rows has length 7"
        );
    }

    #[test]
    fn mismatch_truncates_large_values_and_masks_secret_at_boundary() {
        let huge = Value::String("x".repeat(1 << 20));
        let d = eval(&huge, &[eq_cond("", json!("expected"))])
            .unwrap()
            .unwrap();
        assert!(d.chars().count() < 2 * MAX_SHOWN + 100);
        assert!(d.ends_with('…'));

        let secret = "SECRET-AT-BOUNDARY-123".to_string();
        let payload = format!("{}{secret}", "a".repeat(MAX_SHOWN - 5));
        let raw_msg = check_with(&json!(payload), &[eq_cond("", json!("b"))], false)
            .unwrap()
            .unwrap();
        let out = redact_exit(&raw_msg, std::slice::from_ref(&secret));
        assert!(!out.contains("SECRE"), "{out}");

        // Escaped forms (quotes, backslash, newline) are masked in descriptions too.
        for s in ["ab\"cd-1", "ab\\cd-2", "ab\ncd-3"] {
            let d = eval(&json!({"x": s}), &[eq_cond("x", json!("y"))])
                .unwrap()
                .unwrap();
            let c = Condition {
                path: "x".into(),
                contains: Some(s.into()),
                ..Default::default()
            };
            let masked = mask_text(&format!("{d} {}", describe_out(&c)), &[s.into()]);
            assert!(!masked.contains("ab"), "{s:?}: {masked}");
        }
    }

    #[test]
    fn occurrences_counts_non_overlapping_matches() {
        let occ = |needle: &str, count: usize| Condition {
            path: String::new(),
            occurrences: Some(Occurrences {
                needle: needle.into(),
                count,
            }),
            ..Default::default()
        };
        let body = json!({"dups": [{"r": "DUPLICATE"}, {"r": "DUPLICATE"}], "created": []});
        assert_eq!(eval(&body, &[occ("DUPLICATE", 2)]).unwrap(), None);
        assert_eq!(
            eval(&body, &[occ("DUPLICATE", 1)]).unwrap().unwrap(),
            "(whole value): expected \"DUPLICATE\" 1 times, got 2 times"
        );
        assert_eq!(eval(&json!("aaaa"), &[occ("aa", 2)]).unwrap(), None);
        assert_eq!(
            eval(&json!({"x": 1}), &[occ("DUPLICATE", 0)]).unwrap(),
            None
        );

        let missing = Condition {
            path: "missing".into(),
            ..occ("x", 0)
        };
        assert!(
            eval(&json!({}), &[missing])
                .unwrap()
                .unwrap()
                .ends_with("got (missing)")
        );
        assert_eq!(
            describe_out(&occ("DUPLICATE", 2)),
            "(whole value) has \"DUPLICATE\" 2 times"
        );
    }

    #[test]
    fn extract_saves_handles_paths_regex_and_secret_detection() {
        let v = json!({
            "id": "tx-42",
            "data": {
                "manualCode": "MANUAL-999",
                "qrCode": "QR-888",
                "clientSecret": "CS-777",
                "link": "http://app/invite#tok-secret-123"
            }
        });
        let saves = BTreeMap::from([
            ("tx_id".to_string(), SaveSpec::Path("id".into())),
            (
                "manual".to_string(),
                SaveSpec::Path("data.manualCode".into()),
            ),
            ("qr".to_string(), SaveSpec::Path("data.qrCode".into())),
            ("cs".to_string(), SaveSpec::Path("data.clientSecret".into())),
            (
                "invite_token".to_string(),
                SaveSpec::Extract(ExtractSave {
                    path: "data.link".into(),
                    regex: "#(.+)$".into(),
                }),
            ),
        ]);
        let mut vars = BTreeMap::new();
        let extracted = extract_saves(&v, &saves, &mut vars).unwrap();
        assert_eq!(vars["tx_id"], "tx-42");
        assert_eq!(vars["manual"], "MANUAL-999");
        assert_eq!(vars["qr"], "QR-888");
        assert_eq!(vars["cs"], "CS-777");
        assert_eq!(vars["invite_token"], "tok-secret-123");
        assert_eq!(extracted.all.len(), 5);
        assert!(extracted.secrets.contains(&"MANUAL-999".to_string()));
        assert!(extracted.secrets.contains(&"QR-888".to_string()));
        assert!(extracted.secrets.contains(&"CS-777".to_string()));
        assert!(extracted.secrets.contains(&"tok-secret-123".to_string()));
        assert!(!extracted.secrets.contains(&"tx-42".to_string()));

        // Non-matching regex and missing/null paths fail.
        let bad_regex = BTreeMap::from([(
            "x".to_string(),
            SaveSpec::Extract(ExtractSave {
                path: "data.link".into(),
                regex: "nope-(.+)".into(),
            }),
        )]);
        assert!(extract_saves(&v, &bad_regex, &mut vars).is_err());

        let missing = BTreeMap::from([("x".to_string(), SaveSpec::Path("nope".into()))]);
        assert!(extract_saves(&v, &missing, &mut vars).is_err());

        let integrity = BTreeMap::from([(
            "h".to_string(),
            SaveSpec::Integrity(crate::spec::IntegritySave {
                integrity: crate::spec::SriAlgorithm::Sha256,
            }),
        )]);
        assert!(extract_saves(&v, &integrity, &mut vars).is_err());
    }

    #[test]
    fn opaque_mode_hides_strings_and_shows_only_primitives() {
        let v = json!({"exists": true, "ttl_ms": -1, "value": "482913"});
        let conds = vec![eq_cond("value", json!("000000"))];
        let msg = check_with(&v, &conds, true).unwrap().unwrap();
        assert!(
            !msg.contains("482913") && msg.contains("<redacted>"),
            "{msg}"
        );

        let ok_conds = [
            eq_cond("exists", json!(true)),
            eq_cond("value", json!("482913")),
        ];
        assert_eq!(describe_with(&ok_conds[0], true), "exists = true");
        assert_eq!(describe_with(&ok_conds[1], true), "value = <redacted>");
    }

    #[test]
    fn numeric_comparison_operators_gt_gte_lt_lte() {
        let v = json!({ "passed": 5, "failed": 0, "ratio": 0.75, "neg": -3, "text": "5" });
        let parse = |yaml: &str| -> Condition { serde_yaml::from_str(yaml).unwrap() };
        let run = |yaml: &str| eval(&v, &[parse(yaml)]).unwrap();

        assert_eq!(run("{path: passed, gte: 5}"), None);
        assert_eq!(run("{path: passed, gte: 1}"), None);
        assert_eq!(
            run("{path: passed, gte: 6}").unwrap(),
            "passed: expected >= 6, got 5"
        );

        assert_eq!(run("{path: passed, gt: 4}"), None);
        assert_eq!(
            run("{path: passed, gt: 5}").unwrap(),
            "passed: expected > 5, got 5"
        );

        assert_eq!(run("{path: failed, lte: 0}"), None);
        assert_eq!(
            run("{path: passed, lte: 4}").unwrap(),
            "passed: expected <= 4, got 5"
        );

        assert_eq!(run("{path: neg, lt: 0}"), None);
        assert_eq!(
            run("{path: neg, lt: -3}").unwrap(),
            "neg: expected < -3, got -3"
        );

        // Floats and non-numbers / missing paths
        assert_eq!(run("{path: ratio, gt: 0.5}"), None);
        assert_eq!(run("{path: ratio, lte: 0.75}"), None);
        assert_eq!(
            run("{path: text, gte: 1}").unwrap(),
            "text: expected >= 1, got \"5\""
        );
        assert_eq!(
            run("{path: missing, gte: 0}").unwrap(),
            "missing: expected >= 0, got (missing)"
        );

        // Combining operators is rejected
        assert!(parse("{path: passed, gte: 1, lte: 10}").operator().is_err());

        // Descriptions & interpolation preservation
        let c = parse("{path: passed, gte: 1}");
        assert_eq!(describe_out(&c), "passed >= 1");
        let replaced = interpolate_conditions(&[c], &BTreeMap::new()).unwrap();
        assert_eq!(replaced[0].gte, Some(serde_json::Number::from(1)));
    }

    /// What a YAML saves is a text, whatever it was, and this stays so.
    #[test]
    fn a_save_of_a_yaml_is_a_text() {
        let answer = json!({
            "n": 10, "f": 10.0, "yes": true, "nil": null, "zeros": "007", "big": 9007199254740993_i64
        });
        let save = |name: &str| BTreeMap::from([("v".to_string(), SaveSpec::Path(name.into()))]);
        for (field, text) in [
            ("n", "10"),
            ("f", "10.0"),
            ("yes", "true"),
            ("zeros", "007"),
            ("big", "9007199254740993"),
        ] {
            let mut vars = BTreeMap::new();
            extract_saves(&answer, &save(field), &mut vars).unwrap();
            assert_eq!(vars, BTreeMap::from([("v".to_string(), text.to_string())]));
            let conds = interpolate_conditions(&[eq_cond(field, json!("{{v}}"))], &vars).unwrap();
            assert_eq!(conds[0].equals, Some(json!(text)), "{field}");
            // So a saved number is not equal to the number it came from.
            let equal = eval(&answer, &conds).unwrap().is_none();
            assert_eq!(equal, field == "zeros", "{field}");
            let sent = interpolate_json(&json!({ "x": "{{v}}" }), &vars).unwrap();
            assert_eq!(sent, json!({ "x": text }));
        }
        assert!(extract_saves(&answer, &save("nil"), &mut BTreeMap::new()).is_err());
        assert!(extract_saves(&answer, &save("none"), &mut BTreeMap::new()).is_err());
        let same = |a: Value, b: Value| eval(&json!({ "x": a }), &[eq_cond("x", b)]).unwrap();
        assert!(same(json!(10), json!(10.0)).is_some());
        assert!(interpolate("{{=v}}", &BTreeMap::new()).is_err());
    }

    /// A `contains` of a YAML looks at the JSON of a list or of an object, and this stays so.
    #[test]
    fn a_contains_of_a_yaml_looks_at_the_text_of_the_json() {
        let answer = json!({ "tags": ["pencil"], "unpaid": true, "quoted": "a\"b" });
        let looks = |yaml: &str| {
            let cond: Condition = serde_yaml::from_str(yaml).unwrap();
            eval(&answer, &[cond]).unwrap().is_none()
        };
        assert!(looks("{ path: tags, contains: pen }"));
        assert!(looks("{ path: '', contains: paid }"));
        assert!(looks("{ path: '', not_contains: 'a\"b' }"));
        assert!(looks(
            "{ path: tags, occurrences: { needle: pen, count: 1 } }"
        ));
        assert!(looks("{ path: unpaid, contains: 'true' }"));
    }

    fn whole(path: &str) -> BTreeMap<String, SaveSpec> {
        let whole = crate::spec::WholeSave {
            whole: path.into(),
            as_text: false,
            piece: None,
        };
        BTreeMap::from([("v".to_string(), SaveSpec::Whole(whole))])
    }

    #[test]
    fn a_whole_value_keeps_its_type() {
        let answer = json!({
            "n": 10, "f": 10.0, "yes": true, "nil": null, "zeros": "007",
            "big": 9007199254740993_i64, "deep": { "a": [1, "{{v}}"] }
        });
        for field in ["n", "f", "yes", "nil", "zeros", "big", "deep"] {
            let mut vars = BTreeMap::new();
            extract_saves(&answer, &whole(field), &mut vars).unwrap();
            let asked = vec![json!(whole_placeholder("v"))];
            let cond = Condition {
                path: field.into(),
                same: Some(asked.clone()),
                ..Default::default()
            };
            let conds = interpolate_conditions(&[cond], &vars).unwrap();
            assert_eq!(eval(&answer, &conds).unwrap(), None, "{field}");
            assert_eq!(conds[0].same, Some(vec![answer[field].clone()]));
            // A `{{v}}` does not see it.
            assert!(interpolate("{{v}}", &vars).is_err());
        }
        let missing = extract_saves(&answer, &whole("none"), &mut BTreeMap::new());
        assert!(missing.unwrap_err().to_string().contains("nothing found"));
    }

    #[test]
    fn undefined_needs_the_place_where_it_would_be() {
        let cond = |path: &str| Condition {
            path: path.into(),
            undefined: Some(true),
            ..Default::default()
        };
        let is = |v: Value, path: &str| eval(&v, &[cond(path)]).unwrap().is_none();
        assert!(is(json!({ "a": {} }), "a.b") && is(json!({}), "b"));
        assert!(!is(json!({ "a": null }), "a.b") && !is(json!({}), "a.b"));
        assert!(is(json!([1]), "1") && !is(json!({ "a": [1] }), "a.length"));
        assert!(!is(json!({ "a": "hi" }), "a.0") && !is(json!({ "a": 42 }), "a.b"));
        assert!(!is(json!(null), "b") && !is(json!({ "b": null }), "b"));
    }

    #[test]
    fn the_same_is_as_in_typescript() {
        let is = |a: Value, b: Value| {
            let cond = Condition {
                same: Some(vec![b]),
                ..Default::default()
            };
            eval(&a, &[cond]).unwrap().is_none()
        };
        assert!(is(json!({ "a": [10.0] }), json!({ "a": [10] })));
        assert!(!is(
            json!(9007199254740993_i64),
            json!(9007199254740992_i64)
        ));
        assert!(is(json!(u64::MAX), json!(u64::MAX)));
        assert!(!is(json!(9007199254740993_i64), json!(9007199254740992.0)));
        // Past 64 bits JSON is read with a loss, so nothing tells these two apart.
        let huge = |t: &str| serde_json::from_str::<Value>(t).unwrap();
        assert!(!is(
            huge("18446744073709551617"),
            huge("18446744073709551618")
        ));
        let deep = |n: i64| json!({ "a": [{ "id": n }] });
        assert!(!is(deep(9007199254740993), deep(9007199254740992)));
        assert!(!is(json!("10"), json!(10)));
        assert!(!is(json!(null), json!(false)));
        assert!(!is(json!({ "a": 1, "b": 2 }), json!({ "a": 1 })));
        assert!(!is(json!([1]), json!([1, 2])));
    }

    #[test]
    fn the_secrets_inside_a_whole_value_are_told_without_quotes() {
        let answer = json!({ "id": 7, "session": { "token": "a\"b", "user": "ana" } });
        let of = |path: &str| {
            let got = extract_saves(&answer, &whole(path), &mut BTreeMap::new()).unwrap();
            (got.secrets, got.all)
        };
        let token = || "a\"b".to_string();
        assert_eq!(
            of(""),
            (vec![token()], vec!["7".into(), token(), "ana".into()])
        );
        assert_eq!(of("session.token"), (vec![token()], vec![token()]));
        assert_eq!(of("session.user").0, Vec::<String>::new());
    }

    #[test]
    fn a_yaml_cannot_say_what_only_a_test_does() {
        assert!(serde_yaml::from_str::<SaveSpec>("{ whole: id }").is_err());
        assert!(serde_yaml::from_str::<Condition>("{ path: id, same: [1] }").is_err());
    }
}
