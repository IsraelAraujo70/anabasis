use std::collections::BTreeMap;

use anyhow::{Result, bail};
use serde::{Deserialize, Serialize};

use super::{DEFAULT_EXEC_PROBE_TIMEOUT_S, HttpMethod};

// -----------------------------------------------------------------------------
// Formal verification (`formal:` block, aligned with `everystate::conform`)
// -----------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum FormalMode {
    /// Mismatch or invariant violation fails the run (and kills mutants).
    #[default]
    Strict,
    /// Recorded in `formal.json` and replay without failing the run.
    Advisory,
}

/// TLA+ trace-conformance configuration for a reproduction spec.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct FormalSpec {
    /// Path to the `.tla` specification module.
    pub spec: String,
    /// Optional `.cfg` file path. Defaults to `<spec-stem>.cfg` when present.
    #[serde(default)]
    pub cfg: Option<String>,
    /// Optional inline `SPECIFICATION` override (mutually exclusive with `init`/`next`).
    #[serde(default)]
    pub specification: Option<String>,
    /// Optional inline `INIT` predicate name.
    #[serde(default)]
    pub init: Option<String>,
    /// Optional inline `NEXT` action predicate name.
    #[serde(default)]
    pub next: Option<String>,
    /// Inline `CONSTANTS` definitions/overrides merged on top of `.cfg`.
    #[serde(default)]
    pub constants: BTreeMap<String, serde_json::Value>,
    /// Additional `INVARIANT` predicates checked on matched frontier states.
    #[serde(default)]
    pub invariants: Vec<String>,
    /// Maps to `everystate::conform::ConformOptions.hidden`. Above 0 it requires
    /// `hidden_actions` (see [`FormalSpec::check_hidden_actions`]).
    #[serde(default)]
    pub hidden: Option<u32>,
    /// The model's actions that may happen without being observed. Maps to
    /// `everystate::conform::ConformOptions.hidden_actions`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub hidden_actions: Vec<String>,
    /// Maps to `everystate::conform::ConformOptions.stutter`.
    #[serde(default)]
    pub stutter: Option<bool>,
    /// Maps to `everystate::conform::ConformOptions.limit`.
    #[serde(default)]
    pub limit: Option<usize>,
    /// Maps to `everystate::conform::ConformOptions.constraints` (default `true`).
    #[serde(default)]
    pub constraints: Option<bool>,
    #[serde(default)]
    pub mode: FormalMode,
    /// Reusable read-only probes executed when referenced by `observe.probes`.
    #[serde(default)]
    pub probes: BTreeMap<String, FormalProbe>,
    /// Optional default probes and state projection inherited by `formal.initial`
    /// and every `steps[*].observe` (with field-level merge/override).
    #[serde(default)]
    pub observe_defaults: Option<ObserveDefaults>,
    /// Optional initial observation captured before step 1.
    #[serde(default)]
    pub initial: Option<ObserveSpec>,
}

impl FormalSpec {
    /// Resolves `obs` against `self.observe_defaults`, when configured.
    pub fn resolve_observe(&self, obs: &ObserveSpec) -> ObserveSpec {
        obs.resolve_with_defaults(self.observe_defaults.as_ref())
    }

    /// Requires `hidden_actions` when unobserved steps are allowed, by this
    /// spec's `hidden` or by the project's `formal.default_hidden`.
    pub fn check_hidden_actions(&self, default_hidden: u32) -> Result<()> {
        let hidden = self.hidden.unwrap_or(default_hidden);
        if hidden == 0 || !self.hidden_actions.is_empty() {
            return Ok(());
        }
        let origin = match self.hidden {
            Some(_) => "formal.hidden",
            None => "formal.default_hidden in anabasis.yaml",
        };
        bail!(
            "{origin} is {hidden}, but formal.hidden_actions is missing. An unobserved step can \
             hide a transition the system must not make, so the actions that may happen \
             unobserved have to be named. Set hidden: 0 to observe every step (the default since \
             v3), or list the internal actions: hidden: {hidden} with hidden_actions: \
             [SomeInternalAction]. For concurrent requests, use observe.burst instead."
        );
    }
}

/// Reusable default probes and state projection declared under `formal.observe_defaults`.
///
/// Inherited automatically by `formal.initial` and every `steps[*].observe` via
/// [`ObserveSpec::resolve_with_defaults`].
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct ObserveDefaults {
    #[serde(default)]
    pub probes: Vec<String>,
    #[serde(default)]
    pub state: BTreeMap<String, serde_json::Value>,
}

/// Read-only DynamoDB actions allowed in formal probes and `wait_until`.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum DynamodbReadAction {
    GetItem,
    Query,
    Scan,
}

