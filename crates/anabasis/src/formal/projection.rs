use std::collections::BTreeMap;

use anyhow::{Context, Result, anyhow, bail};
use everystate::conform::REST_KEY;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Number, Value};

use crate::json_match;
use crate::spec::{
    Actor, BurstAction, ObserveDefaults, ObserveSpec, is_projection_descriptor, takes_a_value,
};

// -----------------------------------------------------------------------------
// State projection engine (Section 5.2 of docs/contract.md)
// -----------------------------------------------------------------------------

/// Observed runtime inputs fed into [`project_observation`].
#[derive(Debug, Clone)]
pub struct ProjectionContext<'a> {
    /// Current step's structured output (HTTP JSON body, SQL row array, Redis object, etc.).
    pub step_output: Option<&'a Value>,
    /// Results of all read-only probes executed for this observation (`probe.<name>`).
    pub probe_outputs: &'a BTreeMap<String, Value>,
    /// Saved reproduction variables (`var.<name>` and `{{var}}` interpolation).
    pub vars: &'a BTreeMap<String, String>,
    /// 1-based step index in the reproduction spec (`None` for `formal.initial`).
    pub step_index: Option<usize>,
    /// Step name in the reproduction spec (`None` or `"initial"` for `formal.initial`).
    pub step_name: Option<&'a str>,
}

/// One action of a projected `observe.burst`, with what the answer to its request says.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ObservedBurstAction {
    pub action: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub params: Option<Value>,
    /// Whether the action took effect, going by the answer. `None` when the answer does not tell.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub happened: Option<bool>,
    /// As `observe.burst[].refused_when_disabled`.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub when_disabled: bool,
    /// 1-based request of the step, and the status it was answered with.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub answer: Option<(usize, u16)>,
}

/// A state of the model, variable by variable.
type State = BTreeMap<String, Value>;

impl ObservedBurstAction {
    /// The action with its parameters, such as `Refund(t1)`.
    pub(crate) fn label(&self) -> String {
        action_label(&self.action, self.params.as_ref())
    }
}

/// An action with its parameters, such as `Refund(t1)`.
pub(super) fn action_label(action: &str, params: Option<&Value>) -> String {
    let text = |v: &Value| match v {
        Value::String(s) => s.clone(),
        other => other.to_string(),
    };
    let params: Vec<String> = match params {
        Some(Value::Array(items)) => items.iter().map(text).collect(),
        Some(Value::Object(map)) => {
            let named = map.iter().map(|(k, v)| format!("{k}: {}", text(v)));
            named.collect()
        }
        _ => return action.to_string(),
    };
    format!("{action}({})", params.join(", "))
}

/// One projected formal observation ready to feed into `everystate::conform`
/// and linked back to the concrete reproduction step for dual-track replay.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ProjectedObservation {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub action: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub params: Option<Value>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    /// As `observe.burst`: `None` for a request that is no action of the model.
    pub burst: Vec<Option<ObservedBurstAction>>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub state: BTreeMap<String, Value>,
    /// 1-based concrete step index (`None` for `formal.initial`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub step_index: Option<usize>,
    /// Concrete step name (`None` for `formal.initial`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub step_name: Option<String>,
    /// Who acts in the step for `action`, or for each entry of `burst`. The service, when empty.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub actors: Vec<Actor>,
    /// The part of `state` that was read, from a probe, an answer or a variable. All of it, when
    /// `None`. The rest is written in the spec.
    #[serde(skip)]
    pub read: Option<BTreeMap<String, Value>>,
}

impl ProjectedObservation {
    /// Who made the entry `entry` of the burst happen, or the action, and whether the answer says
    /// that it did. Naming an action without an entry says so.
    pub(super) fn credit(&self, entry: usize) -> (Actor, bool) {
        let actor = self.actors.get(entry).copied().unwrap_or(Actor::Service);
        let entry = self.burst.get(entry).and_then(Option::as_ref);
        (actor, entry.is_none_or(|e| e.happened == Some(true)))
    }

    /// The actions that something that only reads says that happened: the entry of each in the
    /// burst (0 for `action`), its name and its parameters.
    pub(super) fn named_by_reads(&self) -> Vec<(usize, &str, Option<&Value>)> {
        let own = self
            .action
            .iter()
            .map(|a| (0, a.as_str(), self.params.as_ref()));
        let burst = self.burst.iter().enumerate().filter_map(|(i, entry)| {
            let entry = entry.as_ref().filter(|e| e.happened == Some(true))?;
            Some((i, entry.action.as_str(), entry.params.as_ref()))
        });
        let by_read = |(i, ..): &(usize, &str, Option<&Value>)| self.credit(*i).0 == Actor::Reader;
        own.chain(burst).filter(by_read).collect()
    }

