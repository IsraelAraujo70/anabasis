//! `action_map.yaml` schema, validation, synthesis placeholder interpolation,
//! and TLA+ action-label parameter parsing.

use std::collections::BTreeMap;
use std::path::Path;

use anyhow::{Context, Result, anyhow, bail};
use serde::Deserialize;
use serde_json::{Number, Value};

use crate::json_match;
use crate::spec::{
    FormalMode, FormalProbe, ObserveDefaults, ObserveSpec, Requires, validate_refused,
};

use super::trace::TraceTransition;

/// Maximum nested placeholder resolution passes (e.g. `{{state.status.{{param.0}}}}`).
const MAX_PLACEHOLDER_PASSES: usize = 8;

/// Top-level schema for `action_map.yaml` (`deny_unknown_fields`).
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ActionMap {
    /// Prefix used when generating reproduction `id` values (default `"synth"`).
    #[serde(default = "default_id_prefix")]
    pub id_prefix: String,
    /// Optional `source:` metadata override copied into generated specs.
    #[serde(default)]
    pub source: Option<String>,
    /// Optional `requires:` block copied into generated specs.
    #[serde(default)]
    pub requires: Requires,
    /// Optional base `formal:` block copied into generated specs.
    #[serde(default)]
    pub formal: Option<FormalTemplate>,
    /// Optional concurrent-grouping rules (`http_concurrent`).
    #[serde(default)]
    pub concurrency: ConcurrencyConfig,
    /// Mapping from TLA+ action name to YAML step template list.
    pub actions: BTreeMap<String, ActionTemplate>,
}

fn default_id_prefix() -> String {
    "synth".to_string()
}

impl ActionMap {
    /// Reads and validates an `action_map.yaml` file from disk.
    pub fn load(path: &Path) -> Result<Self> {
        let text = std::fs::read_to_string(path)
            .with_context(|| format!("failed to read action map {}", path.display()))?;
        Self::parse_str(&text).with_context(|| format!("invalid action map in {}", path.display()))
    }

    /// Parses and validates an `action_map.yaml` string.
    pub fn parse_str(yaml: &str) -> Result<Self> {
        let map: Self = serde_yaml::from_str(yaml).context("failed to parse action map YAML")?;
        map.validate()?;
        Ok(map)
    }

    fn validate(&self) -> Result<()> {
        if self.id_prefix.trim().is_empty() {
            bail!("action map id_prefix cannot be empty");
        }
        if self.actions.is_empty() {
            bail!("action map must declare at least one entry under 'actions'");
        }
        for (action, tpl) in &self.actions {
            if action.trim().is_empty() {
                bail!("action map contains an empty action name");
            }
            validate_refused(tpl.refused.as_deref())
                .with_context(|| format!("action map actions.{action}"))?;
            for (idx, step_val) in tpl.steps.iter().enumerate() {
                if !step_val.is_mapping() {
                    bail!(
                        "action map actions.{action}.steps[{idx}] must be a YAML mapping representing a step"
                    );
                }
            }
        }
        if let Some(formal) = &self.formal
            && let Some(defaults) = &formal.observe_defaults
        {
            for probe in &defaults.probes {
                if !formal.probes.contains_key(probe) {
                    bail!(
                        "action map formal.observe_defaults.probes references unknown probe '{probe}'"
                    );
                }
            }
        }
        Ok(())
    }
}

/// Optional base `formal:` configuration in `action_map.yaml`.
///
/// Mirrors [`crate::spec::FormalSpec`] while allowing `spec` to be omitted when supplied via
/// `--spec` on the CLI.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FormalTemplate {
    #[serde(default)]
    pub spec: Option<String>,
    #[serde(default)]
    pub cfg: Option<String>,
    #[serde(default)]
    pub specification: Option<String>,
    #[serde(default)]
    pub init: Option<String>,
    #[serde(default)]
    pub next: Option<String>,
    #[serde(default)]
    pub constants: BTreeMap<String, Value>,
    #[serde(default)]
    pub invariants: Vec<String>,
    #[serde(default)]
    pub hidden: Option<u32>,
    #[serde(default)]
    pub hidden_actions: Vec<String>,
    #[serde(default)]
    pub stutter: Option<bool>,
    #[serde(default)]
    pub limit: Option<usize>,
    #[serde(default)]
    pub constraints: Option<bool>,
    #[serde(default)]
    pub mode: FormalMode,
    #[serde(default)]
    pub probes: BTreeMap<String, FormalProbe>,
    #[serde(default)]
    pub observe_defaults: Option<ObserveDefaults>,
    #[serde(default)]
    pub initial: Option<ObserveSpec>,
}