/// Read-only data source used to project live backend state into TLA+ variables.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum FormalProbe {
    Sql {
        query: String,
    },
    Http {
        service: String,
        #[serde(default = "default_get_method")]
        method: HttpMethod,
        path: String,
        #[serde(default)]
        persona: Option<String>,
        #[serde(default)]
        headers: BTreeMap<String, String>,
    },
    Redis {
        #[serde(default)]
        key: Option<String>,
        #[serde(default)]
        keys: Option<String>,
        #[serde(default)]
        queue: Option<String>,
    },
    Exec {
        command: String,
        #[serde(default)]
        args: Vec<String>,
        #[serde(default)]
        cwd: Option<String>,
        #[serde(default = "default_exec_probe_timeout_s")]
        timeout_s: u64,
    },
    Dynamodb {
        action: DynamodbReadAction,
        table: String,
        #[serde(default)]
        no_prefix: bool,
        #[serde(default = "default_true_spec")]
        consistent_read: bool,
        #[serde(default = "default_true_spec")]
        unmarshal: bool,
        #[serde(default = "default_empty_object")]
        payload: serde_json::Value,
    },
    Sqs {
        #[serde(default)]
        queue: Option<String>,
        #[serde(default)]
        queue_url: Option<String>,
        #[serde(default = "default_empty_object")]
        payload: serde_json::Value,
    },
}

impl FormalProbe {
    pub(crate) fn kind(&self) -> &'static str {
        match self {
            FormalProbe::Sql { .. } => "sql",
            FormalProbe::Http { .. } => "http",
            FormalProbe::Redis { .. } => "redis",
            FormalProbe::Exec { .. } => "exec",
            FormalProbe::Dynamodb { .. } => "dynamodb",
            FormalProbe::Sqs { .. } => "sqs",
        }
    }

    /// Whether it may name `{{run_id}}` and the others of the run, as the steps of the same type.
    pub(crate) fn takes_run_names(&self) -> bool {
        matches!(self.kind(), "exec" | "dynamodb" | "sqs")
    }
}

fn default_get_method() -> HttpMethod {
    HttpMethod::Get
}

pub(super) fn default_true_spec() -> bool {
    true
}

pub(super) fn default_empty_object() -> serde_json::Value {
    serde_json::Value::Object(serde_json::Map::new())
}

fn default_exec_probe_timeout_s() -> u64 {
    DEFAULT_EXEC_PROBE_TIMEOUT_S
}

/// The model action one request of a step asks for, and how to read the answer to it.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct BurstAction {
    pub action: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub params: Option<serde_json::Value>,
    /// A 2xx may come without the action's effect: an idempotent replay, or a `202` answered
    /// before the work is done.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub effect_optional: bool,
    /// Statuses that mean the action was refused. Any 4xx when left out.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        with = "super::status_list::optional"
    )]
    pub refused: Option<Vec<u16>>,
    /// A refusal is right only if the model had the action disabled at some point between the
    /// observation before this one and this one.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub refused_when_disabled: bool,
}

/// The statuses that mean a refusal, given the declared list.
pub(crate) fn refusal_statuses(declared: Option<&[u16]>) -> Vec<u16> {
    declared.map_or_else(|| (400..500).collect(), <[u16]>::to_vec)
}

/// A 2xx is never a refusal: `effect_optional` is how to say it may come without the effect.
pub(crate) fn validate_refused(refused: Option<&[u16]>) -> Result<()> {
    if let Some(bad) = refused
        .unwrap_or_default()
        .iter()
        .find(|s| !(300..600).contains(*s))
    {
        bail!(
            "refused: {bad} cannot mean a refusal; list statuses from 300 to 599, and use \
             effect_optional: true when a 2xx may come without the effect"
        );
    }
    Ok(())
}

impl BurstAction {
    /// Whether the action took effect, going by the answer. `None` when the answer does not tell.
    pub(crate) fn happened(&self, status: u16) -> Option<bool> {
        if refusal_statuses(self.refused.as_deref()).contains(&status) {
            Some(false)
        } else if (200..300).contains(&status) && !self.effect_optional {
            Some(true)
        } else {
            None
        }
    }
}

/// One formal observation attached to `formal.initial` or a step's `observe:`.
///
/// Emits `{"action": ..., "params": ..., "state": {...}}` for
/// `everystate::conform::read_observations`. Object values in `state` may
/// contain `"..."` (`everystate::conform::REST_KEY`) for partial record/function
/// matching.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct ObserveSpec {
    #[serde(default)]
    pub action: Option<String>,
    #[serde(default)]
    pub params: Option<serde_json::Value>,
    /// The action of each request of an `http_concurrent` step, or of the one request of an
    /// `http` step. They may happen in any order, each at most once, as the answers say: a 2xx
    /// means the action happened, a refusal means it did not (see [`BurstAction`]).
    ///
    /// One entry per request, in their order; `null` for a request that is no action of the
    /// model, which may then have no effect. An `http_concurrent` step cannot do without it.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub burst: Vec<Option<BurstAction>>,
    #[serde(default)]
    pub probes: Vec<String>,
    #[serde(default)]
    pub state: BTreeMap<String, serde_json::Value>,
}