    /// This observation, if its entry `entry` did not say that anything happened.
    pub(super) fn without(&self, entry: usize) -> Self {
        let mut burst = self.burst.clone();
        match burst.get_mut(entry) {
            Some(entry) => *entry = None,
            None => burst = vec![None],
        }
        Self {
            action: None,
            params: None,
            burst,
            ..self.clone()
        }
    }

    /// This observation with only what was read: a constant of the spec shows nothing.
    pub(super) fn only_read(&self) -> Self {
        Self {
            state: self.read_state().clone(),
            ..self.clone()
        }
    }

    pub(super) fn read_state(&self) -> &State {
        self.read.as_ref().unwrap_or(&self.state)
    }

    /// Whether some value this observation reads was not there at `last`, the state of the
    /// observation before, and is what the action that led from `before` to `after` made it, still
    /// in `read`, the state observed.
    pub(super) fn shows(&self, last: &State, before: &State, after: &State, read: &State) -> bool {
        self.any_value([last, before, after, read], &|[
            last,
            before,
            after,
            read,
        ]| {
            before != after && read == after && last != after
        })
    }

    /// Whether the action that led from `before` to `after` changes values this observation reads,
    /// and all of them were read as they had been without it.
    pub(super) fn hides(&self, last: &State, before: &State, after: &State, read: &State) -> bool {
        let states = [last, before, after, read];
        self.any_value(states, &|[_, before, after, _]| before != after)
            && !self.any_value(states, &|[last, before, after, read]| {
                before != after && read != last && read != before
            })
    }

    fn any_value(&self, states: [&State; 4], test: &dyn Fn([Option<&Value>; 4]) -> bool) -> bool {
        let mut vars = self.read_state().iter();
        vars.any(|(var, seen)| any_leaf(seen, states.map(|s| s.get(var)), test))
    }

    /// Records in the burst what each answer says about its action.
    pub(crate) fn read_answers(&mut self, burst: &[Option<BurstAction>], statuses: &[u16]) {
        for (request, (observed, entry)) in self.burst.iter_mut().zip(burst).enumerate() {
            if let (Some(observed), Some(entry), Some(&status)) =
                (observed, entry, statuses.get(request))
            {
                observed.happened = entry.happened(status);
                observed.answer = Some((request + 1, status));
            }
        }
    }

    /// Builds the clean observation JSON object consumed by
    /// `everystate::conform::read_observations`.
    pub fn to_trace_value(&self) -> Value {
        let mut obj = Map::new();
        if let Some(action) = &self.action {
            obj.insert("action".to_string(), Value::String(action.clone()));
        }
        if let Some(params) = &self.params {
            obj.insert("params".to_string(), params.clone());
        }
        if !self.burst.is_empty() {
            let entries = self.burst.iter().map(|b| {
                let Some(b) = b else { return Value::Null };
                let mut entry = Map::new();
                entry.insert("action".to_string(), Value::String(b.action.clone()));
                if let Some(params) = &b.params {
                    entry.insert("params".to_string(), params.clone());
                }
                if let Some(happened) = b.happened {
                    entry.insert("happened".to_string(), Value::Bool(happened));
                }
                if b.when_disabled {
                    entry.insert("when_disabled".to_string(), Value::Bool(true));
                }
                // Not read by the checker: it tells the reader of `formal.json` why.
                if let Some((_, status)) = b.answer {
                    entry.insert("status".to_string(), status.into());
                }
                Value::Object(entry)
            });
            obj.insert("burst".to_string(), Value::Array(entries.collect()));
        }
        if !self.state.is_empty() || self.action.is_none() {
            let state_obj: Map<String, Value> = self
                .state
                .iter()
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect();
            obj.insert("state".to_string(), Value::Object(state_obj));
        }
        Value::Object(obj)
    }

    /// Serializes this observation to one single-line JSON string ready for
    /// `everystate::conform::read_observations`.
    pub fn to_jsonl_line(&self) -> Result<String> {
        serde_json::to_string(&self.to_trace_value())
            .context("failed to serialize projected observation to JSON")
    }
}