/// Rules for grouping consecutive HTTP trace steps into `http_concurrent`.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ConcurrencyConfig {
    /// Enables concurrent grouping without requiring `--concurrent` on the CLI.
    #[serde(default)]
    pub enabled: bool,
    /// TLA+ actions eligible to merge into `http_concurrent` when occurring
    /// consecutively in a trace. When empty and concurrency is enabled, any
    /// consecutive run of the same HTTP-mapped action is eligible.
    #[serde(default)]
    pub same_action_groups: Vec<String>,
}

/// Step template list for one TLA+ action.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ActionTemplate {
    pub steps: Vec<serde_yaml::Value>,
    /// A 2xx may come without the action's effect: an idempotent replay, or a `202` answered
    /// before the work is done.
    #[serde(default)]
    pub effect_optional: bool,
    /// Statuses that mean the API refused the action. Any 4xx when left out.
    #[serde(default, with = "crate::spec::status_list::optional")]
    pub refused: Option<Vec<u16>>,
    /// Whether `explore` also asks for the action where the model forbids it. Turn it off when
    /// the model forbids it only to stay small, and the API may rightly accept it.
    #[serde(default = "default_true")]
    pub try_forbidden: bool,
}

fn default_true() -> bool {
    true
}

// -----------------------------------------------------------------------------
// Placeholder interpolation over `serde_yaml::Value`
// -----------------------------------------------------------------------------

/// Step field names whose Rust schema type is strictly `String` (never `serde_json::Value`),
/// so single-placeholder interpolation coerces numbers/booleans to string instead of YAML scalars.
const STRING_ONLY_KEYS: &[&str] = &[
    "name",
    "service",
    "provider",
    "path",
    "persona",
    "body_text",
    "query",
    "statement",
    "key",
    "keys",
    "queue",
    "delete_pattern",
    "contains",
    "not_contains",
    "needle",
    "field",
    "filename",
    "content_type",
    "content",
    "content_base64",
    "file",
    "from",
    "action",
    "username",
    "password",
    "secret",
    "message",
    "starts_with",
    "integrity",
    "regex",
    "save",
    "type",
    "method",
    "role",
];

pub(super) fn render_yaml_value(
    val: &serde_yaml::Value,
    step_index: usize,
    tr: &TraceTransition,
    parent_key: Option<&str>,
) -> Result<serde_yaml::Value> {
    match val {
        serde_yaml::Value::String(s) => {
            let prefer_typed = parent_key.is_none_or(|k| !STRING_ONLY_KEYS.contains(&k));
            render_yaml_string(s, step_index, tr, prefer_typed)
        }
        serde_yaml::Value::Sequence(items) => {
            let mut out = Vec::with_capacity(items.len());
            for item in items {
                out.push(render_yaml_value(item, step_index, tr, parent_key)?);
            }
            Ok(serde_yaml::Value::Sequence(out))
        }
        serde_yaml::Value::Mapping(map) => {
            let mut out = serde_yaml::Mapping::with_capacity(map.len());
            for (k, v) in map {
                let new_key = match k {
                    serde_yaml::Value::String(ks) => render_yaml_string(ks, step_index, tr, false)?,
                    other => other.clone(),
                };
                let key_str = new_key.as_str();
                // Inside `headers:` every entry value is a String.
                let child_parent = if parent_key == Some("headers") {
                    Some("name")
                } else {
                    key_str
                };
                let new_val = render_yaml_value(v, step_index, tr, child_parent)?;
                out.insert(new_key, new_val);
            }
            Ok(serde_yaml::Value::Mapping(out))
        }
        other => Ok(other.clone()),
    }
}

pub(super) fn render_yaml_string(
    input: &str,
    step_index: usize,
    tr: &TraceTransition,
    prefer_typed: bool,
) -> Result<serde_yaml::Value> {
    let mut current = input.to_string();

    for _ in 0..MAX_PLACEHOLDER_PASSES {
        if prefer_typed
            && let Some(inner) = single_outer_placeholder(&current)
            && !inner.contains("{{")
        {
            if let Some(resolved) = resolve_synth_expr(inner, step_index, tr)? {
                return json_to_yaml(&resolved);
            }
            // Unknown placeholder (runtime `{{var}}`): preserve verbatim.
            return Ok(serde_yaml::Value::String(current));
        }

        let (next, changed) = replace_innermost_placeholders(&current, step_index, tr)?;
        if !changed {
            return Ok(serde_yaml::Value::String(next));
        }
        current = next;
    }

    Ok(serde_yaml::Value::String(current))
}