impl ObserveSpec {
    /// Resolves this observation against optional [`ObserveDefaults`].
    ///
    /// - `probes`: order-preserving deduplicated union (`defaults.probes` followed by `self.probes`).
    /// - `state`: recursive JSON-object merge where non-descriptor maps merge key-by-key, while
    ///   projection descriptors (`{ from: ... }`), scalars, and arrays in `self.state` replace the
    ///   corresponding leaf from `defaults.state`.
    pub fn resolve_with_defaults(&self, defaults: Option<&ObserveDefaults>) -> ObserveSpec {
        let Some(defaults) = defaults else {
            return self.clone();
        };

        let mut probes = Vec::with_capacity(defaults.probes.len() + self.probes.len());
        for probe in defaults.probes.iter().chain(self.probes.iter()) {
            if !probes.iter().any(|existing| existing == probe) {
                probes.push(probe.clone());
            }
        }

        let mut state = defaults.state.clone();
        for (k, v) in &self.state {
            match state.get_mut(k) {
                Some(existing) => deep_merge_state_value(existing, v),
                None => {
                    state.insert(k.clone(), v.clone());
                }
            }
        }

        ObserveSpec {
            action: self.action.clone(),
            params: self.params.clone(),
            burst: self.burst.clone(),
            probes,
            state,
        }
    }

    /// Removes `probes` and `state` entries that are already implied by `defaults`
    /// while preserving exact resolved semantics (`compacted.resolve_with_defaults(Some(defaults))`
    /// equals `self.resolve_with_defaults(Some(defaults))`).
    pub fn compact_against_defaults(&self, defaults: &ObserveDefaults) -> ObserveSpec {
        let mut probes = Vec::new();
        for probe in &self.probes {
            if !defaults.probes.iter().any(|d| d == probe)
                && !probes.iter().any(|existing| existing == probe)
            {
                probes.push(probe.clone());
            }
        }

        let mut state = BTreeMap::new();
        for (k, v) in &self.state {
            match defaults.state.get(k) {
                Some(def_val) => {
                    if let Some(kept) = compact_state_value(def_val, v) {
                        state.insert(k.clone(), kept);
                    }
                }
                None => {
                    state.insert(k.clone(), v.clone());
                }
            }
        }

        ObserveSpec {
            action: self.action.clone(),
            params: self.params.clone(),
            burst: self.burst.clone(),
            probes,
            state,
        }
    }
}

/// Returns `true` when `map` represents a formal state projection descriptor
/// (`{ from, as?, default?, omit_if_null?, map?, divide_by? }`) rather than a
/// plain nested record/function map.
pub(crate) fn is_projection_descriptor(map: &serde_json::Map<String, serde_json::Value>) -> bool {
    const DESCRIPTOR_KEYS: &[&str] = &["from", "as", "default", "omit_if_null", "map", "divide_by"];
    let Some(serde_json::Value::String(from)) = map.get("from") else {
        return false;
    };
    let all_descriptor_keys = map.keys().all(|k| DESCRIPTOR_KEYS.contains(&k.as_str()));
    let is_descriptor_source = from == "step"
        || from.starts_with("step.")
        || from.starts_with("probe.")
        || from.starts_with("var.");
    all_descriptor_keys || is_descriptor_source
}

/// Recursively merges `incoming` onto `target` for `ObserveSpec.state` values.
///
/// Plain JSON objects (not projection descriptors) merge key-by-key; projection
/// descriptors (`{ from: ... }`), scalars, and arrays replace `target`.
pub(crate) fn deep_merge_state_value(target: &mut serde_json::Value, incoming: &serde_json::Value) {
    if let (serde_json::Value::Object(dst), serde_json::Value::Object(src)) =
        (&mut *target, incoming)
        && !is_projection_descriptor(dst)
        && !is_projection_descriptor(src)
    {
        for (k, v) in src {
            match dst.get_mut(k) {
                Some(existing) => deep_merge_state_value(existing, v),
                None => {
                    dst.insert(k.clone(), v.clone());
                }
            }
        }
    } else {
        *target = incoming.clone();
    }
}

fn compact_state_value(
    default_val: &serde_json::Value,
    obs_val: &serde_json::Value,
) -> Option<serde_json::Value> {
    if obs_val == default_val {
        return None;
    }
    if let (serde_json::Value::Object(def_map), serde_json::Value::Object(obs_map)) =
        (default_val, obs_val)
        && !is_projection_descriptor(def_map)
        && !is_projection_descriptor(obs_map)
    {
        let mut compacted = serde_json::Map::new();
        for (k, v) in obs_map {
            match def_map.get(k) {
                Some(def_child) => {
                    if let Some(kept) = compact_state_value(def_child, v) {
                        compacted.insert(k.clone(), kept);
                    }
                }
                None => {
                    compacted.insert(k.clone(), v.clone());
                }
            }
        }
        if compacted.is_empty() {
            return None;
        }
        return Some(serde_json::Value::Object(compacted));
    }
    Some(obs_val.clone())
}