/// Applies `test` to the values at each place that `seen` constrains.
fn any_leaf(
    seen: &Value,
    values: [Option<&Value>; 4],
    test: &dyn Fn([Option<&Value>; 4]) -> bool,
) -> bool {
    let Value::Object(map) = seen else {
        return test(values);
    };
    if map.is_empty() {
        return test(values);
    }
    if !map.contains_key(REST_KEY) {
        // All of it was read, so a key that is not there was seen to be gone.
        let objects = values.iter().flatten().filter_map(|v| v.as_object());
        let mut gone = objects
            .flat_map(|object| object.keys())
            .filter(|key| !map.contains_key(*key));
        if gone.any(|key| test(values.map(|v| v.and_then(|v| v.get(key))))) {
            return true;
        }
    }
    let mut keys = map.iter().filter(|(key, _)| *key != REST_KEY);
    keys.any(|(key, seen)| {
        // A function over 1..n is an array, which an observation may address by its keys.
        let child = |value: &'_ Value| -> Option<usize> {
            value
                .is_array()
                .then(|| key.parse::<usize>().ok())??
                .checked_sub(1)
        };
        let at = values.map(|value| match value {
            Some(Value::Object(object)) => object.get(key),
            Some(array) => child(array).and_then(|i| array.get(i)),
            None => None,
        });
        any_leaf(seen, at, test)
    })
}

/// Serializes a sequence of projected observations into JSON Lines (`\n`-delimited).
pub fn serialize_trace_jsonl(observations: &[ProjectedObservation]) -> Result<String> {
    let mut lines = Vec::with_capacity(observations.len());
    for obs in observations {
        lines.push(obs.to_jsonl_line()?);
    }
    Ok(lines.join("\n"))
}

enum ProjectedField {
    Value(Value),
    Omit,
}

#[derive(Debug, Clone, Copy, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum ProjectionType {
    #[default]
    Raw,
    Int,
    Bool,
    String,
    Set,
    List,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct ProjectionDescriptor {
    from: String,
    #[serde(rename = "as", default)]
    as_type: ProjectionType,
    #[serde(default, deserialize_with = "deserialize_present_json")]
    default: Option<Value>,
    #[serde(default)]
    omit_if_null: bool,
    #[serde(default)]
    map: Option<BTreeMap<String, Value>>,
    #[serde(default)]
    divide_by: Option<i64>,
}

fn deserialize_present_json<'de, D>(deserializer: D) -> std::result::Result<Option<Value>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Value::deserialize(deserializer).map(Some)
}

/// Projects an [`ObserveSpec`] against concrete runtime outputs into a
/// [`ProjectedObservation`] ready for `everystate::conform`.
///
/// Callers with a [`FormalSpec::observe_defaults`] block should either resolve
/// `obs` first via [`ObserveSpec::resolve_with_defaults`] or call
/// [`project_observation_with_defaults`].
pub fn project_observation(
    obs: &ObserveSpec,
    ctx: &ProjectionContext<'_>,
) -> Result<ProjectedObservation> {
    let action = obs
        .action
        .as_deref()
        .map(|a| project_action(a, ctx))
        .transpose()?;
    let params = obs
        .params
        .as_ref()
        .map(|p| project_params(p, ctx))
        .transpose()?;
    let burst = obs
        .burst
        .iter()
        .map(|b| {
            let Some(b) = b else { return Ok(None) };
            Ok(Some(ObservedBurstAction {
                happened: None,
                when_disabled: b.refused_when_disabled,
                answer: None,
                action: project_action(&b.action, ctx)?,
                params: b
                    .params
                    .as_ref()
                    .map(|p| project_params(p, ctx))
                    .transpose()?,
            }))
        })
        .collect::<Result<Vec<_>>>()
        .context("observe.burst projection failed")?;

    let mut state = BTreeMap::new();
    let mut read = BTreeMap::new();
    for (var_name, expr) in &obs.state {
        match project_value(expr, ctx)
            .with_context(|| format!("observe.state.{var_name} projection failed"))?
        {
            ProjectedField::Value(v) => {
                if v.is_null() {
                    bail!(
                        "observe.state.{var_name} projected to null (everystate never matches null; use 'default' or 'omit_if_null: true')"
                    );
                }
                if let Some(part) = part_read(expr, &v, ctx)? {
                    read.insert(var_name.clone(), part);
                }
                state.insert(var_name.clone(), v);
            }
            ProjectedField::Omit => {}
        }
    }

    Ok(ProjectedObservation {
        action,
        params,
        burst,
        state,
        step_index: ctx.step_index,
        step_name: ctx.step_name.map(str::to_string),
        actors: Vec::new(),
        read: Some(read),
    })
}