fn single_outer_placeholder(s: &str) -> Option<&str> {
    let inner = s.strip_prefix("{{")?.strip_suffix("}}")?;
    // Ensure there is no closing `}}` before the end (i.e. not `"{{a}}-{{b}}"`).
    let mut depth = 0usize;
    let bytes = inner.as_bytes();
    let mut i = 0;
    while i + 1 < bytes.len() {
        if bytes[i] == b'{' && bytes[i + 1] == b'{' {
            depth += 1;
            i += 2;
        } else if bytes[i] == b'}' && bytes[i + 1] == b'}' {
            if depth == 0 {
                return None;
            }
            depth -= 1;
            i += 2;
        } else {
            i += 1;
        }
    }
    if depth == 0 { Some(inner.trim()) } else { None }
}

fn replace_innermost_placeholders(
    input: &str,
    step_index: usize,
    tr: &TraceTransition,
) -> Result<(String, bool)> {
    let mut out = String::with_capacity(input.len());
    let mut changed = false;
    let mut rest = input;

    while let Some(open_pos) = rest.find("{{") {
        let after_open = &rest[open_pos + 2..];
        let Some(close_rel) = after_open.find("}}") else {
            // Unclosed `{{` — preserve verbatim so downstream validators report it if invalid.
            out.push_str(rest);
            return Ok((out, changed));
        };

        // If another `{{` appears before `}}`, advance to that inner placeholder first.
        if let Some(nested_open) = after_open[..close_rel].rfind("{{") {
            let advance = open_pos + 2 + nested_open;
            out.push_str(&rest[..advance]);
            rest = &rest[advance..];
            continue;
        }

        out.push_str(&rest[..open_pos]);
        let expr = after_open[..close_rel].trim();
        match resolve_synth_expr(expr, step_index, tr)? {
            Some(val) => {
                out.push_str(&json_scalar_to_string(&val));
                changed = true;
            }
            None => {
                // Unknown runtime variable placeholder `{{var}}` — leave untouched.
                out.push_str(&rest[open_pos..open_pos + 2 + close_rel + 2]);
            }
        }
        rest = &after_open[close_rel + 2..];
    }

    out.push_str(rest);
    Ok((out, changed))
}

/// Resolves a synthesis placeholder expression.
///
/// Returns `Ok(Some(val))` for known synthesis namespaces (`action`, `action_label`,
/// `step_index`, `param.*`, `state.*`, `prev_state.*`), `Err(...)` when a reserved
/// synthesis reference is missing/out-of-bounds, and `Ok(None)` for runtime
/// `{{var}}` placeholders so they pass through to `anabasis run`.
fn resolve_synth_expr(
    expr: &str,
    step_index: usize,
    tr: &TraceTransition,
) -> Result<Option<Value>> {
    match expr {
        "action" => return Ok(Some(Value::String(tr.action.clone()))),
        "action_label" => {
            return Ok(Some(Value::String(
                tr.action_label.clone().unwrap_or_else(|| tr.action.clone()),
            )));
        }
        "step_index" => {
            return Ok(Some(Value::Number(Number::from(step_index as u64))));
        }
        _ => {}
    }

    if let Some(key) = expr.strip_prefix("param.") {
        if key.is_empty() {
            bail!("empty placeholder 'param.' in action '{}'", tr.action);
        }
        if let Ok(idx) = key.parse::<usize>() {
            let val = tr.params.get(idx).ok_or_else(|| {
                anyhow!(
                    "placeholder '{{{{param.{idx}}}}}' out of range for action '{}' (has {} parameter(s))",
                    tr.action,
                    tr.params.len()
                )
            })?;
            return Ok(Some(val.clone()));
        }
        let val = tr.named_params.get(key).ok_or_else(|| {
            anyhow!(
                "placeholder '{{{{param.{key}}}}}' not found for action '{}' (known params: [{}])",
                tr.action,
                tr.named_params
                    .keys()
                    .cloned()
                    .collect::<Vec<_>>()
                    .join(", ")
            )
        })?;
        return Ok(Some(val.clone()));
    }

    if let Some(path) = expr.strip_prefix("state.") {
        if path.is_empty() {
            bail!("empty placeholder 'state.' in action '{}'", tr.action);
        }
        let root = Value::Object(
            tr.state
                .iter()
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect(),
        );
        let val = json_match::lookup(&root, path).ok_or_else(|| {
            anyhow!(
                "placeholder '{{{{state.{path}}}}}' not found in TLA+ state after action '{}' (available variables: [{}])",
                tr.action,
                tr.state.keys().cloned().collect::<Vec<_>>().join(", ")
            )
        })?;
        return Ok(Some(val.clone()));
    }

    if let Some(path) = expr.strip_prefix("prev_state.") {
        if path.is_empty() {
            bail!("empty placeholder 'prev_state.' in action '{}'", tr.action);
        }
        let root = Value::Object(
            tr.prev_state
                .iter()
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect(),
        );
        let val = json_match::lookup(&root, path).ok_or_else(|| {
            anyhow!(
                "placeholder '{{{{prev_state.{path}}}}}' not found in TLA+ state before action '{}'",
                tr.action
            )
        })?;
        return Ok(Some(val.clone()));
    }

    Ok(None)
}