/// What of `value`, the projection of `expr`, was read and not written in the spec.
fn part_read(expr: &Value, value: &Value, ctx: &ProjectionContext<'_>) -> Result<Option<Value>> {
    let (written, projected) = match (expr, value) {
        (Value::Object(written), Value::Object(projected)) => (written, projected),
        (Value::Array(written), Value::Array(projected)) => {
            // A sequence of which some places were read is addressed by them.
            let mut kept = Map::new();
            for (n, (inner, projected)) in written.iter().zip(projected).enumerate() {
                let part = part_read(inner, projected, ctx)?;
                kept.extend(part.map(|part| ((n + 1).to_string(), part)));
            }
            if kept.values().eq(projected) {
                return Ok((!projected.is_empty()).then(|| value.clone()));
            }
            kept.insert(REST_KEY.to_string(), 0.into());
            return Ok((kept.len() > 1).then_some(Value::Object(kept)));
        }
        _ => return Ok(takes_a_value(expr).then(|| value.clone())),
    };
    if is_projection_descriptor(written) {
        return Ok(Some(value.clone()));
    }
    let mut kept = Map::new();
    let mut whole = true;
    for (key, inner) in written.iter().filter(|(key, _)| *key != REST_KEY) {
        let name = json_match::interpolate(key, ctx.vars)?;
        let Some(projected) = projected.get(&name) else {
            continue;
        };
        let part = part_read(inner, projected, ctx)?;
        whole &= part.as_ref() == Some(projected);
        kept.extend(part.map(|part| (name, part)));
    }
    if kept.is_empty() {
        return Ok(None);
    }
    if !whole || projected.contains_key(REST_KEY) {
        kept.insert(REST_KEY.to_string(), 0.into());
    }
    Ok(Some(Value::Object(kept)))
}

fn project_action(action: &str, ctx: &ProjectionContext<'_>) -> Result<String> {
    json_match::interpolate(action, ctx.vars).context("observe.action interpolation failed")
}

fn project_params(params: &Value, ctx: &ProjectionContext<'_>) -> Result<Value> {
    match project_value(params, ctx).context("observe.params projection failed")? {
        ProjectedField::Value(v @ (Value::Array(_) | Value::Object(_))) => Ok(v),
        ProjectedField::Value(_) => {
            bail!("observe.params must project to a JSON array or object")
        }
        ProjectedField::Omit => bail!("observe.params cannot be omitted via omit_if_null"),
    }
}

/// Resolves `obs` against optional [`ObserveDefaults`] and projects the
/// resulting observation into a [`ProjectedObservation`].
pub fn project_observation_with_defaults(
    obs: &ObserveSpec,
    defaults: Option<&ObserveDefaults>,
    ctx: &ProjectionContext<'_>,
) -> Result<ProjectedObservation> {
    let resolved = obs.resolve_with_defaults(defaults);
    project_observation(&resolved, ctx)
}

fn project_value(expr: &Value, ctx: &ProjectionContext<'_>) -> Result<ProjectedField> {
    match expr {
        Value::Null => bail!(
            "null literal is not allowed in formal state projection (everystate never matches null)"
        ),
        Value::Bool(_) | Value::Number(_) => Ok(ProjectedField::Value(expr.clone())),
        Value::String(s) => Ok(ProjectedField::Value(Value::String(
            json_match::interpolate(s, ctx.vars)?,
        ))),
        Value::Array(items) => {
            let mut out = Vec::with_capacity(items.len());
            for (idx, item) in items.iter().enumerate() {
                match project_value(item, ctx).with_context(|| format!("array element [{idx}]"))? {
                    ProjectedField::Value(v) => out.push(v),
                    ProjectedField::Omit => {
                        bail!("array element [{idx}] cannot be omitted via omit_if_null");
                    }
                }
            }
            Ok(ProjectedField::Value(Value::Array(out)))
        }
        Value::Object(map) => {
            if is_projection_descriptor(map) {
                let desc: ProjectionDescriptor = serde_json::from_value(Value::Object(map.clone()))
                    .context("invalid projection descriptor")?;
                return evaluate_descriptor(&desc, ctx);
            }

            let mut out = Map::new();
            for (k, v) in map {
                if k == REST_KEY {
                    out.insert(REST_KEY.to_string(), v.clone());
                    continue;
                }
                let key = json_match::interpolate(k, ctx.vars)
                    .with_context(|| format!("object key '{k}'"))?;
                match project_value(v, ctx).with_context(|| format!("field '{key}'"))? {
                    ProjectedField::Value(pv) => {
                        out.insert(key, pv);
                    }
                    ProjectedField::Omit => {}
                }
            }
            Ok(ProjectedField::Value(Value::Object(out)))
        }
    }
}

fn evaluate_descriptor(
    desc: &ProjectionDescriptor,
    ctx: &ProjectionContext<'_>,
) -> Result<ProjectedField> {
    let from = json_match::interpolate(&desc.from, ctx.vars)
        .with_context(|| format!("invalid placeholder in from '{}'", desc.from))?;

    let raw = resolve_from_source(&from, ctx)?;
    let Some(val) = raw.filter(|v| !v.is_null()) else {
        return handle_null_or_missing(&from, desc, ctx.vars);
    };

    let val = if let Some(table) = &desc.map {
        apply_map_table(val, table, ctx.vars)?
    } else {
        val
    };

    if val.is_null() {
        return handle_null_or_missing(&from, desc, ctx.vars);
    }

    let val = coerce_value(val, desc.as_type)
        .with_context(|| format!("from '{from}' coercion failed"))?;

    let val = if let Some(divisor) = desc.divide_by {
        apply_divide_by(val, divisor)
            .with_context(|| format!("from '{from}' divide_by {divisor} failed"))?
    } else {
        val
    };

    Ok(ProjectedField::Value(val))
}

fn handle_null_or_missing(
    from: &str,
    desc: &ProjectionDescriptor,
    vars: &BTreeMap<String, String>,
) -> Result<ProjectedField> {
    if desc.omit_if_null {
        return Ok(ProjectedField::Omit);
    }
    if let Some(default_val) = &desc.default {
        if default_val.is_null() {
            bail!("from '{from}': default value cannot be null (use omit_if_null: true instead)");
        }
        return Ok(ProjectedField::Value(json_match::interpolate_json(
            default_val,
            vars,
        )?));
    }
    bail!("from '{from}' resolved to null or missing; set 'default' or 'omit_if_null: true'");
}

fn resolve_from_source(from: &str, ctx: &ProjectionContext<'_>) -> Result<Option<Value>> {
    if let Some(rest) = from.strip_prefix("probe.") {
        let (probe_name, path) = match rest.split_once('.') {
            Some((name, path)) => (name, path),
            None => (rest, ""),
        };
        if probe_name.is_empty() {
            bail!("from '{from}': missing probe name after 'probe.'");
        }
        let probe_val = ctx.probe_outputs.get(probe_name).ok_or_else(|| {
            anyhow!("from '{from}': probe '{probe_name}' was not executed or has no output")
        })?;
        return Ok(json_match::lookup(probe_val, path).cloned());
    }

    if from == "step" {
        return Ok(ctx.step_output.cloned());
    }
    if let Some(path) = from.strip_prefix("step.") {
        return Ok(ctx
            .step_output
            .and_then(|out| json_match::lookup(out, path))
            .cloned());
    }

    if let Some(var_name) = from.strip_prefix("var.") {
        if var_name.is_empty() {
            bail!("from '{from}': missing variable name after 'var.'");
        }
        return Ok(ctx.vars.get(var_name).map(|s| Value::String(s.clone())));
    }

    bail!("from '{from}': source must start with 'probe.<name>', 'step', or 'var.<name>'");
}

fn apply_map_table(
    val: Value,
    table: &BTreeMap<String, Value>,
    vars: &BTreeMap<String, String>,
) -> Result<Value> {
    let key = scalar_map_key(&val);
    if let Some(mapped) = table.get(&key) {
        return json_match::interpolate_json(mapped, vars);
    }
    if let Value::Array(items) = val {
        let mut mapped_items = Vec::with_capacity(items.len());
        for item in items {
            let item_key = scalar_map_key(&item);
            if let Some(mapped) = table.get(&item_key) {
                mapped_items.push(json_match::interpolate_json(mapped, vars)?);
            } else {
                mapped_items.push(item);
            }
        }
        return Ok(Value::Array(mapped_items));
    }
    Ok(val)
}

fn scalar_map_key(val: &Value) -> String {
    match val {
        Value::String(s) => s.clone(),
        Value::Bool(b) => b.to_string(),
        Value::Number(n) => n.to_string(),
        other => other.to_string(),
    }
}