pub(crate) fn interpolate_initial_observe(
    obs: &ObserveSpec,
    initial_state: &BTreeMap<String, Value>,
) -> Result<ObserveSpec> {
    let synthetic = TraceTransition {
        action: "Init".to_string(),
        action_label: Some("Init".to_string()),
        params: Vec::new(),
        named_params: BTreeMap::new(),
        prev_state: initial_state.clone(),
        state: initial_state.clone(),
    };
    let as_yaml = serde_yaml::to_value(obs).context("failed to serialize formal.initial")?;
    let rendered = render_yaml_value(&as_yaml, 0, &synthetic, None)?;
    serde_yaml::from_value(rendered).context("failed to deserialize rendered formal.initial")
}

fn json_scalar_to_string(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Number(n) => n.to_string(),
        Value::Bool(b) => b.to_string(),
        Value::Null => "null".to_string(),
        other => serde_json::to_string(other).unwrap_or_default(),
    }
}

fn json_to_yaml(v: &Value) -> Result<serde_yaml::Value> {
    serde_yaml::to_value(v).context("failed to convert JSON value to YAML value")
}

// -----------------------------------------------------------------------------
// Action label parameter parsing
// -----------------------------------------------------------------------------

/// Parses instantiated parameter values from an `everystate` action label such
/// as `"OpenAndDebit(t1)"` or `"Transfer(\"a,b\", 10, TRUE)"`.
pub(crate) fn parse_action_label_params(label: &str) -> Vec<Value> {
    let trimmed = label.trim();
    let Some(open) = trimmed.find('(') else {
        return Vec::new();
    };
    if !trimmed.ends_with(')') || open + 1 >= trimmed.len() - 1 {
        return Vec::new();
    }
    let inner = &trimmed[open + 1..trimmed.len() - 1];
    split_top_level_commas(inner)
        .into_iter()
        .map(|part| parse_tla_param_token(part.trim()))
        .collect()
}

fn split_top_level_commas(input: &str) -> Vec<&str> {
    let mut parts = Vec::new();
    let mut start = 0usize;
    let mut paren_depth = 0usize;
    let mut bracket_depth = 0usize;
    let mut brace_depth = 0usize;
    let mut angle_depth = 0usize;
    let mut in_string = false;
    let mut escaped = false;

    let bytes = input.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        let b = bytes[i];
        if in_string {
            if escaped {
                escaped = false;
            } else if b == b'\\' {
                escaped = true;
            } else if b == b'"' {
                in_string = false;
            }
            i += 1;
            continue;
        }
        if b == b'"' {
            in_string = true;
            i += 1;
            continue;
        }
        if b == b'<' && i + 1 < bytes.len() && bytes[i + 1] == b'<' {
            angle_depth += 1;
            i += 2;
            continue;
        }
        if b == b'>' && i + 1 < bytes.len() && bytes[i + 1] == b'>' && angle_depth > 0 {
            angle_depth -= 1;
            i += 2;
            continue;
        }
        match b {
            b'(' => paren_depth += 1,
            b')' => paren_depth = paren_depth.saturating_sub(1),
            b'[' => bracket_depth += 1,
            b']' => bracket_depth = bracket_depth.saturating_sub(1),
            b'{' => brace_depth += 1,
            b'}' => brace_depth = brace_depth.saturating_sub(1),
            b',' if paren_depth == 0
                && bracket_depth == 0
                && brace_depth == 0
                && angle_depth == 0 =>
            {
                parts.push(&input[start..i]);
                start = i + 1;
            }
            _ => {}
        }
        i += 1;
    }

    if start <= input.len() {
        let tail = &input[start..];
        if !tail.trim().is_empty() {
            parts.push(tail);
        }
    }
    parts
}

fn parse_tla_param_token(token: &str) -> Value {
    if token == "TRUE" {
        return Value::Bool(true);
    }
    if token == "FALSE" {
        return Value::Bool(false);
    }
    if let Ok(n) = token.parse::<i64>() {
        return Value::Number(Number::from(n));
    }
    if token.starts_with('"')
        && token.ends_with('"')
        && token.len() >= 2
        && let Ok(unquoted) = serde_json::from_str::<String>(token)
    {
        return Value::String(unquoted);
    }
    Value::String(token.to_string())
}