fn coerce_value(val: Value, target: ProjectionType) -> Result<Value> {
    match target {
        ProjectionType::Raw => Ok(val),
        ProjectionType::Int => Ok(Value::Number(parse_int_value(&val)?.into())),
        ProjectionType::Bool => Ok(Value::Bool(parse_bool_value(&val)?)),
        ProjectionType::String => match val {
            Value::String(s) => Ok(Value::String(s)),
            Value::Number(n) => Ok(Value::String(n.to_string())),
            Value::Bool(b) => Ok(Value::String(b.to_string())),
            other => bail!("cannot coerce {other} to string"),
        },
        ProjectionType::Set => {
            let Value::Array(items) = val else {
                bail!("expected JSON array for 'as: set', got {val}");
            };
            let mut deduped: BTreeMap<String, Value> = BTreeMap::new();
            for item in items {
                if item.is_null() {
                    bail!("'as: set' array cannot contain null");
                }
                let canonical = serde_json::to_string(&item)?;
                deduped.entry(canonical).or_insert(item);
            }
            Ok(Value::Array(deduped.into_values().collect()))
        }
        ProjectionType::List => {
            let Value::Array(items) = val else {
                bail!("expected JSON array for 'as: list', got {val}");
            };
            if items.iter().any(Value::is_null) {
                bail!("'as: list' array cannot contain null");
            }
            Ok(Value::Array(items))
        }
    }
}

fn parse_int_value(val: &Value) -> Result<i64> {
    match val {
        Value::Number(n) => json_number_as_i64(n)
            .ok_or_else(|| anyhow!("number '{n}' is not an exact integer fitting in i64")),
        Value::String(s) => parse_int_string(s)
            .ok_or_else(|| anyhow!("string '{s}' cannot be parsed as an integer")),
        other => bail!("expected integer or numeric string, got {other}"),
    }
}

fn parse_int_string(s: &str) -> Option<i64> {
    let trimmed = s.trim();
    if let Ok(i) = trimmed.parse::<i64>() {
        return Some(i);
    }
    // Support SQL NUMERIC/DECIMAL strings with zero fractional digits such as "500.00".
    let (whole, frac) = trimmed.split_once('.')?;
    if !frac.is_empty() && frac.bytes().all(|b| b == b'0') {
        whole.parse::<i64>().ok()
    } else {
        None
    }
}

fn parse_bool_value(val: &Value) -> Result<bool> {
    match val {
        Value::Bool(b) => Ok(*b),
        Value::Number(n) => match json_number_as_i64(n) {
            Some(0) => Ok(false),
            Some(1) => Ok(true),
            _ => bail!("cannot coerce number '{n}' to bool (expected 0 or 1)"),
        },
        Value::String(s) => match s.trim().to_ascii_lowercase().as_str() {
            "true" | "t" | "1" => Ok(true),
            "false" | "f" | "0" => Ok(false),
            _ => bail!("cannot coerce string '{s}' to bool"),
        },
        other => bail!("cannot coerce {other} to bool"),
    }
}

fn apply_divide_by(val: Value, divisor: i64) -> Result<Value> {
    if divisor == 0 {
        bail!("divide_by cannot be 0");
    }
    let n = parse_int_value(&val)?;
    let quotient = n
        .checked_div(divisor)
        .ok_or_else(|| anyhow!("integer overflow dividing {n} by {divisor}"))?;
    let rem = n
        .checked_rem(divisor)
        .ok_or_else(|| anyhow!("integer overflow taking remainder of {n} by {divisor}"))?;
    if rem == 0 {
        Ok(Value::Number(quotient.into()))
    } else {
        // Emit the exact non-integral float rather than silently truncating, so
        // `everystate::conform` reports a mismatch instead of masking cent-level bugs.
        let exact = (n as f64) / (divisor as f64);
        let num = Number::from_f64(exact)
            .ok_or_else(|| anyhow!("division {n}/{divisor} produced a non-finite number"))?;
        Ok(Value::Number(num))
    }
}

pub(super) fn json_number_as_i64(n: &Number) -> Option<i64> {
    if let Some(i) = n.as_i64() {
        return Some(i);
    }
    if let Some(u) = n.as_u64() {
        return i64::try_from(u).ok();
    }
    let f = n.as_f64()?;
    if f.is_finite() && f.fract() == 0.0 && f.abs() <= 9_007_199_254_740_992.0 {
        Some(f as i64)
    } else {
        None
    }
}
